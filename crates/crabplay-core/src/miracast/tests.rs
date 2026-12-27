use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::fake_sink::{Behaviour, FakeSink};
use crate::ctx::Ctx;
use crate::error::{ErrorKind, Result};
use crate::media::clock::{MediaClock, SessionClock, Tolerance};
use crate::net::direct::{Direct, DirectGroup, DirectLink};
use crate::net::receiver::{tests::display, Receiver};
use crate::net::target::{Place, Target, UNREACHABLE};
use crate::session::contract::{self, Screen};
use crate::storage::Storage;
use crate::types::{
    AudioInfo, EncodedFrame, KeyframeNeed, Protocol, Sink, SinkStatus, TrackKind, VideoCodec,
    VideoInfo, Wish, PCM_FRAME, VIDEO_CLOCK_RATE,
};
use crate::util::ratio::Ratio;
use crate::util::vectors;

#[test]
fn keeps_the_contract_of_every_sink() {
    contract::sink(FakeSink::tv);
}

const WISH: Wish = Wish {
    latency_ms: None,
    audio: true,
    explicit_size: false,
    again: false,
};
const FPS: u32 = 25;
const RATE: u32 = 48_000;
/// Access units of which only the beginning is real.
const KEYFRAME: &[u8] = &[0, 0, 0, 3, 0x65, 0x88, 1];
const PICTURE: &[u8] = &[0, 0, 0, 3, 0x41, 0x88, 1];

fn ctx() -> Ctx {
    Ctx::new(Storage::memory())
}

fn wait(what: &str, mut done: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < until, "never saw {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// 440 Hz, as stereo.
fn tone(sample: u32) -> [i16; 2] {
    let turn = f64::from(sample) * 440.0 / f64::from(RATE);
    [((turn * std::f64::consts::TAU).sin() * 8000.0) as i16; 2]
}

/// The configuration of a picture that nobody can decode, but whose parameter
/// sets are real.
fn vector() -> Vec<u8> {
    let vectors = vectors::load("airplay-mirror/video.txt");
    let record = "avcC record for codec packet";
    let record = vectors.iter().find(|v| v.name() == record);
    record.unwrap().hex("payload")
}

/// A sink that plays a picture and a tone.
struct Session {
    sink: Box<dyn Sink>,
    epoch: Instant,
    pictures: u32,
    sounds: u32,
}

impl Session {
    fn start(tv: &FakeSink) -> Result<Session> {
        Session::start_on(tv.open(&WISH, &ctx())?, vector())
    }

    /// `avcc`: the decoder configuration of the pictures to come.
    fn start_on(mut sink: Box<dyn Sink>, avcc: Vec<u8>) -> Result<Session> {
        let video = VideoInfo {
            codec: VideoCodec::H264,
            width: 640,
            height: 480,
            fps: Ratio::integer(FPS),
            avcc,
        };
        let audio = AudioInfo {
            sample_rate: RATE,
            channels: 2,
        };
        let clock = SessionClock::new(Arc::new(MediaClock::new()));
        sink.set_clock(clock.clone());
        sink.start(&video, Some(&audio))?;
        let epoch = Instant::now();
        let clock = clock.clock();
        clock.schedule(0, VIDEO_CLOCK_RATE, epoch, Tolerance::DEFAULT);
        Ok(Session {
            sink,
            epoch,
            pictures: 0,
            sounds: 0,
        })
    }

    /// Waits until it is time for the next picture.
    fn sleep(&self) {
        let due = self.epoch + Duration::from_secs(1) * self.pictures / FPS;
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
    }

    /// The next picture and its sound.
    fn show(&mut self, keyframe: bool, data: Vec<u8>) -> Result<SinkStatus> {
        self.sleep();
        let status = self.sink.push(&EncodedFrame {
            track: TrackKind::Video,
            pts: u64::from(self.pictures * VIDEO_CLOCK_RATE / FPS),
            keyframe,
            data: data.into(),
        })?;
        self.pictures += 1;
        while self.sounds * PCM_FRAME * FPS < self.pictures * RATE {
            let first = self.sounds * PCM_FRAME;
            let samples = (first..first + PCM_FRAME).flat_map(tone);
            self.sink.push(&EncodedFrame {
                track: TrackKind::Audio,
                pts: first.into(),
                keyframe: true,
                data: samples.flat_map(i16::to_le_bytes).collect(),
            })?;
            self.sounds += 1;
        }
        Ok(status)
    }

    /// Plays on for so many pictures, with keyframes when the sink wants
    /// them. Returns the numbers of those.
    fn play(&mut self, count: u32) -> Result<Vec<u32>> {
        let mut keyframes = Vec::new();
        for _ in 0..count {
            self.sleep();
            let keyframe = self.sink.keyframe_need() != KeyframeNeed::None;
            keyframes.extend(keyframe.then_some(self.pictures));
            let data = if keyframe { KEYFRAME } else { PICTURE };
            self.show(keyframe, data.to_vec())?;
        }
        Ok(keyframes)
    }

    fn plays_until_finished(&mut self) {
        wait("the end", || {
            self.show(false, PICTURE.to_vec()).unwrap() == SinkStatus::Finished
        });
    }
}

/// Every message in its order and with the numbers that receivers expect, and
/// a stream that ffmpeg decodes without a complaint.
#[test]
#[cfg(feature = "ffmpeg")]
fn a_session_from_beginning_to_end() {
    use crate::media::h264;
    use crate::media::oracle;
    let options = "-s 640x480 -profile:v baseline -tune zerolatency -g 25 -b:v 2M";
    let options: Vec<&str> = options.split(' ').collect();
    let Some((config, frames)) = oracle::h264(&options) else {
        return;
    };
    let tv = FakeSink::tv();
    let mut session =
        Session::start_on(tv.open(&WISH, &ctx()).unwrap(), config.to_bytes().unwrap()).unwrap();
    for frame in &frames {
        session.show(frame.keyframe, frame.data.to_vec()).unwrap();
    }
    wait("all pictures", || {
        tv.recorded().pictures.len() == frames.len()
    });
    std::thread::sleep(Duration::from_millis(100));
    session.sink.stop().unwrap();
    let progress = session.sink.video_progress();
    assert_eq!((progress.sent, progress.dropped), (100, 0));
    wait("the goodbye", || tv.recorded().stopped);

    let recorded = tv.recorded();
    let requests: Vec<&str> = recorded.requests.iter().map(String::as_str).collect();
    let [options, questions, terms, setup, .., teardown] = requests[..] else {
        panic!("{requests:?}");
    };
    assert_eq!(options, "1 OPTIONS ");
    assert_eq!(
        questions,
        "2 GET_PARAMETER wfd_video_formats\r\nwfd_audio_codecs\r\nwfd_client_rtp_ports\r\n"
    );
    let format = "3 SET_PARAMETER wfd_video_formats: 00 00 01 01 00000001 ";
    assert!(terms.starts_with(format), "{terms}");
    assert!(terms.contains("\r\nwfd_audio_codecs: LPCM 00000002 00\r\n"));
    assert!(terms.contains("rtsp://127.0.0.1/wfd1.0/streamid=0 none\r\n"));
    assert_eq!(setup, "4 SET_PARAMETER wfd_trigger_method: SETUP\r\n");
    assert!(teardown.ends_with(" SET_PARAMETER wfd_trigger_method: TEARDOWN\r\n"));

    // The clock of the packets is the one of the stream, and runs on.
    assert_eq!(recorded.lost, 0);
    let mut steps = recorded.times.windows(2).map(|t| t[1].wrapping_sub(t[0]));
    assert!(steps.all(|step| step < VIDEO_CLOCK_RATE / 10));

    // The pictures come out as they went in, with the promised level.
    let plain: Vec<u8> = recorded
        .pictures
        .iter()
        .flat_map(|p| &p.data)
        .copied()
        .collect();
    let sps = h264::annexb_nals(&plain).find(|nal| nal[0] & 0x1f == 7);
    let sps = h264::parse_sps(sps.unwrap()).unwrap();
    assert_eq!((sps.profile_idc, sps.constraint_flags), (66, 0xc0));
    assert_eq!((sps.level_idc, sps.max_num_reorder_frames), (31, Some(0)));
    let decode = "-map 0:v -fps_mode passthrough -f rawvideo -";
    let decoded = oracle::read_back("ffmpeg", &plain, decode);
    let original: Vec<u8> = frames
        .iter()
        .flat_map(|f| {
            let mut out = Vec::new();
            crate::media::ts::annex_b(&f.data, &config, &mut out).unwrap();
            out
        })
        .collect();
    assert!(decoded == oracle::read_back("ffmpeg", &original, decode));

    // The tone has no gap, but for the silence before and after it.
    let sound = &recorded.sound;
    assert!(sound
        .windows(2)
        .all(|w| w[1].pts.abs_diff(w[0].pts + 900) <= 450));
    let heard: Vec<i16> = sound
        .iter()
        .flat_map(|unit| unit.data.chunks(2))
        .map(|s| i16::from_be_bytes([s[0], s[1]]))
        .collect();
    let first = heard.iter().position(|s| *s != 0).unwrap() / 2 - 1;
    let expected: Vec<i16> = (0..RATE * 3).flat_map(tone).collect();
    assert!(heard[2 * first..].starts_with(&expected));
    // It goes with the picture: both began at the same time.
    let begin = sound[first / 480].pts + (first as u64 % 480) * 90 / 48;
    assert!(begin.abs_diff(recorded.pictures[0].pts) <= 2);
}

/// Each does something its own way.
#[test]
fn receivers_with_habits() {
    let habits: [fn(&mut Behaviour); 5] = [
        |b| b.alliance = true,
        |b| b.stumbles = true,
        |b| b.terse = true,
        // It only decodes AAC.
        |b| b.audio = "AAC 00000007 00",
        |b| {
            b.video = "00 00 02 01 00000001 0 0 00 0000 0000 00 none none";
            b.audio = "none";
        },
    ];
    std::thread::scope(|scope| {
        for habit in habits {
            scope.spawn(move || {
                let mut behaviour = Behaviour::default();
                habit(&mut behaviour);
                let tv = FakeSink::start(behaviour.clone());
                let mut session = Session::start(&tv).unwrap();
                session.play(20).unwrap();
                wait("the pictures", || tv.recorded().pictures.len() == 20);
                session.sink.stop().unwrap();
                let recorded = tv.recorded();
                match behaviour.audio {
                    "none" => assert!(recorded.sound.is_empty()),
                    // ADTS.
                    "AAC 00000007 00" => {
                        assert!(recorded.sound.len() > 20);
                        assert!(recorded.sound.iter().all(|s| s.data[..2] == [0xff, 0xf1]));
                        let mut gaps = recorded.sound.windows(2).map(|w| w[1].pts - w[0].pts);
                        assert!(gaps.all(|gap| gap.abs_diff(1920) <= 960));
                    }
                    _ => assert!(recorded.sound.len() > 60),
                }
            });
        }
    });
}

#[test]
fn says_why_it_does_not_connect() {
    let open = |behaviour| {
        FakeSink::start(behaviour)
            .open(&WISH, &ctx())
            .err()
            .unwrap()
    };
    let e = open(Behaviour {
        hangs_up: true,
        ..Behaviour::default()
    });
    assert_eq!(e.code(), Some("blocked"), "{e}");
    assert!(e.message().contains("firewall"), "{e}");
    let e = open(Behaviour {
        declines: true,
        ..Behaviour::default()
    });
    assert_eq!(e.code(), Some("refused"), "{e}");
    let e = open(Behaviour {
        video: "none",
        ..Behaviour::default()
    });
    assert_eq!(e.kind(), ErrorKind::Unsupported, "{e}");

    // Nobody listens there.
    let mut target = FakeSink::tv().target();
    target.addr.set_port(9);
    let e = super::connect(&target, &WISH, &ctx()).err().unwrap();
    assert_eq!(e.code(), Some(UNREACHABLE), "{e}");

    // It refuses what it offered.
    let tv = FakeSink::start(Behaviour {
        refuses_format: true,
        ..Behaviour::default()
    });
    let e = Session::start(&tv).err().unwrap();
    assert_eq!(e.kind(), ErrorKind::Unsupported, "{e}");
    wait("the goodbye", || tv.recorded().stopped);
}

/// Somebody has to press a button at the receiver, but gives up here.
#[test]
fn a_stop_ends_the_wait_for_the_receiver() {
    let tv = FakeSink::start(Behaviour {
        hesitates: true,
        ..Behaviour::default()
    });
    let ctx = ctx();
    let stop = ctx.stop.clone();
    let user = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        stop.request();
        Instant::now()
    });
    let e = tv.open(&WISH, &ctx).err().unwrap();
    assert_eq!(e.code(), Some("stopped"));
    assert!(user.join().unwrap().elapsed() < Duration::from_secs(1));
    wait("the goodbye", || tv.recorded().stopped);
}

#[test]
fn does_what_the_receiver_asks_for() {
    let tv = FakeSink::tv();
    let mut session = Session::start(&tv).unwrap();
    // One to begin with, and two more in case its player was not ready.
    let keyframes = session.play(3 * FPS).unwrap();
    assert_eq!((keyframes.len(), keyframes[0]), (3, 0));
    tv.ask("SET_PARAMETER wfd_idr_request\r\n");
    wait("the wish", || {
        session.sink.keyframe_need() == KeyframeNeed::Wanted
    });
    assert_eq!(session.play(5).unwrap().len(), 1);

    tv.ask("PAUSE");
    wait("the pause", || {
        session.show(true, KEYFRAME.to_vec()).unwrap() == SinkStatus::Dropped
    });
    std::thread::sleep(Duration::from_millis(200));
    tv.pictures();
    session.play(10).unwrap();
    assert_eq!(tv.pictures().len(), 0);
    tv.ask("PLAY");
    wait("the end of the pause", || {
        session.sink.keyframe_need() == KeyframeNeed::Required
    });
    assert_eq!(session.play(5).unwrap().len(), 1);
    wait("pictures again", || !tv.pictures().is_empty());
}

/// The sound alone needs more than the network carries. Both go on, and what
/// arrives is no older than usual.
#[test]
fn a_slow_network_gets_sound_and_picture() {
    let tv = FakeSink::tv();
    let mut session = Session::start(&tv).unwrap();
    session.play(10).unwrap();
    tv.slow_down(1_200_000 / 8);
    session.play(10).unwrap();
    tv.pictures();
    let heard = tv.sound();
    session.play(3 * FPS).unwrap();
    let pictures = tv.pictures();
    assert!(pictures.len() > 50, "{}", pictures.len());
    let late = pictures
        .iter()
        .map(|p| p.at.saturating_duration_since(p.due));
    assert!(late.max().unwrap() < Duration::from_millis(100));
    let heard = tv.sound() - heard;
    assert!(heard > Duration::from_secs(1), "{heard:?}");

    // Nothing that is old follows.
    tv.slow_down(0);
    let heard = tv.sound();
    session.play(10).unwrap();
    let heard = tv.sound() - heard;
    assert!(heard < Duration::from_millis(600), "{heard:?}");
    session.sink.stop().unwrap();
}

#[test]
fn notices_every_way_to_leave() {
    for request in ["TEARDOWN", "hang up"] {
        let tv = FakeSink::tv();
        let mut session = Session::start(&tv).unwrap();
        session.play(3).unwrap();
        tv.ask(request);
        session.plays_until_finished();
    }
}

/// A TV that Wi-Fi Direct found, and `there` on the network as well.
fn nearby(there: Option<SocketAddr>) -> Target {
    let mut display = display("TV", "127.0.0.1");
    display.mac = Some([2, 0, 0, 0, 0, 1]);
    match there {
        Some(addr) => display.endpoint.as_mut().unwrap().port = addr.port(),
        None => display.endpoint = None,
    }
    let receiver = Receiver {
        miracast: Some(display),
        ..Receiver::default()
    };
    let place = Place::Found(Box::new(receiver));
    place.target(Protocol::Miracast).unwrap()
}

fn ctx_with(link: impl DirectLink + 'static) -> Ctx {
    Ctx {
        direct: Some(Direct::new(link)),
        ..ctx()
    }
}

#[test]
fn joins_a_receiver_that_is_not_on_the_network() {
    let tv = FakeSink::start(Behaviour {
        stumbles: true,
        ..Behaviour::default()
    });
    let ctx = ctx_with(tv.link());
    for _ in 0..2 {
        let sink = tv.open_at(&nearby(None), &WISH, &ctx).unwrap();
        assert_eq!(sink.capabilities().max_height, 1080);
        let mut session = Session::start_on(sink, vector()).unwrap();
        session.play(5).unwrap();
        wait("the pictures", || tv.recorded().pictures.len() == 5);
        tv.pictures();
        assert!(!tv.recorded().stopped);
        session.sink.stop().unwrap();
        wait("the end of the group", || {
            std::mem::take(&mut tv.recorded().stopped)
        });
    }

    // Less is sent over a slow channel.
    let mut link = tv.link();
    link.mhz = 2437;
    let sink = tv.open_at(&nearby(None), &WISH, &ctx_with(link)).unwrap();
    let caps = sink.capabilities();
    assert_eq!(caps.max_height, 720);
    assert_eq!(caps.max_bitrate_kbps, Some(6_000));

    let e = tv.open_at(&nearby(None), &WISH, &self::ctx()).err();
    let e = e.unwrap();
    assert_eq!(e.kind(), ErrorKind::Unsupported);
    assert!(e.message().starts_with("TV is not on the network"), "{e}");
}

#[test]
fn prefers_the_network_to_wifi_direct() {
    /// Is not needed.
    struct Unused;
    impl DirectLink for Unused {
        fn open(&self, _: &str, _: u16, _: &dyn Fn() -> bool) -> Result<DirectGroup> {
            panic!("it is on the network")
        }
        fn close(&self) {}
    }
    let tv = FakeSink::tv();
    let target = nearby(Some(tv.addr));
    tv.open_at(&target, &WISH, &ctx_with(Unused)).unwrap();

    // It is found there, but does not answer.
    let target = nearby(Some(([127, 0, 0, 1], 9).into()));
    let ctx = ctx_with(tv.link());
    tv.open_at(&target, &WISH, &ctx).unwrap();
    // If neither works, that is what is wrong.
    let tv = FakeSink::start(Behaviour {
        video: "none",
        ..Behaviour::default()
    });
    let e = tv.open_at(&target, &WISH, &ctx_with(tv.link())).err();
    assert_eq!(e.unwrap().code(), Some(UNREACHABLE));
}

#[test]
fn a_stop_ends_the_wait_for_wifi_direct() {
    let tv = FakeSink::start(Behaviour {
        hesitates: true,
        ..Behaviour::default()
    });
    let ctx = ctx_with(tv.link());
    let stop = ctx.stop.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        stop.request();
    });
    let e = tv.open_at(&nearby(None), &WISH, &ctx).err().unwrap();
    assert_eq!(e.code(), Some("stopped"));
    assert!(tv.recorded().stopped);
}
