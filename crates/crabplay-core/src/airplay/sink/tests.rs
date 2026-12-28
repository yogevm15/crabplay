use super::*;
use crate::airplay::audio::alac_verbatim;
use crate::airplay::fake_mirror::{Behaviour, Display, FakeMirror, CLOCK_ID};
use crate::airplay::mirror::PADDING;
use crate::airplay::policy::Leads;
use crate::codec::bplist::Plist;
use crate::net::rtsp::RtspClient;
use crate::util::vectors;

fn connect(fake: &FakeMirror, opts: &MirrorOptions) -> MirrorSink<TcpStream> {
    try_connect(fake, opts).unwrap()
}

fn try_connect(fake: &FakeMirror, opts: &MirrorOptions) -> Result<MirrorSink<TcpStream>> {
    connect_with("fake".into(), opts, connector(fake))
}

/// Connections to `fake`; a reconnect stands in for pair-verify with a
/// request the fake has to answer within the attempt's timeout.
fn connector(fake: &FakeMirror) -> impl FnMut(Option<Duration>) -> Result<Fresh<TcpStream>> + '_ {
    |timeout| {
        let tcp = TcpStream::connect(fake.addr).unwrap();
        let mut client = RtspClient::new(tcp);
        if let Some(t) = timeout {
            client.conn().get_ref().set_read_timeout(Some(t)).unwrap();
            client.request("POST", "/pair-verify", &[], None)?;
        }
        Ok((client, fake.addr, fake.secret.clone(), true))
    }
}

/// The fake's `/info` key.
fn fake_key() -> ReceiverKey {
    ReceiverKey {
        device_id: "AA:BB:CC:00:00:0A".into(),
        source_version: "960.13.1".into(),
    }
}

fn timing_protocols(fake: &FakeMirror) -> Vec<String> {
    fake.rec()
        .setup_bodies
        .iter()
        .filter_map(|b| b.get("timingProtocol").and_then(Plist::as_str))
        .map(str::to_owned)
        .collect()
}

/// Quick reconnects for tests.
const FAST: Reconnect = Reconnect {
    pauses: &[
        Duration::from_millis(50),
        Duration::from_millis(300),
        Duration::from_millis(1000),
    ],
    timeout: Duration::from_millis(400),
};

fn avcc() -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let b = vectors::load("airplay-mirror/video.txt")
        .into_iter()
        .find(|b| b.name() == "avcC record for codec packet")
        .unwrap();
    let (sps, pps) = (b.hex("sps"), b.hex("pps"));
    let mut rec = vec![1, sps[1], sps[2], sps[3], 0xff, 0xe1];
    rec.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    rec.extend_from_slice(&sps);
    rec.push(1);
    rec.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    rec.extend_from_slice(&pps);
    (rec, sps, pps)
}

fn nal(bytes: &[u8]) -> Vec<u8> {
    [&(bytes.len() as u32).to_be_bytes()[..], bytes].concat()
}

fn video_info() -> VideoInfo {
    VideoInfo {
        codec: VideoCodec::H264,
        width: 1920,
        height: 1080,
        fps: Ratio::integer(30),
        avcc: avcc().0,
    }
}

fn audio_info() -> AudioInfo {
    AudioInfo {
        sample_rate: 44_100,
        channels: 2,
    }
}

fn video(i: u64, sps: &[u8], pps: &[u8]) -> EncodedFrame {
    let idr = i.is_multiple_of(15);
    let data = if idr {
        [
            nal(&[0x09, 0xf0]),
            nal(sps),
            nal(pps),
            nal(&[0x65, 0x88, i as u8]),
        ]
        .concat()
    } else {
        [nal(&[0x09, 0xf0]), nal(&[0x41, 0x9a, i as u8])].concat()
    };
    EncodedFrame {
        track: TrackKind::Video,
        pts: i * 3000,
        keyframe: idr,
        data: data.into(),
    }
}

fn pcm(i: u64) -> Vec<i16> {
    (0..352 * 2)
        .map(|s: i16| s.wrapping_mul(i as i16 + 1))
        .collect()
}

fn audio(i: u64) -> EncodedFrame {
    EncodedFrame {
        track: TrackKind::Audio,
        pts: i * 352,
        keyframe: true,
        data: pcm(i).into_iter().flat_map(i16::to_le_bytes).collect(),
    }
}

fn wait_for(what: &str, mut f: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(5);
    while !f() {
        assert!(Instant::now() < until, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Streams 1.3 s of 30 fps video and audio to the fake receiver.
fn stream(sink: &mut MirrorSink<TcpStream>, frames: u64) -> Vec<SinkStatus> {
    stream_with_stall(sink, frames, None).statuses
}

/// What `stream_with_stall` pushed and saw.
struct Streamed {
    statuses: Vec<SinkStatus>,
    /// The most a push came after its due time (a loaded machine
    /// oversleeping). The audio pushed with video frame `i` is due
    /// with it, so the clock sees it up to [`FRAME`] later still.
    late: Duration,
    /// Per audio frame, right after pushing it: where the sink's
    /// clock put media time 0 (its origin), relative to the start of
    /// the schedule, in ms. Changes are the clock's re-anchors.
    origins_ms: Vec<f64>,
}

/// One video frame at 30 fps.
const FRAME: Duration = Duration::from_micros(33_333);

/// Like `stream`, but the source stalls for `stall.1` before frame
/// `stall.0` (like ffmpeg lagging on a badly interleaved file): the
/// frames after it arrive late and in a burst.
fn stream_with_stall(
    sink: &mut MirrorSink<TcpStream>,
    frames: u64,
    stall: Option<(u64, Duration)>,
) -> Streamed {
    let (_, sps, pps) = avcc();
    let t0 = Instant::now();
    // The clock's origin, read through a pts far after the anchor.
    const PROBE: u64 = 3600 * VIDEO_CLOCK_RATE as u64;
    let origin_ms = |sink: &MirrorSink<TcpStream>| {
        let at = sink
            .media
            .as_ref()?
            .clock
            .instant_for(PROBE, VIDEO_CLOCK_RATE)?;
        let at = at.checked_sub(crate::util::time::ticks_to_duration(
            PROBE,
            VIDEO_CLOCK_RATE,
        ))?;
        Some(match at.checked_duration_since(t0) {
            Some(d) => d.as_secs_f64() * 1000.0,
            None => -(t0 - at).as_secs_f64() * 1000.0,
        })
    };
    let mut s = Streamed {
        statuses: Vec::new(),
        late: Duration::ZERO,
        origins_ms: Vec::new(),
    };
    let mut a = 0u64;
    for i in 0..frames {
        let mut due = t0 + FRAME * i as u32;
        if let Some((at, d)) = stall {
            if i >= at {
                due += d;
            }
        }
        if let Some(d) = due.checked_duration_since(Instant::now()) {
            std::thread::sleep(d);
        }
        s.late = s.late.max(Instant::now().saturating_duration_since(due));
        s.statuses.push(sink.push(&video(i, &sps, &pps)).unwrap());
        // Audio up to this video frame's time.
        while a * 352 * 90_000 / 44_100 <= i * 3000 {
            s.late = s.late.max(Instant::now().saturating_duration_since(due));
            s.statuses.push(sink.push(&audio(a)).unwrap());
            s.origins_ms.push(origin_ms(sink).unwrap_or(f64::NAN));
            a += 1;
        }
    }
    s
}

#[test]
fn keeps_the_contract() {
    crate::session::contract::sink(FakeMirror::tv);
}

#[test]
fn an_explicit_resolution_may_use_the_decoder_maximum() {
    // The fake is the dev Apple TV: 1280x720 nominal, 3840x2160 max.
    let fake = FakeMirror::start(Behaviour::default());
    let opts = MirrorOptions {
        decoder_max: true,
        ..MirrorOptions::default()
    };
    let mut sink = connect(&fake, &opts);
    let caps = sink.capabilities().clone();
    assert_eq!((caps.max_width, caps.max_height), (3840, 2160));
    sink.stop().unwrap();
}

#[test]
fn a_receiver_above_60_fps_gets_its_rate() {
    let fake = FakeMirror::start(Behaviour {
        display: Display {
            max_fps: 120,
            ..Display::default()
        },
        ..Behaviour::default()
    });
    let mut sink = connect(&fake, &MirrorOptions::default());
    assert_eq!(sink.capabilities().max_fps, Ratio::integer(120));
    sink.stop().unwrap();
}

#[test]
fn streams_to_fake_receiver() {
    let fake = FakeMirror::start(Behaviour::default());
    let opts = MirrorOptions::default();
    let mut sink = connect(&fake, &opts);
    let caps = sink.capabilities().clone();
    assert_eq!((caps.max_width, caps.max_height), (1280, 720));
    assert_eq!(caps.audio_rate, Some(44_100));
    sink.start(&video_info(), Some(&audio_info())).unwrap();
    let statuses = stream(&mut sink, 40);
    assert!(statuses.iter().all(|s| *s != SinkStatus::Finished));
    wait_for("audio and video", || {
        let r = fake.rec();
        r.video.iter().filter(|p| p.kind == 0).count() == 40 && !r.retransmits.is_empty()
    });
    sink.stop().unwrap();
    sink.stop().unwrap();

    let r = fake.rec();
    assert_eq!(
        r.requests,
        [
            "GET /info",
            &format!("SETUP rtsp://{}/{}", fake.addr, sink.session.audio_id),
            "GET /info",
            &format!("RECORD rtsp://{}/{}", fake.addr, sink.session.audio_id),
            &format!("SETUP rtsp://{}/{}", fake.addr, sink.session.audio_id),
            &format!("SETUP rtsp://{}/{}", fake.addr, sink.session.video_id),
            "POST /feedback",
        ]
        .iter()
        .map(|s| s.to_string())
        .chain(r.requests[7..].iter().cloned())
        .collect::<Vec<_>>()
    );
    assert_eq!(
        r.requests.last().unwrap(),
        &format!("TEARDOWN rtsp://{}/{}", fake.addr, sink.session.audio_id)
    );
    assert!(r.teardown);
    assert_eq!(r.event_replies, 1);
    assert!(r.setup_bodies[0].get("timingPeerInfo").is_some());

    // Video: codec packet, then IDR at the same timestamp; strictly
    // increasing timestamps; SPS/PPS/AUD stripped; heartbeat.
    let (_, sps, pps) = avcc();
    let v = &r.video;
    assert_eq!(v[0].kind, 1);
    assert_eq!(v[0].payload, avcc_record(&sps, &pps).unwrap());
    assert_eq!((v[1].kind, v[1].idr, v[1].ts), (0, true, v[0].ts));
    assert_eq!(v[1].payload, nal(&[0x65, 0x88, 0]));
    assert_eq!(v[1].timeline, CLOCK_ID);
    let frames: Vec<&crate::airplay::fake_mirror::VideoPacket> =
        v.iter().filter(|p| p.kind == 0).collect();
    assert!(frames.windows(2).all(|w| w[1].ts > w[0].ts));
    assert_eq!(frames[1].payload, nal(&[0x41, 0x9a, 1]));
    assert!(!frames[1].idr && frames[15].idr);
    // In-band SPS equal to the avcC one: no second codec packet.
    assert_eq!(v.iter().filter(|p| p.kind == 1).count(), 1);
    assert!(v.iter().any(|p| p.kind == 2), "heartbeat");
    // ~33 ms apart on the receiver's timeline (PTP anchored at the
    // SETUP headers: 1201707.448 s).
    let dt = frames[30].ts - frames[0].ts;
    let secs = dt as f64 / 4_294_967_296.0;
    assert!((0.9..1.2).contains(&secs), "{secs}");
    assert!(frames[0].ts >> 32 >= 1_201_707);

    // Audio: sequence from 1, RTP from 352, verbatim ALAC of our PCM.
    let a = &r.audio;
    assert!(a.len() > 20, "{}", a.len());
    assert_eq!((a[0].0, a[0].1), (1, 352));
    assert_eq!(a[1].1 - a[0].1, 352);
    assert_eq!(a[0].2.len(), 1416);
    // First sync: X bit, PTP form, rtp_play = rtp_now - 3748.
    assert_eq!(&r.sync[0][..4], &[0x90, 0xd7, 0, 4]);
    let play = u32::from_be_bytes(r.sync[0][4..8].try_into().unwrap());
    assert_eq!(
        play,
        352u32.wrapping_sub(Leads::new(None, true, false).audio_samples())
    );
    assert_eq!(&r.sync[0][20..28], &CLOCK_ID.to_be_bytes());
    assert!(r.sync.len() >= 2 && r.sync[1][0] == 0x80);
    // Retransmit answers for seq 1 and 2 carry the stored PT 96 copies.
    assert_eq!(r.retransmits.len(), 2);
    for (i, p) in r.retransmits.iter().enumerate() {
        assert_eq!(&p[..4], &[0x80, 0xd6, 0, 9]);
        assert_eq!(p[5], 96);
        assert_eq!(u16::from_be_bytes([p[6], p[7]]), i as u16 + 1);
    }
}

#[test]
fn audio_payload_is_verbatim_alac() {
    let fake = FakeMirror::start(Behaviour {
        nack_after: None,
        ..Behaviour::default()
    });
    let mut sink = connect(&fake, &MirrorOptions::default());
    sink.start(&video_info(), Some(&audio_info())).unwrap();
    let late = stream_with_stall(&mut sink, 10, None).late;
    wait_for("audio", || fake.rec().audio.len() >= 5);
    sink.stop().unwrap();
    let r = fake.rec();
    // Audio before the first video frame is dropped, so find the first
    // sent frame among the pushed ones; the rest follow in order.
    let first = (0..20u64)
        .find(|&src| alac_verbatim(&pcm(src)).unwrap() == r.audio[0].2)
        .expect("ALAC payload of a pushed frame");
    assert_eq!(r.audio[0].1, 352);
    for (k, (seq, ts, payload)) in r.audio.iter().take(5).enumerate() {
        assert_eq!(*seq as usize, k + 1);
        assert_eq!(*payload, alac_verbatim(&pcm(first + k as u64)).unwrap());
        if k > 0 {
            // 352 apart, unless a push came so late (a loaded machine)
            // that the clock re-anchored: then the RTP time has a gap.
            let step = ts.wrapping_sub(r.audio[k - 1].1);
            if late < Tolerance::DEFAULT.late / 2 {
                assert_eq!(step, 352, "{late:?}");
            } else {
                assert!((352..1 << 20).contains(&step), "{step} {late:?}");
            }
        }
    }
}

#[test]
fn receiver_closing_data_finishes() {
    let fake = FakeMirror::start(Behaviour {
        close_after_packets: Some(3),
        ..Behaviour::default()
    });
    let mut sink = connect(&fake, &MirrorOptions::default());
    sink.start(&video_info(), None).unwrap();
    let (_, sps, pps) = avcc();
    let mut end = None;
    for i in 0..200 {
        match sink.push(&video(i, &sps, &pps)) {
            Ok(SinkStatus::Finished) => {
                end = Some(SinkStatus::Finished);
                break;
            }
            Err(e) => panic!("the receiver ending mirroring is no failure: {e}"),
            _ => std::thread::sleep(Duration::from_millis(20)),
        }
    }
    assert_eq!(end, Some(SinkStatus::Finished));
    sink.stop().unwrap();
}

/// Pushes video until `push` says something other than Accepted or
/// Dropped.
fn push_until_end(sink: &mut MirrorSink<TcpStream>) -> Result<SinkStatus> {
    let (_, sps, pps) = avcc();
    let until = Instant::now() + Duration::from_secs(15);
    for i in 0.. {
        assert!(Instant::now() < until, "the sink never noticed");
        match sink.push(&video(i, &sps, &pps)) {
            Ok(SinkStatus::Accepted | SinkStatus::Dropped | SinkStatus::AudioPreroll) => {}
            other => return other,
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    unreachable!()
}

/// The receiver goes off the network: its connections break or go
/// quiet without the data connection being closed. That is a
/// failure (the session may reconnect), not the end of the session.
#[test]
fn vanished_receiver_fails_sink() {
    let fake = FakeMirror::start(Behaviour {
        nack_after: None,
        ..Behaviour::default()
    });
    let mut sink = connect(&fake, &MirrorOptions::default());
    sink.start(&video_info(), None).unwrap();
    stream(&mut sink, 5);
    fake.vanish();
    let e = push_until_end(&mut sink).unwrap_err();
    assert_ne!(e.kind(), crate::error::ErrorKind::Unsupported, "{e}");
    let t = Instant::now();
    let _ = sink.stop();
    assert!(t.elapsed() < Duration::from_secs(6), "{:?}", t.elapsed());
    // It serves the next connection as a new session.
    let mut again = connect(&fake, &MirrorOptions::default());
    again.start(&video_info(), None).unwrap();
    stream(&mut again, 5);
    wait_for("second session", || {
        fake.rec()
            .video
            .iter()
            .any(|p| p.session == 1 && p.kind == 0)
    });
    again.stop().unwrap();
}

/// `/feedback` goes unanswered: lost after the feedback timeout.
#[test]
fn unanswered_feedback_fails_sink() {
    let fake = FakeMirror::start(Behaviour {
        hang_feedback: true,
        nack_after: None,
        ..Behaviour::default()
    });
    let opts = MirrorOptions {
        feedback_timeout: Duration::from_millis(400),
        ..MirrorOptions::default()
    };
    let mut sink = connect(&fake, &opts);
    sink.start(&video_info(), None).unwrap();
    let t0 = Instant::now();
    let e = push_until_end(&mut sink).unwrap_err();
    assert_eq!(e.kind(), crate::error::ErrorKind::Timeout, "{e}");
    assert!(t0.elapsed() >= Duration::from_millis(400));
    let _ = sink.stop();
}

#[test]
fn receiver_keyframe_request() {
    let fake = FakeMirror::start(Behaviour {
        force_keyframe: true,
        nack_after: None,
        ..Behaviour::default()
    });
    let mut sink = connect(&fake, &MirrorOptions::default());
    sink.start(&video_info(), None).unwrap();
    let (_, sps, pps) = avcc();
    assert!(sink.push(&video(0, &sps, &pps)).unwrap() == SinkStatus::Accepted);
    wait_for("forceKeyFrame", || {
        sink.keyframe_need() == KeyframeNeed::Wanted
    });
    // The frames until the next IDR, which serves the request, go on.
    assert_eq!(
        sink.push(&video(1, &sps, &pps)).unwrap(),
        SinkStatus::Accepted
    );
    assert_eq!(sink.keyframe_need(), KeyframeNeed::Wanted);
    assert_eq!(
        sink.push(&video(15, &sps, &pps)).unwrap(),
        SinkStatus::Accepted
    );
    assert_eq!(sink.keyframe_need(), KeyframeNeed::None);
    sink.stop().unwrap();
}

#[test]
fn no_timing_headers_means_ntp_from_the_start() {
    // Third-party TVs (LG, Samsung Frame) advertise PTP but send no
    // timing headers, and may ignore a second pair-verify after an
    // abandoned PTP session (issue #5): NTP on the first connection.
    let fake = FakeMirror::start(Behaviour {
        no_timing_headers: true,
        nack_after: None,
        ..Behaviour::default()
    });
    let mut sink = connect(&fake, &MirrorOptions::default());
    assert!(matches!(sink.session.timeline, Timeline::Ntp));
    sink.start(&video_info(), Some(&audio_info())).unwrap();
    stream(&mut sink, 3);
    sink.stop().unwrap();
    let r = fake.rec();
    let protocols: Vec<&str> = r
        .setup_bodies
        .iter()
        .filter_map(|b| b.get("timingProtocol").and_then(Plist::as_str))
        .collect();
    assert_eq!(protocols, ["NTP"]);
    let infos = r.requests.iter().filter(|q| *q == "GET /info").count();
    let teardowns = r
        .requests
        .iter()
        .filter(|q| q.starts_with("TEARDOWN"))
        .count();
    assert_eq!((infos, teardowns), (2, 1), "{:?}", r.requests);
    assert!(r.video.iter().any(|p| p.kind == 0));
}

#[test]
fn ptp_without_anchor_falls_back_to_ntp() {
    let fake = FakeMirror::start(Behaviour {
        no_setup_timing_headers: true,
        nack_after: None,
        ..Behaviour::default()
    });
    let mut sink = connect(&fake, &MirrorOptions::default());
    assert!(matches!(sink.session.timeline, Timeline::Ntp));
    sink.start(&video_info(), Some(&audio_info())).unwrap();
    stream(&mut sink, 3);
    sink.stop().unwrap();
    let r = fake.rec();
    let protocols: Vec<&str> = r
        .setup_bodies
        .iter()
        .filter_map(|b| b.get("timingProtocol").and_then(Plist::as_str))
        .collect();
    assert_eq!(protocols, ["PTP", "NTP"]);
    // The failed PTP session was released before the retry.
    let first_teardown = r
        .requests
        .iter()
        .position(|q| q.starts_with("TEARDOWN"))
        .unwrap();
    let second_info = r
        .requests
        .iter()
        .skip(1)
        .position(|q| q == "GET /info")
        .unwrap()
        + 1;
    assert!(first_teardown < second_info, "{:?}", r.requests);
    assert!(r.video.iter().any(|p| p.kind == 0));
}

#[test]
fn ptp_failure_is_remembered() {
    let fake = FakeMirror::start(Behaviour {
        no_setup_timing_headers: true,
        nack_after: None,
        ..Behaviour::default()
    });
    let opts = MirrorOptions::default();
    let mut memory: Vec<ReceiverKey> = Vec::new();
    let mut sink =
        connect_full("fake".into(), &opts, &FAST, &mut memory, connector(&fake)).unwrap();
    sink.stop().unwrap();
    assert_eq!(memory, [fake_key()]);
    assert_eq!(timing_protocols(&fake), ["PTP", "NTP"]);
    // The next session asks for NTP at once, on one connection.
    let mut sink =
        connect_full("fake".into(), &opts, &FAST, &mut memory, connector(&fake)).unwrap();
    assert!(matches!(sink.session.timeline, Timeline::Ntp));
    sink.stop().unwrap();
    assert_eq!(timing_protocols(&fake), ["PTP", "NTP", "NTP"]);
    // Another software version tries PTP again.
    let mut other = vec![ReceiverKey {
        source_version: "960.14.0".into(),
        ..fake_key()
    }];
    let mut sink = connect_full("fake".into(), &opts, &FAST, &mut other, connector(&fake)).unwrap();
    sink.stop().unwrap();
    assert_eq!(timing_protocols(&fake)[3], "PTP");
}

#[test]
fn reconnect_waits_out_a_busy_receiver() {
    // Like the reported Samsung Frame: after the PTP SETUP it answers
    // neither the TEARDOWN nor the next connection's pairing for a
    // while. The cleanup TEARDOWN gives up after 2 s; the first two
    // reconnects start by 2.5 s, inside the 4 s, the third after 5 s
    // gets in (wide margins: a loaded CI runner is slow).
    const WAIT: Reconnect = Reconnect {
        pauses: &[
            Duration::from_millis(50),
            Duration::from_millis(50),
            Duration::from_millis(2500),
        ],
        timeout: Duration::from_millis(400),
    };
    let fake = FakeMirror::start(Behaviour {
        no_setup_timing_headers: true,
        deaf_after_ptp: Some(Duration::from_secs(4)),
        nack_after: None,
        ..Behaviour::default()
    });
    let mut memory: Vec<ReceiverKey> = Vec::new();
    let mut sink = connect_full(
        "fake".into(),
        &MirrorOptions::default(),
        &WAIT,
        &mut memory,
        connector(&fake),
    )
    .unwrap();
    assert!(matches!(sink.session.timeline, Timeline::Ntp));
    sink.start(&video_info(), Some(&audio_info())).unwrap();
    stream(&mut sink, 3);
    sink.stop().unwrap();
    assert_eq!(timing_protocols(&fake), ["PTP", "NTP"]);
    let verifies = fake
        .rec()
        .requests
        .iter()
        .filter(|q| *q == "POST /pair-verify")
        .count();
    assert_eq!(verifies, 3, "{:?}", fake.rec().requests);
    assert_eq!(memory, [fake_key()]);
}

#[test]
fn unreachable_after_ptp_failure_says_to_retry() {
    let fake = FakeMirror::start(Behaviour {
        no_setup_timing_headers: true,
        deaf_after_ptp: Some(Duration::from_secs(30)),
        nack_after: None,
        ..Behaviour::default()
    });
    const QUICK: Reconnect = Reconnect {
        pauses: &[Duration::from_millis(10), Duration::from_millis(10)],
        timeout: Duration::from_millis(200),
    };
    let mut memory: Vec<ReceiverKey> = Vec::new();
    let e = connect_full(
        "fake".into(),
        &MirrorOptions::default(),
        &QUICK,
        &mut memory,
        connector(&fake),
    )
    .err()
    .unwrap();
    assert_eq!(e.kind(), crate::error::ErrorKind::Timeout);
    assert!(e.message().contains("uses NTP from the start"), "{e}");
    // Remembered before the reconnect, so the next run skips PTP.
    assert_eq!(memory, [fake_key()]);
}

#[test]
fn stalled_receiver_fails_the_sink() {
    let fake = FakeMirror::start(Behaviour {
        stall_data: true,
        nack_after: None,
        ..Behaviour::default()
    });
    let mut sink = connect(&fake, &MirrorOptions::default());
    sink.start(&video_info(), None).unwrap();
    let (_, sps, pps) = avcc();
    let big = |i: u64| {
        let mut f = video(i, &sps, &pps);
        let mut d = f.data.to_vec();
        d.extend(nal(&vec![0x41; 256 * 1024]));
        f.data = d.into();
        f
    };
    let t0 = Instant::now();
    let mut dropped = 0;
    let err = loop {
        assert!(t0.elapsed() < Duration::from_secs(20), "never failed");
        match sink.push(&big(dropped % 15)) {
            Ok(SinkStatus::AudioPreroll) => {}
            Ok(SinkStatus::Dropped) => dropped += 1,
            Ok(_) => {}
            Err(e) => break e,
        }
        std::thread::sleep(Duration::from_millis(2));
    };
    assert!(dropped > 0, "queue never filled");
    assert_eq!(sink.keyframe_need(), KeyframeNeed::Required);
    assert_eq!(err.kind(), crate::error::ErrorKind::Timeout, "{err}");
    let t = Instant::now();
    sink.stop().unwrap();
    assert!(t.elapsed() < Duration::from_secs(3));
}

#[test]
fn legacy_profile_media() {
    let master = [0x25; 16];
    let eiv = [0xf0; 16];
    let fake = FakeMirror::start(Behaviour {
        legacy: Some((master, eiv)),
        nack_after: None,
        ..Behaviour::default()
    });
    let tcp = TcpStream::connect(fake.addr).unwrap();
    let opts = MirrorOptions::default();
    let mut session = Session::establish(
        RtspClient::new(tcp),
        fake.addr,
        fake.secret.clone(),
        false,
        &opts,
        &mut NoMemory,
    )
    .map_err(SetupError::into_error)
    .unwrap();
    // NTP (PTP needs HAP); no ChaCha audio key.
    assert!(matches!(session.timeline, Timeline::Ntp));
    assert!(session.audio.key.is_none());
    // The fake does no FairPlay; give the session fixed keys.
    session.fairplay = Some(crate::airplay::session::FairPlayKeys {
        master,
        eiv,
        ekey: [0; 72],
    });
    let mut sink = MirrorSink::new("legacy".into(), session, &opts);
    sink.start(&video_info(), Some(&audio_info())).unwrap();
    stream(&mut sink, 32);
    wait_for("media", || {
        let r = fake.rec();
        r.video.iter().filter(|p| p.kind == 0).count() == 32 && r.audio.len() > 5
    });
    sink.stop().unwrap();
    let r = fake.rec();
    assert_eq!(r.event_replies, 1, "plaintext event channel");
    let frames: Vec<_> = r.video.iter().filter(|p| p.kind == 0).collect();
    let padded = |n: &[u8]| [&PADDING[..], &nal(n)].concat();
    assert_eq!(frames[0].payload, padded(&[0x65, 0x88, 0]));
    assert_eq!(frames[19].payload, padded(&[0x41, 0x9a, 19]));
    // The second keyframe has the parameter sets, in case the first was lost.
    let (_, sps, pps) = avcc();
    let again = [nal(&sps), nal(&pps), nal(&[0x65, 0x88, 15])].concat();
    assert_eq!(frames[15].payload, again);
    assert_eq!(frames[30].payload, padded(&[0x65, 0x88, 30]));
    assert_eq!(frames[0].timeline, 0);
    let first = (0..20u64)
        .find(|&src| alac_verbatim(&pcm(src)).unwrap() == r.audio[0].2)
        .expect("CBC audio decrypts to a pushed frame");
    assert_eq!(r.audio[1].2, alac_verbatim(&pcm(first + 1)).unwrap());
    // The legacy SETUP #1 carries the FairPlay root fields... only when
    // FairPlay ran during setup, which the fake cannot do.
    assert!(r.setup_bodies[0].get("ekey").is_none());
    assert_eq!(
        r.setup_bodies[0]
            .get("timingProtocol")
            .and_then(Plist::as_str),
        Some("NTP")
    );
}

/// Legacy without FairPlay (untested on any receiver): random
/// `shk` keys the AES-CTR video, audio goes in the clear, no ekey.
#[test]
fn legacy_without_fairplay() {
    let fake = FakeMirror::start(Behaviour {
        legacy: Some(([0; 16], [0; 16])),
        legacy_no_fairplay: true,
        nack_after: None,
        ..Behaviour::default()
    });
    let tcp = TcpStream::connect(fake.addr).unwrap();
    let opts = MirrorOptions::default();
    let session = Session::establish(
        RtspClient::new(tcp),
        fake.addr,
        fake.secret.clone(),
        false,
        &opts,
        &mut NoMemory,
    )
    .map_err(SetupError::into_error)
    .unwrap();
    assert!(session.fairplay.is_none());
    let mut sink = MirrorSink::new("legacy".into(), session, &opts);
    sink.start(&video_info(), Some(&audio_info())).unwrap();
    stream(&mut sink, 10);
    wait_for("media", || {
        let r = fake.rec();
        r.video.iter().filter(|p| p.kind == 0).count() == 10 && r.audio.len() > 3
    });
    sink.stop().unwrap();
    let r = fake.rec();
    assert!(r.setup_bodies.iter().all(|b| b.get("ekey").is_none()));
    let frames: Vec<_> = r.video.iter().filter(|p| p.kind == 0).collect();
    let padded = |n: &[u8]| [&PADDING[..], &nal(n)].concat();
    assert_eq!(frames[0].payload, padded(&[0x65, 0x88, 0]));
    assert_eq!(frames[9].payload, padded(&[0x41, 0x9a, 9]));
    assert!((0..20u64).any(|src| alac_verbatim(&pcm(src)).unwrap() == r.audio[0].2));
}

/// A receiver offering FairPlay with the HAP profile: a build without
/// FairPlay skips it (placeholder keys), a build with it tries
/// `/fp-setup` (404 from the fake) and goes on without. Both stream.
#[test]
fn hap_receiver_offering_fairplay_streams_either_way() {
    let fake = FakeMirror::start(Behaviour {
        fairplay_bit: true,
        nack_after: None,
        ..Behaviour::default()
    });
    let opts = MirrorOptions::default();
    let mut sink = connect(&fake, &opts);
    assert!(sink.session.fairplay.is_none());
    sink.start(&video_info(), Some(&audio_info())).unwrap();
    stream(&mut sink, 5);
    wait_for("video", || {
        fake.rec().video.iter().filter(|p| p.kind == 0).count() == 5
    });
    sink.stop().unwrap();
    let tried = fake.rec().requests.iter().any(|r| r.contains("/fp-setup"));
    assert_eq!(tried, crate::airplay::session::FAIRPLAY_BUILT);
}

/// The legacy profile with feature 14 needs FairPlay: without it the
/// session fails with `fairplay-required` before SETUP.
#[test]
fn legacy_receiver_needs_fairplay() {
    let fake = FakeMirror::start(Behaviour {
        legacy: Some(([0; 16], [0; 16])),
        legacy_no_fairplay: true,
        fairplay_bit: true,
        nack_after: None,
        ..Behaviour::default()
    });
    let tcp = TcpStream::connect(fake.addr).unwrap();
    let r = Session::establish(
        RtspClient::new(tcp),
        fake.addr,
        fake.secret.clone(),
        false,
        &MirrorOptions::default(),
        &mut NoMemory,
    )
    .map_err(SetupError::into_error);
    if crate::airplay::session::FAIRPLAY_BUILT {
        // /fp-setup is 404: legacy without FairPlay, as before.
        assert!(r.unwrap().fairplay.is_none());
    } else {
        let e = r.err().unwrap();
        assert_eq!(e.code(), Some("fairplay-required"), "{e}");
        assert!(e.to_string().contains("`fairplay` feature"), "{e}");
        assert!(fake.rec().setup_bodies.is_empty());
    }
}

/// A receiver that refuses the session after FairPlay was skipped:
/// `fairplay-required` (with FairPlay built in, the refusal itself).
#[test]
fn refusal_without_fairplay_names_it() {
    let fake = FakeMirror::start(Behaviour {
        fairplay_bit: true,
        refuse_session_setup: Some(403),
        nack_after: None,
        ..Behaviour::default()
    });
    let tcp = TcpStream::connect(fake.addr).unwrap();
    let e = Session::establish(
        RtspClient::new(tcp),
        fake.addr,
        fake.secret.clone(),
        true,
        &MirrorOptions::default(),
        &mut NoMemory,
    )
    .map_err(SetupError::into_error)
    .err()
    .unwrap();
    assert_eq!(
        e.code() == Some("fairplay-required"),
        !crate::airplay::session::FAIRPLAY_BUILT,
        "{e}"
    );
}

/// Regression (audio stopped on a QuickTime recording): when the
/// source stalls and the media clock re-anchors, the RTP timestamps
/// get the same gap, so every sync packet stays on one sample<->time
/// line (the receiver keeps its first mapping and would otherwise
/// count every later packet as late).
#[test]
fn source_stall_keeps_audio_mapping() {
    let fake = FakeMirror::start(Behaviour {
        nack_after: None,
        ..Behaviour::default()
    });
    let mut sink = connect(&fake, &MirrorOptions::default());
    sink.start(&video_info(), Some(&audio_info())).unwrap();
    let stall = Duration::from_millis(400);
    let st = stream_with_stall(&mut sink, 84, Some((36, stall)));
    wait_for("sync after the stall", || fake.rec().sync.len() >= 3);
    sink.stop().unwrap();
    let r = fake.rec();
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    let samples_ms = |n: u32| n as i32 as f64 * 1000.0 / 44_100.0;
    // The received packets by audio frame (the payload tells which).
    let index: std::collections::HashMap<Vec<u8>, usize> = (0..st.origins_ms.len())
        .map(|a| (alac_verbatim(&pcm(a as u64)).unwrap(), a))
        .collect();
    let got: Vec<(usize, u32)> = r
        .audio
        .iter()
        .map(|(_, rtp, payload)| (index[payload], *rtp))
        .collect();
    let (a0, rtp0) = got[0];
    let origin0 = st.origins_ms[a0];
    // RTP gaps (beyond 352 per frame) appear exactly where and by as
    // much as the clock re-anchored (moved its origin), so every
    // packet stays on the first sample<->time line.
    let mut gaps_ms = Vec::new();
    let mut last_gap = 0.0;
    for &(a, rtp) in &got {
        let gap = samples_ms(rtp.wrapping_sub(rtp0).wrapping_sub((a - a0) as u32 * 352));
        let moved = st.origins_ms[a] - origin0;
        assert!(
            (gap - moved).abs() < 0.1,
            "audio frame {a}: RTP gap {gap} ms, clock moved {moved} ms since frame {a0}"
        );
        if gap - last_gap > 0.1 {
            gaps_ms.push(gap - last_gap);
        }
        last_gap = gap;
    }
    // The re-anchors add up to the real stall plus lateness: the
    // origin starts at the first push (or at a re-anchor before audio
    // started) and ends at a frame after the stall, each at most
    // `late` plus the audio's lag behind video (one frame) after the
    // schedule. Each re-anchor is a frame more than Tolerance::DEFAULT.late late.
    let (late_ms, stall_ms) = (ms(st.late + FRAME) + 5.0, ms(stall));
    let end = *st.origins_ms.last().unwrap();
    let what = format!(
        "gaps {gaps_ms:?} ms, {:?} late, origins {origin0} -> {end} ms",
        st.late
    );
    assert!((-1.0..=late_ms).contains(&origin0), "{what}");
    assert!(
        (stall_ms - 1.0..=stall_ms + late_ms).contains(&end),
        "{what}"
    );
    let total: f64 = gaps_ms.iter().sum();
    assert!(
        (stall_ms - origin0 - 1.0..=stall_ms + late_ms).contains(&total),
        "{what}"
    );
    assert!(
        gaps_ms
            .iter()
            .all(|&g| g >= ms(Tolerance::DEFAULT.late) - 1.0),
        "{what}"
    );
    // On an idle machine no push is Tolerance::DEFAULT.late late: the stall is
    // the one re-anchor.
    if late_ms < ms(Tolerance::DEFAULT.late) {
        assert_eq!(gaps_ms.len(), 1, "{what}");
    }
    // Every sync packet: (rtp_play, T ns). All on one line.
    let points: Vec<(u32, u64)> = r
        .sync
        .iter()
        .map(|p| {
            (
                u32::from_be_bytes(p[4..8].try_into().unwrap()),
                u64::from_be_bytes(p[8..16].try_into().unwrap()),
            )
        })
        .collect();
    let (r0, t0) = points[0];
    for &(rtp, t) in &points[1..] {
        let by_rtp = rtp.wrapping_sub(r0) as f64 / 44_100.0;
        let by_time = (t - t0) as f64 / 1e9;
        assert!(
            (by_rtp - by_time).abs() < 0.003,
            "sync mapping moved: {by_rtp} s of samples vs {by_time} s"
        );
    }
    // Only the first sync packet has the X bit.
    assert!(r.sync[1..].iter().all(|p| p[0] == 0x80));
}

/// UDP from another sender reaching the fake's audio ports (a sink of
/// another test still sending to a port that was freed and reused) is
/// ignored and counted; before, it failed authentication and killed
/// the fake's audio thread (seen once in a loaded run).
#[test]
fn fake_receiver_ignores_stray_udp() {
    let fake = FakeMirror::start(Behaviour {
        nack_after: None,
        ..Behaviour::default()
    });
    let mut sink = connect(&fake, &MirrorOptions::default());
    sink.start(&video_info(), Some(&audio_info())).unwrap();
    let ports = sink.session.audio.ports.unwrap();
    let ip = fake.addr.ip();
    let (data, rtcp) = ((ip, ports.rtp), (ip, ports.rtcp));
    let stray = UdpSocket::bind("127.0.0.1:0").unwrap();
    let mut junk = vec![0x80u8, 0x60, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0];
    junk.extend_from_slice(&[7; 40]);
    let send = || {
        stray.send_to(&junk, data).unwrap();
        stray.send_to(&junk, rtcp).unwrap();
    };
    // Before our sender's first packet, and between its packets.
    send();
    stream(&mut sink, 10);
    send();
    stream(&mut sink, 10);
    wait_for("audio, sync and four strays", || {
        let r = fake.rec();
        !r.audio.is_empty() && !r.sync.is_empty() && r.strays == 4
    });
    sink.stop().unwrap();
    let r = fake.rec();
    assert_eq!(r.strays, 4);
    // Only our sync packets (type 0x57, marker set) got through.
    assert!(r.sync.iter().all(|p| p[1] == 0xd7));
}

/// A receiver that stops answering must not make `stop` (Ctrl-C) wait
/// for the 30 s request timeout of the pending `/feedback`.
#[test]
fn stop_is_bounded_when_the_receiver_hangs() {
    let fake = FakeMirror::start(Behaviour {
        hang_feedback: true,
        nack_after: None,
        ..Behaviour::default()
    });
    let mut sink = connect(&fake, &MirrorOptions::default());
    sink.start(&video_info(), Some(&audio_info())).unwrap();
    stream(&mut sink, 5);
    wait_for("feedback", || {
        fake.rec().requests.iter().any(|r| r == "POST /feedback")
    });
    let t = Instant::now();
    let _ = sink.stop();
    assert!(t.elapsed() < Duration::from_secs(6), "{:?}", t.elapsed());
}

/// A network that takes a little all the time never times a write out;
/// `stop` does not wait for the frame either.
#[test]
fn stop_is_bounded_on_a_trickling_network() {
    let fake = FakeMirror::start(Behaviour {
        data_rate: Some(Arc::new(20_000.into())),
        nack_after: None,
        ..Behaviour::default()
    });
    let mut sink = connect(&fake, &MirrorOptions::default());
    sink.start(&video_info(), None).unwrap();
    let (_, sps, pps) = avcc();
    let mut big = video(0, &sps, &pps);
    big.data = [&big.data[..], &nal(&vec![0x41; 2 << 20])].concat().into();
    assert_eq!(sink.push(&big).unwrap(), SinkStatus::Accepted);
    wait_for("the write", || {
        sink.video_progress().backlog > Duration::ZERO
    });
    std::thread::sleep(Duration::from_millis(100));
    let t = Instant::now();
    sink.stop().unwrap();
    assert!(t.elapsed() < Duration::from_secs(4), "{:?}", t.elapsed());
}

/// What the statistics say was sent is what the receiver got.
#[test]
fn counts_what_was_sent() {
    let fake = FakeMirror::start(Behaviour {
        nack_after: None,
        ..Behaviour::default()
    });
    let mut sink = connect(&fake, &MirrorOptions::default());
    sink.start(&video_info(), None).unwrap();
    stream(&mut sink, 20);
    wait_for("video", || {
        fake.rec().video.iter().filter(|p| p.kind == 0).count() == 20
    });
    sink.stop().unwrap();
    let r = fake.rec();
    let frames = r.video.iter().filter(|p| p.kind == 0);
    // Header, payload, tag.
    let bytes: usize = frames.map(|p| 128 + p.payload.len() + 16).sum();
    let p = sink.video_progress();
    assert_eq!((p.sent, p.bytes_sent, p.dropped), (20, bytes as u64, 0));
}

#[test]
fn eof_after_teardown_is_a_clean_stop() {
    let fake = FakeMirror::start(Behaviour {
        teardown_eof: true,
        nack_after: None,
        ..Behaviour::default()
    });
    let mut sink = connect(&fake, &MirrorOptions::default());
    sink.start(&video_info(), Some(&audio_info())).unwrap();
    stream(&mut sink, 5);
    sink.stop().unwrap();
    assert!(fake.rec().teardown);
}

#[test]
fn media_first_ordering() {
    let fake = FakeMirror::start(Behaviour {
        refuse_session_setup: Some(455),
        nack_after: None,
        ..Behaviour::default()
    });
    let opts = MirrorOptions::default();
    let mut sink = connect(&fake, &opts);
    sink.start(&video_info(), Some(&audio_info())).unwrap();
    stream(&mut sink, 5);
    sink.stop().unwrap();
    let r = fake.rec();
    let audio_uri = format!("rtsp://{}/{}", fake.addr, sink.session.audio_id);
    assert_eq!(
        r.requests[..6],
        [
            "GET /info".to_string(),
            format!("SETUP {audio_uri}"),
            format!("SETUP {audio_uri}"),
            "GET /info".into(),
            format!("SETUP rtsp://{}/{}", fake.addr, sink.session.video_id),
            format!("RECORD {audio_uri}"),
        ]
    );
    // The media-first SETUP carries the session and the stream.
    let mf = &r.setup_bodies[1];
    assert!(mf.get("sessionUUID").is_some() && mf.get("streams").is_some());
    assert!(mf.get("updateSessionRequest").is_none());
    assert!(r.video.iter().any(|p| p.kind == 0));
}

#[test]
fn ntp_session() {
    let fake = FakeMirror::start(Behaviour {
        nack_after: None,
        ..Behaviour::default()
    });
    let opts = MirrorOptions {
        ptp: false,
        ..MirrorOptions::default()
    };
    let mut sink = connect(&fake, &opts);
    assert!(matches!(sink.session.timeline, Timeline::Ntp));
    assert_eq!(sink.capabilities().min_latency_ms, Some(750));
    sink.start(&video_info(), Some(&audio_info())).unwrap();
    stream(&mut sink, 5);
    wait_for("sync", || !fake.rec().sync.is_empty());
    sink.stop().unwrap();
    let r = fake.rec();
    assert_eq!(
        r.setup_bodies[0]
            .get("timingProtocol")
            .and_then(Plist::as_str),
        Some("NTP")
    );
    assert!(r.setup_bodies[0].get("timingPort").is_some());
    let audio = &r.setup_bodies[1]
        .get("streams")
        .unwrap()
        .as_array()
        .unwrap()[0];
    assert_eq!(
        audio.get("latencyMax").and_then(Plist::as_i128),
        Some(33_075)
    );
    let video = &r.setup_bodies[2]
        .get("streams")
        .unwrap()
        .as_array()
        .unwrap()[0];
    assert_eq!(video.get("latencyMs").and_then(Plist::as_i128), Some(750));
    assert_eq!(&r.sync[0][..2], &[0x90, 0xd4]);
    assert_eq!(r.sync[0].len(), 20);
    let f = r.video.iter().find(|p| p.kind == 0).unwrap();
    assert_eq!(f.timeline, 0);
}
