//! The sender's media clock: maps stream timestamps to monotonic
//! [`Instant`]s.
//!
//! The first frame anchors the clock: its media time corresponds to its
//! arrival. A frame that comes much later than the clock says (the source
//! stalled) moves the anchor later. When the source catches up, every
//! frame is early; the anchor then moves back slowly, or each stall would
//! add to the delay for good.
//!
//! A source that knows when each frame was captured needs none of that:
//! its clock is [fixed](MediaClock::fixed).
//!
//! Media time is shared by all tracks (video pts at 90 kHz and audio pts at
//! their sample rate both start near zero on one timeline, see
//! `media::source`), so one clock serves video and audio.
//!
//! One clock serves the whole session: the fanout
//! schedules every frame on it as the frame leaves the input
//! ([`MediaClock::schedule`]), and every sink reads the same instants
//! through a [`SinkClock`], so all receivers present a frame at the same
//! instant plus the same playout budget. A sink used on its own (unit
//! tests) anchors a private clock with the same rule.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::util::time::ticks_to_duration;

/// When [`MediaClock::schedule`] moves the anchor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tolerance {
    /// Frames later than this (a stalled source) re-anchor to now.
    pub late: Duration,
    /// Frames earlier than this (a jump in the input) re-anchor to now.
    pub early: Duration,
}

impl Tolerance {
    /// The session's rule (and the sinks' private one).
    pub const DEFAULT: Tolerance = Tolerance {
        late: Duration::from_millis(100),
        early: Duration::from_secs(1),
    };
    /// For a file, which may be read long before its time, and has no delay
    /// to take back.
    pub const FILE: Tolerance = Tolerance {
        late: Tolerance::DEFAULT.late,
        early: Duration::MAX,
    };
}

#[derive(Debug, Clone, Copy)]
struct Anchor {
    at: Instant,
    media: Duration,
}

#[derive(Debug, Default)]
pub struct MediaClock {
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    anchor: Option<Anchor>,
    /// The anchor never moves.
    fixed: bool,
    /// The anchor was moved later by this much in all, and not back yet.
    delayed: Duration,
    /// Since then: the least a frame was early.
    window: Option<(Instant, Duration)>,
}

impl State {
    /// How long every frame has to be early before the anchor moves back.
    const WINDOW: Duration = Duration::from_secs(2);
    /// This much earliness is scheduling noise.
    const SLACK: Duration = Duration::from_millis(20);
    /// Moved back per frame: too little to see or hear.
    const STEP: Duration = Duration::from_micros(25);

    /// A frame came `early`: takes back delay the source no longer needs.
    fn relax(&mut self, now: Instant, early: Duration) {
        if self.delayed.is_zero() {
            return;
        }
        let (since, least) = self.window.get_or_insert((now, early));
        *least = early.min(*least);
        if now.saturating_duration_since(*since) < Self::WINDOW {
            return;
        }
        if *least <= Self::SLACK {
            self.window = None;
            return;
        }
        let step = Self::STEP.min(self.delayed);
        *least -= step;
        self.delayed -= step;
        if let Some(at) = self.anchor.as_mut() {
            at.at -= step;
        }
    }
}

impl MediaClock {
    pub fn new() -> MediaClock {
        MediaClock::default()
    }

    /// A clock whose media time 0 is `epoch`, for timestamps that are
    /// capture times: how late a frame arrives says nothing about when it
    /// is due.
    pub fn fixed(epoch: Instant) -> MediaClock {
        MediaClock {
            state: Mutex::new(State {
                anchor: Some(Anchor {
                    at: epoch,
                    media: Duration::ZERO,
                }),
                fixed: true,
                ..State::default()
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The instant for a frame with `pts` that arrived at `now`, moving
    /// the anchor when needed. Early frames keep their (future) instants:
    /// ffmpeg delivers in bursts, which must not be squeezed together.
    /// Frames more than `tol.late` late (a stalled source) or `tol.early`
    /// early (a jump in the input) anchor the clock again.
    pub fn schedule(&self, pts: u64, rate: u32, now: Instant, tol: Tolerance) -> Instant {
        let media = ticks_to_duration(pts, rate);
        let mut st = self.lock();
        let Some(anchor) = st.anchor else {
            st.anchor = Some(Anchor { at: now, media });
            return now;
        };
        let due = instant_for(anchor, media);
        if st.fixed {
            return due;
        }
        let late = now.saturating_duration_since(due);
        let early = due.saturating_duration_since(now);
        if late <= tol.late && early <= tol.early {
            if tol != Tolerance::FILE {
                st.relax(now, early);
            }
            return due;
        }
        debug!(
            "media clock: anchoring again ({} ms late, {} ms early)",
            late.as_millis(),
            early.as_millis()
        );
        // After a jump there is nothing to catch up with.
        st.delayed = if early.is_zero() {
            st.delayed + late
        } else {
            Duration::ZERO
        };
        st.window = None;
        st.anchor = Some(Anchor { at: now, media });
        now
    }

    /// The next frame anchors it again: what comes has nothing to do with what
    /// there was.
    pub fn start_over(&self) {
        *self.lock() = State::default();
    }

    /// The instant at which media time `pts / rate` happens (before any
    /// playout delay). `None` until the first frame is scheduled.
    pub fn instant_for(&self, pts: u64, rate: u32) -> Option<Instant> {
        let media = ticks_to_duration(pts, rate);
        self.lock().anchor.map(|a| instant_for(a, media))
    }
}

/// The session's clock as one sink sees it, handed over
/// by the fanout with [`Sink::set_clock`](crate::types::Sink::set_clock).
///
/// The fanout schedules each frame when it leaves the input and *pins*
/// that instant here right before it pushes the frame to this sink, so a
/// sink gets the instant that was decided for everyone even when the
/// shared anchor moved meanwhile (a stall seen while this sink's queue
/// still held older frames).
#[derive(Debug, Clone)]
pub struct SessionClock {
    clock: Arc<MediaClock>,
    pinned: Arc<Mutex<Option<Pinned>>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Pinned {
    pts: u64,
    rate: u32,
    at: Instant,
}

impl SessionClock {
    /// A view of `clock` for one sink.
    pub fn new(clock: Arc<MediaClock>) -> SessionClock {
        SessionClock {
            clock,
            pinned: Arc::new(Mutex::new(None)),
        }
    }

    #[cfg(test)]
    pub fn clock(&self) -> &Arc<MediaClock> {
        &self.clock
    }

    /// The frame about to be pushed was scheduled at `at`.
    pub fn pin(&self, pts: u64, rate: u32, at: Instant) {
        *self.pinned.lock().unwrap_or_else(|e| e.into_inner()) = Some(Pinned { pts, rate, at });
    }

    /// The scheduled instant of `pts`: the pinned one for the frame being
    /// pushed, else from the shared anchor. `None` before the first frame.
    pub fn instant_for(&self, pts: u64, rate: u32) -> Option<Instant> {
        let pinned = *self.pinned.lock().unwrap_or_else(|e| e.into_inner());
        match pinned {
            Some(p) if p.pts == pts && p.rate == rate => Some(p.at),
            _ => self.clock.instant_for(pts, rate),
        }
    }
}

/// A sink's view of the media clock: the session's (scheduled by the
/// fanout, read only here) or a private one the sink anchors itself.
#[derive(Debug)]
pub struct SinkClock {
    session: Option<SessionClock>,
    own: MediaClock,
    tol: Tolerance,
}

impl SinkClock {
    /// A clock of the sink's own, anchored on the first frame it gets.
    pub fn private(tol: Tolerance) -> SinkClock {
        SinkClock {
            session: None,
            own: MediaClock::new(),
            tol,
        }
    }

    /// The session's clock.
    pub fn shared(clock: SessionClock) -> SinkClock {
        SinkClock {
            session: Some(clock),
            own: MediaClock::new(),
            tol: Tolerance::DEFAULT,
        }
    }

    /// The instant of a frame with `pts` that reached the sink at `now`.
    /// On the shared clock this is the instant the fanout scheduled (a
    /// sink that falls behind does not move everyone's timeline; its
    /// frames just have less headroom). It only anchors the shared clock
    /// when the fanout did not (a frame pushed outside a fanout).
    pub fn instant(&self, pts: u64, rate: u32, now: Instant) -> Instant {
        match &self.session {
            Some(s) => match s.instant_for(pts, rate) {
                Some(t) => t,
                None => s.clock.schedule(pts, rate, now, self.tol),
            },
            None => self.own.schedule(pts, rate, now, self.tol),
        }
    }

    /// The instant of `pts` without moving the anchor (`None` before the
    /// first frame).
    #[cfg(test)]
    pub fn instant_for(&self, pts: u64, rate: u32) -> Option<Instant> {
        match &self.session {
            Some(s) => s.instant_for(pts, rate),
            None => self.own.instant_for(pts, rate),
        }
    }
}

fn instant_for(a: Anchor, media: Duration) -> Instant {
    if media >= a.media {
        a.at + (media - a.media)
    } else {
        // Before the anchor (e.g. audio that starts a bit before video).
        a.at.checked_sub(a.media - media).unwrap_or(a.at)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// Capture times are what they are: neither a slow encoder nor a sound
    /// card running fast moves the timeline.
    #[test]
    fn a_fixed_clock_never_moves() {
        let epoch = Instant::now();
        let c = MediaClock::fixed(epoch);
        let s = Duration::from_secs;
        for (pts, now) in [(90_000, 1), (180_000, 9), (270_000, 3), (900_000, 4)] {
            let due = epoch + s(pts / 90_000);
            let at = c.schedule(pts, 90_000, epoch + s(now), Tolerance::DEFAULT);
            assert_eq!(at, due);
        }
    }

    #[test]
    fn schedule_keeps_early_frames_and_reanchors_far_ones() {
        let c = MediaClock::new();
        let tol = Tolerance::DEFAULT;
        let t0 = Instant::now();
        assert_eq!(c.schedule(0, 90_000, t0, tol), t0);
        // A burst: frames 50 ms early keep their instants.
        assert_eq!(c.schedule(9_000, 90_000, t0 + ms(50), tol), t0 + ms(100));
        // 80 ms late: still on the anchor.
        assert_eq!(c.schedule(18_000, 90_000, t0 + ms(280), tol), t0 + ms(200));
        // 300 ms late (a stall): re-anchored to now.
        assert_eq!(c.schedule(27_000, 90_000, t0 + ms(600), tol), t0 + ms(600));
        assert_eq!(c.instant_for(36_000, 90_000), Some(t0 + ms(700)));
        // A jump of 10 s ahead re-anchors too.
        let t = t0 + ms(700);
        assert_eq!(c.schedule(36_000 + 900_000, 90_000, t, tol), t);
        // Audio on the same timeline.
        assert_eq!(c.instant_for(499_200 + 4_800, 48_000), Some(t + ms(100)));
    }

    /// It may be read long before its time, and nobody sees how late it is.
    #[test]
    fn a_file_has_no_delay_to_take_back() {
        let c = MediaClock::new();
        let t0 = Instant::now();
        let schedule = |s: u64, now| c.schedule(s * 90_000, 90_000, now, Tolerance::FILE);
        schedule(0, t0);
        // It stood still.
        let anchor = t0 + ms(5000);
        assert_eq!(schedule(1, anchor), anchor);
        for s in 1..60 {
            assert_eq!(schedule(1 + s, anchor), anchor + ms(1000) * s as u32);
        }
        c.start_over();
        assert_eq!(schedule(30, anchor), anchor);
    }

    /// 30 frames/s that arrive on time but for a stall of `stall`, whose
    /// frames then come at once; the delay of the last frame.
    fn delay_after(stall: Duration, seconds: u64) -> Duration {
        let c = MediaClock::new();
        let t0 = Instant::now();
        let mut last = t0;
        for n in 0..seconds * 30 {
            let on_time = t0 + ms(n * 1000 / 30);
            let stalled = on_time >= t0 + ms(1000) && on_time < t0 + ms(1000) + stall;
            let now = if stalled {
                t0 + ms(1000) + stall
            } else {
                on_time
            };
            let at = c.schedule(n * 3000, 90_000, now, Tolerance::DEFAULT);
            assert!(at >= last, "frame {n} goes back in time");
            last = at;
        }
        last - (t0 + ms((seconds * 30 - 1) * 1000 / 30))
    }

    #[test]
    fn a_stall_does_not_delay_the_rest_of_the_session() {
        assert!(delay_after(ms(300), 3) >= ms(290));
        assert!(delay_after(ms(300), 600) <= ms(25));
        assert_eq!(delay_after(ms(50), 10).as_millis(), 0);
    }

    #[test]
    fn sinks_share_the_session_clock() {
        let t0 = Instant::now();
        let session = Arc::new(MediaClock::new());
        let va = SessionClock::new(session.clone());
        let a = SinkClock::shared(va.clone());
        let b = SinkClock::shared(SessionClock::new(session.clone()));
        // The fanout anchors at t0; a sink seeing the frame 300 ms later
        // still gets the session's instant.
        session.schedule(0, 90_000, t0, Tolerance::DEFAULT);
        assert_eq!(a.instant(0, 90_000, t0 + ms(300)), t0);
        assert_eq!(b.instant(9_000, 90_000, t0 + ms(5)), t0 + ms(100));
        // The anchor moved (a stall) while `a` still had frame 9_000
        // queued: the pinned instant wins for that frame only.
        let at = session.instant_for(9_000, 90_000).unwrap();
        session.schedule(18_000, 90_000, t0 + ms(500), Tolerance::DEFAULT);
        va.pin(9_000, 90_000, at);
        assert_eq!(a.instant(9_000, 90_000, t0 + ms(510)), at);
        assert_eq!(b.instant(9_000, 90_000, t0 + ms(510)), t0 + ms(400));
        // Without a fanout the sink anchors the clock.
        let lone = SinkClock::shared(SessionClock::new(Arc::new(MediaClock::new())));
        assert_eq!(lone.instant(90_000, 90_000, t0), t0);
        // A private clock re-anchors when its frames are late.
        let p = SinkClock::private(Tolerance::DEFAULT);
        assert_eq!(p.instant(0, 90_000, t0), t0);
        assert_eq!(p.instant(9_000, 90_000, t0 + ms(400)), t0 + ms(400));
        assert_eq!(p.instant_for(9_000, 90_000), Some(t0 + ms(400)));
    }
}
