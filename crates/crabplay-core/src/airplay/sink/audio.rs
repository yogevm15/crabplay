//! The sound of a session: PCM frames become timestamped RTP packets, and
//! a thread of its own sends them. A UDP send blocks while the Wi-Fi driver
//! holds its packets back, which must not keep the caller from pushing
//! video.

use std::net::{SocketAddr, UdpSocket};
use std::sync::mpsc::{Receiver, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::airplay::audio::{
    alac_verbatim, sync_ntp, sync_ptp, Packetizer, ALAC_FRAME_SAMPLES, SAMPLE_RATE,
};
use crate::airplay::policy::Leads;
use crate::airplay::timing::{fp_to_ns, ntp_clock, Timeline, NTP_EPOCH_OFFSET_FP};
use crate::error::Result;
use crate::media::clock::SinkClock;
use crate::media::pcm::Pcm;
use crate::types::{AudioInfo, EncodedFrame, SinkStatus};
use crate::util::time::ticks_to_duration;

const SYNC_INTERVAL: Duration = Duration::from_secs(1);
/// Capture instants further than this from the predicted ones mean the
/// media clock was re-anchored.
const CLOCK_SHIFT_TOLERANCE: Duration = Duration::from_millis(1);
/// Consecutive late frames at the start (about a second) before a warning.
const LATE_FRAMES: u32 = 128;
/// Packets waiting for the network before new ones are dropped: a second.
pub(super) const QUEUE: usize = 256;
/// How long a packet may wait for the network even with a shorter lead.
const MIN_WAIT: Duration = Duration::from_millis(100);
/// How long a send may block.
pub(super) const SEND_TIMEOUT: Duration = Duration::from_millis(100);
/// Burst pacing: packets per window.
const BURST_PACKETS: u32 = 12;
const BURST_WINDOW: Duration = Duration::from_millis(5);

pub(super) enum Packet {
    Sync(Vec<u8>),
    Audio {
        data: Vec<u8>,
        /// Too late to be played after this.
        until: Instant,
    },
}

/// Sends `packets` until the sink is gone, sound to where `data` is
/// connected and sync packets to `rtcp`.
pub(super) fn send_loop(
    packets: Receiver<Packet>,
    data: &UdpSocket,
    control: &UdpSocket,
    rtcp: SocketAddr,
) {
    let mut window = (Instant::now(), 0);
    for packet in packets {
        let sent = match packet {
            Packet::Sync(p) => control.send_to(&p, rtcp),
            Packet::Audio { until, .. } if Instant::now() > until => continue,
            Packet::Audio { data: p, .. } => {
                if window.1 >= BURST_PACKETS {
                    std::thread::sleep(BURST_WINDOW.saturating_sub(window.0.elapsed()));
                }
                if window.0.elapsed() >= BURST_WINDOW {
                    window = (Instant::now(), 0);
                }
                window.1 += 1;
                data.send(&p)
            }
        };
        if let Err(e) = sent {
            debug!("airplay: audio send: {e}");
        }
    }
}

pub(super) fn lock_pk(p: &Mutex<Packetizer>) -> MutexGuard<'_, Packetizer> {
    p.lock().unwrap_or_else(|e| e.into_inner())
}

/// What to continue the RTP timeline from.
#[derive(Clone, Copy)]
struct Last {
    pts: u64,
    /// Its capture instant (to see clock re-anchors).
    capture: Instant,
}

/// Takes the session's sound.
pub(super) struct AudioState {
    /// The session's sample rate.
    rate: u32,
    pcm: Pcm,
    rtp: RtpTimeline,
}

/// ALAC frames on the timeline the receiver plays.
struct RtpTimeline {
    packetizer: Arc<Mutex<Packetizer>>,
    out: SyncSender<Packet>,
    lead: Duration,
    lead_samples: u32,
    /// Frames in a row that came too late, before the first good one.
    late: u32,
    /// `rtp = pts + offset` (mod 2³²).
    offset: u32,
    /// `None` until the first frame went out.
    last: Option<Last>,
    /// Seconds the media clock crept back that the RTP timeline has not
    /// followed yet.
    crept: f64,
    last_sync: Option<Instant>,
    /// The next sync packet starts a new mapping.
    first_sync: bool,
    /// The timeline's, when the last frame was pushed.
    generation: u32,
}

impl AudioState {
    pub fn new(
        info: &AudioInfo,
        leads: Leads,
        packetizer: Arc<Mutex<Packetizer>>,
        out: SyncSender<Packet>,
    ) -> AudioState {
        AudioState {
            rate: info.sample_rate,
            pcm: Pcm::new(info, SAMPLE_RATE, ALAC_FRAME_SAMPLES),
            rtp: RtpTimeline::new(leads, packetizer, out),
        }
    }

    /// Queues the packets of the ALAC frames that `frame` completes. Never
    /// blocks.
    pub fn push(
        &mut self,
        frame: &EncodedFrame,
        clock: &SinkClock,
        timeline: &Timeline,
    ) -> Result<SinkStatus> {
        let now = Instant::now();
        let captured = clock.instant(frame.pts, self.rate, now);
        let start = ticks_to_duration(frame.pts, self.rate);
        let mut status = Ok(SinkStatus::Accepted);
        self.pcm.push(frame.pts, &frame.data, |pts, pcm| {
            // An ALAC frame may have begun in the PCM before this.
            let capture = captured + ticks_to_duration(pts, SAMPLE_RATE) - start;
            if status.is_ok() {
                status = self.rtp.push(pts, pcm, capture, now, timeline);
            }
        });
        status
    }
}

impl RtpTimeline {
    fn new(
        leads: Leads,
        packetizer: Arc<Mutex<Packetizer>>,
        out: SyncSender<Packet>,
    ) -> RtpTimeline {
        RtpTimeline {
            packetizer,
            out,
            lead: Duration::from_millis(leads.audio_ms as u64),
            lead_samples: leads.audio_samples(),
            late: 0,
            offset: 0,
            last: None,
            crept: 0.0,
            last_sync: None,
            first_sync: true,
            generation: 0,
        }
    }

    /// Announces a new sample to time mapping with the next frame.
    fn remap(&mut self) {
        self.crept = 0.0;
        self.first_sync = true;
        self.last_sync = None;
    }

    fn send_sync(&mut self, timeline: &Timeline, rtp_now: u32, t: Instant) {
        let first = self.first_sync;
        let play = rtp_now.wrapping_sub(self.lead_samples);
        let pkt = match timeline {
            Timeline::Ptp(c) => sync_ptp(first, play, fp_to_ns(c.at(t)), c.timeline()).to_vec(),
            Timeline::Ntp => sync_ntp(
                first,
                play,
                ntp_clock(t).wrapping_add(NTP_EPOCH_OFFSET_FP),
                rtp_now,
            )
            .to_vec(),
        };
        if first {
            debug!("airplay: audio sync (rtp {rtp_now}, play {play})");
        }
        // Without room the next frame tries again.
        if self.out.try_send(Packet::Sync(pkt)).is_ok() {
            self.first_sync = false;
            self.last_sync = Some(Instant::now());
        }
    }

    /// Queues the packets of one frame, captured at `capture`, with a sync
    /// packet before the first one and then every second.
    fn push(
        &mut self,
        pts: u64,
        pcm: &[i16],
        capture: Instant,
        now: Instant,
        timeline: &Timeline,
    ) -> Result<SinkStatus> {
        match self.last {
            None => {
                // Leave a margin for sending, but not the whole of a 5 ms lead.
                let margin = (self.lead / 2).min(Duration::from_millis(5));
                let latest = capture + self.lead;
                if latest <= now + margin {
                    // The picture goes on without sound, which joins as soon
                    // as it is in time.
                    self.late += 1;
                    if self.late == LATE_FRAMES {
                        warn!(
                            "airplay: no sound yet: it arrives {} ms too late for a latency \
                             of {} ms; a higher latency setting helps",
                            (now + margin - latest).as_millis(),
                            self.lead.as_millis()
                        );
                    }
                    return Ok(SinkStatus::AudioPreroll);
                }
                self.offset = ALAC_FRAME_SAMPLES.wrapping_sub(pts as u32);
                self.generation = timeline.generation();
            }
            Some(last) if pts < last.pts => {
                // A new segment: continue after the last frame.
                self.offset = (last.pts as u32)
                    .wrapping_add(self.offset)
                    .wrapping_add(ALAC_FRAME_SAMPLES)
                    .wrapping_sub(pts as u32);
                self.remap();
            }
            Some(last) => {
                // The media clock re-anchored (the source stalled and the
                // frames arrive late): keep the RTP timeline on the same
                // sample<->time line by leaving a gap of the shift in the
                // RTP timestamps. The receiver keeps its first mapping;
                // without the gap every later packet would be late by the
                // accumulated stalls.
                let predicted = last.capture + ticks_to_duration(pts - last.pts, SAMPLE_RATE);
                if capture > predicted + CLOCK_SHIFT_TOLERANCE {
                    let gap = ((capture - predicted).as_secs_f64() * SAMPLE_RATE as f64).round();
                    debug!("airplay: audio clock moved {gap} samples ahead; RTP gap");
                    self.offset = self.offset.wrapping_add(gap as u32);
                    self.crept = 0.0;
                } else if capture + CLOCK_SHIFT_TOLERANCE < predicted {
                    // Moved back (a jump in the input).
                    debug!("airplay: audio clock moved back; new sync mapping");
                    self.remap();
                } else {
                    // The clock takes back the delay of a stall bit by bit,
                    // and the picture with it. Leaving out a frame now and
                    // then keeps the sound with them, on the same mapping.
                    self.crept += predicted.saturating_duration_since(capture).as_secs_f64();
                    self.crept -= capture.saturating_duration_since(predicted).as_secs_f64();
                    let frame_secs = f64::from(ALAC_FRAME_SAMPLES) / f64::from(SAMPLE_RATE);
                    if self.crept >= frame_secs {
                        self.crept -= frame_secs;
                        self.offset = self.offset.wrapping_sub(ALAC_FRAME_SAMPLES);
                        self.last = Some(Last { pts, capture });
                        return Ok(SinkStatus::Accepted);
                    }
                }
            }
        }
        let generation = timeline.generation();
        if generation != self.generation {
            self.generation = generation;
            self.remap();
        }
        self.last = Some(Last { pts, capture });
        let rtp = (pts as u32).wrapping_add(self.offset);
        if self
            .last_sync
            .is_none_or(|t| now.duration_since(t) >= SYNC_INTERVAL)
        {
            self.send_sync(timeline, rtp, capture);
        }
        let payload = alac_verbatim(pcm)?;
        let packets = lock_pk(&self.packetizer).frame(rtp, &payload)?;
        let until = now + self.lead.max(MIN_WAIT);
        for data in packets {
            if self.out.try_send(Packet::Audio { data, until }).is_err() {
                return Ok(SinkStatus::Dropped);
            }
        }
        Ok(SinkStatus::Accepted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::airplay::audio::{AudioCipher, Redundancy};
    use crate::media::clock::{MediaClock, SessionClock, Tolerance};
    use crate::types::TrackKind;
    use std::sync::mpsc::sync_channel;

    fn state(out: SyncSender<Packet>, lead_ms: u32) -> AudioState {
        state_at(44_100, out, lead_ms)
    }

    /// For stereo at `sample_rate`.
    fn state_at(sample_rate: u32, out: SyncSender<Packet>, lead_ms: u32) -> AudioState {
        let packetizer = Packetizer::new(AudioCipher::Clear, Redundancy::Resend);
        let info = AudioInfo {
            sample_rate,
            channels: 2,
        };
        AudioState::new(
            &info,
            Leads::new(Some(lead_ms), true, false),
            Arc::new(Mutex::new(packetizer)),
            out,
        )
    }

    fn frame(i: u64) -> EncodedFrame {
        EncodedFrame {
            track: TrackKind::Audio,
            pts: i * 352,
            keyframe: true,
            data: vec![0; 352 * 4].into(),
        }
    }

    /// Media time 0 is at `epoch`.
    fn clock(epoch: Instant) -> SinkClock {
        SinkClock::shared(SessionClock::new(Arc::new(MediaClock::fixed(epoch))))
    }

    /// The network takes nothing: packets are dropped, nobody waits.
    #[test]
    fn a_blocked_network_drops_packets() {
        let (out, _packets) = sync_channel(QUEUE);
        let mut a = state(out, 750);
        let clock = clock(Instant::now());
        let statuses: Vec<SinkStatus> = (0..300)
            .map(|i| a.push(&frame(i), &clock, &Timeline::Ntp).unwrap())
            .collect();
        assert_eq!(statuses[0], SinkStatus::Accepted);
        assert_eq!(statuses[299], SinkStatus::Dropped);
    }

    /// Packets that waited until nobody can play them are not sent; the
    /// timing still is.
    #[test]
    fn expired_packets_are_not_sent() {
        let bind = || UdpSocket::bind("127.0.0.1:0").unwrap();
        let (data, control, receiver) = (bind(), bind(), bind());
        let to = receiver.local_addr().unwrap();
        data.connect(to).unwrap();
        let (out, packets) = sync_channel(QUEUE);
        let now = Instant::now();
        let audio = |b, until| Packet::Audio {
            data: vec![b],
            until,
        };
        for p in [
            audio(1, now - Duration::from_millis(1)),
            Packet::Sync(vec![2]),
            audio(3, now + Duration::from_secs(60)),
        ] {
            assert!(out.send(p).is_ok());
        }
        drop(out);
        send_loop(packets, &data, &control, to);
        receiver
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut got = [0u8; 2];
        for b in &mut got {
            receiver.recv(std::slice::from_mut(b)).unwrap();
        }
        assert_eq!(got, [2, 3]);
    }

    /// Sound that keeps arriving too late stays silent without ending the
    /// session, and starts when it catches up.
    #[test]
    fn late_audio_waits_until_it_is_in_time() {
        let (out, packets) = sync_channel(QUEUE);
        let mut a = state(out, 50);
        let late = clock(Instant::now() - Duration::from_secs(10));
        for i in 0..u64::from(LATE_FRAMES) * 2 {
            let status = a.push(&frame(i), &late, &Timeline::Ntp).unwrap();
            assert_eq!(status, SinkStatus::AudioPreroll);
        }
        assert!(packets.try_recv().is_err());
        let ahead = clock(Instant::now() + Duration::from_secs(60));
        let status = a.push(&frame(300), &ahead, &Timeline::Ntp).unwrap();
        assert_eq!(status, SinkStatus::Accepted);
        assert!(matches!(packets.try_recv(), Ok(Packet::Sync(_))));
        assert!(matches!(packets.try_recv(), Ok(Packet::Audio { .. })));
    }

    /// After a stall the picture's delay goes back to normal bit by bit; the
    /// sound's has to as well, on the mapping the receiver has.
    #[test]
    fn sound_follows_the_picture_after_a_stall() {
        let (out, packets) = sync_channel(QUEUE);
        let mut a = state(out, 750);
        let media = Arc::new(MediaClock::new());
        let view = SessionClock::new(media.clone());
        let clock = SinkClock::shared(view.clone());
        let t0 = Instant::now();
        let piece = Duration::from_secs(352) / 44_100;
        let stall = t0 + Duration::from_secs(1)..t0 + Duration::from_millis(1300);
        let mut lines = Vec::new();
        for i in 0..20_000 {
            let mut now = t0 + piece * i;
            if stall.contains(&now) {
                now = stall.end;
            }
            let f = frame(i.into());
            let at = media.schedule(f.pts, SAMPLE_RATE, now, Tolerance::DEFAULT);
            view.pin(f.pts, SAMPLE_RATE, at);
            a.push(&f, &clock, &Timeline::Ntp).unwrap();
            for p in packets.try_iter() {
                let Packet::Audio { data, .. } = p else {
                    continue;
                };
                // The first packet of a frame carries its RTP time.
                let rtp = u32::from_be_bytes(data[4..8].try_into().unwrap());
                let secs = (at - t0).as_secs_f64();
                lines.push((secs, f64::from(rtp) / 44_100.0));
                break;
            }
            packets.try_iter().for_each(drop);
        }
        // RTP time and capture time stay on one line throughout.
        let (at0, rtp0) = lines[0];
        for (at, rtp) in &lines {
            let off = (rtp - rtp0) - (at - at0);
            assert!(off.abs() < 0.012, "{:.0} ms off at {at:.1} s", off * 1000.0);
        }
        // And the delay did go back.
        let delay = lines.last().unwrap().0 - (piece * 19_999).as_secs_f64();
        assert!(delay < 0.03, "{delay}");
    }

    /// Sound at another rate goes on without gaps, except where some of it
    /// is missing or the source stalled: those stay as long as they were.
    #[test]
    fn resampled_sound_keeps_its_time() {
        let (out, packets) = sync_channel(QUEUE);
        let mut a = state_at(48_000, out, 750);
        let media = Arc::new(MediaClock::new());
        let view = SessionClock::new(media.clone());
        let clock = SinkClock::shared(view.clone());
        let t0 = Instant::now();
        let mut rtps = Vec::new();
        for i in (0..300).chain(400..700) {
            let f = frame(i);
            // The source stalls for a second before frame 600. By the time
            // that is known, this sink still has the 50 before it to push.
            let stall = Duration::from_secs(u64::from(i >= 550));
            media.schedule(
                f.pts,
                48_000,
                t0 + ticks_to_duration(f.pts, 48_000) + stall,
                Tolerance::DEFAULT,
            );
            let captured =
                Duration::from_secs(u64::from(i >= 600)) + ticks_to_duration(f.pts, 48_000);
            view.pin(f.pts, 48_000, t0 + captured);
            a.push(&f, &clock, &Timeline::Ntp).unwrap();
            let sound = packets.try_iter().find_map(|p| match p {
                Packet::Audio { data, .. } => Some(data),
                Packet::Sync(_) => None,
            });
            packets.try_iter().for_each(drop);
            if let Some(p) = sound {
                rtps.push((i, u32::from_be_bytes(p[4..8].try_into().unwrap())));
            }
        }
        let gaps: Vec<(u64, u32)> = rtps
            .windows(2)
            .map(|w| (w[1].0, w[1].1 - w[0].1 - 352))
            .filter(|(_, gap)| *gap != 0)
            .collect();
        // 100 frames, and what the ALAC frame before them lacked; then the
        // second.
        let [(missing, samples), (stalled, second)] = gaps[..] else {
            panic!("{gaps:?}");
        };
        assert!((400..403).contains(&missing), "{gaps:?}");
        assert!((32_340..32_340 + 352 + 32).contains(&samples), "{gaps:?}");
        assert!((600..603).contains(&stalled), "{gaps:?}");
        assert!(second.abs_diff(44_100) <= 1, "{gaps:?}");
    }

    /// The receiver changed to another clock: it needs a new mapping.
    #[test]
    fn a_new_timeline_gets_a_new_sync() {
        use crate::airplay::timing::PtpClock;
        let (out, packets) = sync_channel(QUEUE);
        let mut a = state(out, 750);
        let now = Instant::now();
        let clock = clock(now);
        let ptp = Arc::new(PtpClock::new(now, 9 << 32, 7));
        let timeline = Timeline::Ptp(ptp.clone());
        let firsts = |a: &mut AudioState, i| {
            a.push(&frame(i), &clock, &timeline).unwrap();
            let syncs = packets.try_iter().filter_map(|p| match p {
                Packet::Sync(p) => Some(p[0] == 0x90),
                Packet::Audio { .. } => None,
            });
            syncs.collect::<Vec<bool>>()
        };
        assert_eq!(firsts(&mut a, 0), [true]);
        assert!(!firsts(&mut a, 1).contains(&true));
        ptp.set_timeline(8);
        ptp.reanchor(now, 5 << 32);
        assert_eq!(firsts(&mut a, 2), [true]);
        assert!(!firsts(&mut a, 3).contains(&true));
    }
}
