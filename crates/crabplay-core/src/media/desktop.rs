//! The desktop that a screen share shows: its picture and its sound as one
//! [`PacketSource`].
//!
//! Threads of their own capture the two (`media::portal` or
//! `media::capture`, and `media::monitor`) and put what they get into a
//! [`Desktop`]. [`DesktopSource`] gives it to the session, each piece
//! stamped with the time it was captured. Neither waits for the other, and
//! nothing queues:
//!
//! - Only the newest frame is kept. Captures may give one only when
//!   something changes, so a still screen's is given out again now and then.
//! - Sound that the session does not take is dropped after a fifth of a
//!   second, the oldest first.

use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::error::Result;
use crate::media::input::{Stop, STOP_POLL};
use crate::media::pacer::FramePacer;
use crate::media::packet::{Buffer, Kind, Packet, PacketSource};
use crate::util::ratio::Ratio;

/// How often a still screen's frame is sent again (receivers and the
/// encoder want frames now and then).
const STILL: Duration = Duration::from_millis(100);
/// Pieces of sound (10 ms each) kept when the session does not take them.
const SOUND_BACKLOG: usize = 20;

/// A piece of sound and when its first sample was captured.
pub struct Sound {
    pub at: Instant,
    pub pcm: Vec<u8>,
}

/// What the capture threads collected.
#[derive(Default)]
pub struct Captured {
    /// The newest frame and when it was captured.
    pub frame: Option<(Instant, Arc<Buffer>)>,
    /// Frames received.
    seq: u64,
    pub sound: VecDeque<Sound>,
    /// The picture ended: there is nothing left to capture, or it broke.
    pub ended: Option<Result<()>>,
}

/// Where the capture threads leave picture and sound for the session.
#[derive(Default)]
pub struct Desktop {
    captured: Mutex<Captured>,
    changed: Condvar,
}

impl Desktop {
    pub fn lock(&self) -> MutexGuard<'_, Captured> {
        self.captured.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Waits until something was captured, at most for `timeout`.
    pub fn wait<'a>(
        &self,
        captured: MutexGuard<'a, Captured>,
        timeout: Duration,
    ) -> MutexGuard<'a, Captured> {
        self.changed
            .wait_timeout(captured, timeout)
            .unwrap_or_else(|e| e.into_inner())
            .0
    }

    pub fn push_frame(&self, at: Instant, frame: Buffer) {
        let mut c = self.lock();
        // Dropped outside the lock.
        let old = c.frame.replace((at, Arc::new(frame)));
        c.seq += 1;
        drop(c);
        drop(old);
        self.changed.notify_all();
    }

    pub fn push_sound(&self, sound: Sound) {
        let mut c = self.lock();
        if c.sound.len() == SOUND_BACKLOG {
            c.sound.pop_front();
        }
        c.sound.push_back(sound);
        drop(c);
        self.changed.notify_all();
    }

    /// No more frames come. The first reason counts.
    pub fn end(&self, why: Result<()>) {
        self.lock().ended.get_or_insert(why);
        self.changed.notify_all();
    }
}

/// Frames given to the session per log period: new ones, repeats, captured
/// frames that were replaced before that, and the longest gap.
#[derive(Default)]
struct PaceStats {
    since: Option<Instant>,
    last: Option<Instant>,
    fresh: u32,
    repeated: u32,
    skipped: u64,
    max_gap: Duration,
}

impl PaceStats {
    const PERIOD: Duration = Duration::from_secs(5);

    /// `captured`: frames that arrived since the last one was taken.
    fn note(&mut self, now: Instant, captured: u64) {
        let since = *self.since.get_or_insert(now);
        if let Some(l) = self.last {
            self.max_gap = self.max_gap.max(now - l);
        }
        self.last = Some(now);
        if captured > 0 {
            self.fresh += 1;
            self.skipped += captured - 1;
        } else {
            self.repeated += 1;
        }
        if now - since >= Self::PERIOD {
            let secs = (now - since).as_secs_f64();
            debug!(
                "screen: {:.1} new frames/s, {:.1} repeats/s, {} captured frames replaced, \
                 longest gap {} ms",
                f64::from(self.fresh) / secs,
                f64::from(self.repeated) / secs,
                self.skipped,
                self.max_gap.as_millis()
            );
            *self = PaceStats {
                since: Some(now),
                last: Some(now),
                ..PaceStats::default()
            };
        }
    }
}

/// A [`Desktop`] as packets: see the module documentation. Ends when
/// stopped or when there is nothing left to capture; fails when the capture
/// breaks.
pub struct DesktopSource<C> {
    desktop: Arc<Desktop>,
    /// What captures it, until this is dropped.
    _capture: C,
    stop: Stop,
    pacer: FramePacer,
    interval: Duration,
    /// A keyframe is wanted: they come by frame count, so do not let a
    /// still screen delay it.
    hurry: Arc<AtomicBool>,
    stats: PaceStats,
    epoch: Instant,
    last_sent: Option<Instant>,
    last_pts: u64,
    sent_seq: u64,
}

impl<C> DesktopSource<C> {
    /// `capture` fills `desktop`, at `fps` or, if it may be faster, cut down
    /// to that by `pacer`.
    pub fn new(
        desktop: Arc<Desktop>,
        capture: C,
        fps: Ratio,
        pacer: FramePacer,
        hurry: Arc<AtomicBool>,
        stop: Stop,
    ) -> Self {
        DesktopSource {
            desktop,
            _capture: capture,
            stop,
            pacer,
            interval: Duration::from_secs_f64(1.0 / fps.as_f64().max(1.0)),
            hurry,
            stats: PaceStats::default(),
            epoch: Instant::now(),
            last_sent: None,
            last_pts: 0,
            sent_seq: 0,
        }
    }

    fn pts(&self, at: Instant) -> u64 {
        at.saturating_duration_since(self.epoch).as_micros() as u64
    }
}

impl<C: Send> PacketSource for DesktopSource<C> {
    fn epoch(&self) -> Option<Instant> {
        Some(self.epoch)
    }

    fn next_packet(&mut self) -> io::Result<Option<Packet>> {
        let desktop = self.desktop.clone();
        let mut c = desktop.lock();
        loop {
            if self.stop.requested() {
                return Ok(None);
            }
            // Sound first: it is little and always due.
            while let Some(s) = c.sound.pop_front() {
                if s.at >= self.epoch {
                    return Ok(Some(Packet::new(Kind::Audio, self.pts(s.at), s.pcm)));
                }
            }
            let now = Instant::now();
            let still = if self.hurry.load(Ordering::Relaxed) {
                self.interval
            } else {
                STILL.max(self.interval)
            };
            let fresh = c.seq != self.sent_seq;
            let due = if fresh {
                self.epoch + Duration::from_micros(self.pacer.next())
            } else {
                self.last_sent.map_or(now + STOP_POLL, |t| t + still)
            };
            match &c.frame {
                Some((at, frame)) if now >= due && (fresh || c.ended.is_none()) => {
                    let (at, frame) = (if fresh { *at } else { now }, frame.clone());
                    self.stats.note(now, c.seq - self.sent_seq);
                    self.sent_seq = c.seq;
                    drop(c);
                    self.last_sent = Some(now);
                    self.pacer.keep(self.pts(now));
                    self.last_pts = self.pts(at).max(self.last_pts + 1);
                    return Ok(Some(Packet {
                        kind: Kind::Video,
                        pts_us: self.last_pts,
                        payload: frame,
                    }));
                }
                _ => {}
            }
            if let Some(end) = c.ended.take() {
                end.map_err(io::Error::other)?;
                info!("screen: the capture ended");
                return Ok(None);
            }
            let wait = due
                .saturating_duration_since(now)
                .clamp(Duration::from_micros(100), STOP_POLL);
            c = desktop.wait(c, wait);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Error;

    /// A desktop of 2x2 pixels that the test itself captures.
    fn desktop() -> (Arc<Desktop>, DesktopSource<()>) {
        let desk = Arc::<Desktop>::default();
        let fps = Ratio::integer(60);
        let (pacer, stop) = (FramePacer::new(fps), Stop::new());
        let source = DesktopSource::new(desk.clone(), (), fps, pacer, Arc::default(), stop);
        (desk, source)
    }

    impl Desktop {
        fn frame(&self, value: u8) {
            self.push_frame(Instant::now(), vec![value; 16].into());
        }

        fn sound(&self, value: u8, at: Instant) {
            let pcm = vec![value; 4];
            self.push_sound(Sound { at, pcm });
        }
    }

    #[test]
    fn sound_does_not_wait_for_the_picture() {
        let (desk, mut source) = desktop();
        desk.frame(0);
        let mut next = || source.next_packet().unwrap().unwrap();
        assert_eq!(next().kind, Kind::Video);
        // The screen is still now; the sound comes at once.
        let t = Instant::now();
        desk.sound(1, t + Duration::from_millis(1));
        desk.sound(2, t + Duration::from_millis(11));
        let (a, b) = (next(), next());
        assert_eq!((a.kind, b.kind), (Kind::Audio, Kind::Audio));
        assert_eq!((a.payload[0], b.payload[0]), (1, 2));
        assert_eq!(b.pts_us - a.pts_us, 10_000);
        assert!(t.elapsed() < STILL);
        // And then the still picture again, later.
        assert_eq!(next().kind, Kind::Video);
        assert!(t.elapsed() >= Duration::from_millis(50));
    }

    #[test]
    fn the_picture_does_not_wait_for_sound() {
        let (desk, mut source) = desktop();
        desk.sound(1, Instant::now());
        desk.frame(0);
        let mut next = || source.next_packet().unwrap().unwrap();
        assert_eq!((next().kind, next().kind), (Kind::Audio, Kind::Video));
        // The sound server is gone; every frame comes, and as soon.
        for n in 1..=10 {
            std::thread::sleep(Duration::from_millis(20));
            let t = Instant::now();
            desk.frame(n);
            assert_eq!(next().payload[0], n);
            assert!(t.elapsed() < STILL, "{:?}", t.elapsed());
        }
    }

    #[test]
    fn a_session_that_comes_late_gets_only_what_is_new() {
        let (desk, mut source) = desktop();
        for n in 0..100 {
            desk.frame(n);
            desk.sound(n, Instant::now());
        }
        let sent = Instant::now();
        let mut next = || source.next_packet().unwrap().unwrap();
        for n in 100 - SOUND_BACKLOG as u8..100 {
            let p = next();
            assert_eq!((p.kind, p.payload[0]), (Kind::Audio, n));
        }
        let p = next();
        assert_eq!((p.kind, p.payload[0]), (Kind::Video, 99));
        // The next one is that one again.
        assert_eq!(next().payload[0], 99);
        assert!(sent.elapsed() >= STILL / 2);
    }

    #[test]
    fn stop_sharing_is_an_end_and_a_broken_capture_an_error() {
        for failed in [false, true] {
            let (desk, mut source) = desktop();
            desk.frame(0);
            let broken = || Err(Error::closed("over").with_code("capture-failed"));
            desk.end(if failed { broken() } else { Ok(()) });
            // The last frame still comes.
            assert!(source.next_packet().unwrap().is_some());
            match source.next_packet() {
                Ok(packet) => assert!(packet.is_none() && !failed),
                Err(e) => {
                    let e = Error::io("capture", e);
                    assert!(failed);
                    assert_eq!(e.code(), Some("capture-failed"));
                }
            }
        }
    }

    #[test]
    fn a_new_frame_is_sent_with_its_capture_time() {
        let (desk, mut source) = desktop();
        desk.frame(0);
        let first = source.next_packet().unwrap().unwrap();
        std::thread::sleep(Duration::from_millis(1));
        desk.frame(7);
        let at = Instant::now();
        // The session comes back late: the time is the capture's.
        std::thread::sleep(Duration::from_millis(40));
        let p = source.next_packet().unwrap().unwrap();
        assert_eq!(p.payload[..], [7; 16]);
        assert!(p.pts_us > first.pts_us);
        assert!(p.pts_us <= source.pts(at));
    }
}
