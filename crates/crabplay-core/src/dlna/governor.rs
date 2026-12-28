//! How far a renderer is behind, and what to do about it.
//!
//! Every renderer fills its memory before it plays, and nothing in the stream
//! changes how much it wants: from under a second to ten. But two things can
//! be done. What is in its memory can be made less by leaving something out
//! ([`Stream::trim`](super::live::Stream::trim)). Some then wait until it is
//! full again; that is tried once and remembered. And it can get the stream
//! anew, which interrupts the picture.
//!
//! One that waited for the network once stays further behind for good: many
//! just play on, some want more in their memory than before. So it is brought
//! back to where it was, in the way that suits it.

use std::collections::VecDeque;
use std::fmt;
use std::time::{Duration, Instant};

use super::live::HEAD;

const fn millis(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// Between two questions. Most clocks count whole seconds: five questions meet
/// them at every fifth of a second, and the least delay is the true one.
pub const POLL: Duration = millis(800);
const QUESTIONS: usize = 5;
/// How long a renderer needs to settle after it began.
const SETTLES: Duration = millis(5000);
/// How much further behind than normal is too much, if it lasts: for one that
/// can be trimmed, for one that has to begin anew, and when it is better to
/// begin anew in any case.
const LATE: Duration = millis(700);
const LATER: Duration = millis(1000);
const LATEST: Duration = millis(2000);
/// What is left of that when it is trimmed: a clock is read a little wrong
/// each time, and the memory must not become less from one time to the next.
const MARGIN: Duration = millis(200);
const LASTS: Duration = millis(3000);
/// How long a clock that counts whole seconds may stand still. One that waits
/// for more data does so for as long as it takes to begin anew, or longer.
const STANDS: Duration = millis(3000);
/// The same when there is a likely reason: the network hung, or it was trimmed
/// for the first time.
const STANDS_LIKELY: Duration = millis(1900);
/// How many interruptions there may be in this time. A network that would need
/// more is better off with the longer delay.
const RELOADS: usize = 3;
const RELOADS_WITHIN: Duration = Duration::from_secs(600);
/// Trimming begins above this and ends below [`TRIMMED`]: what a clock says may
/// be wrong by a second, and to run dry is worse than a delay. What it had from
/// the start is not taken from it.
const LONG: Duration = millis(2250 + HEAD.as_millis() as u64);
const TRIMMED: Duration = millis(1800 + HEAD.as_millis() as u64);
const LEAST_TRIM: Duration = millis(500);
const MOST_TRIM: Duration = millis(1000);
/// A trim that worked has this effect.
const EFFECT: Duration = millis(300);

/// What to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Nothing,
    /// Offer the stream anew.
    Reload,
    /// Leave out so much.
    Trim(Duration),
}

/// What is known about a renderer from one session to the next: how far it is
/// behind when nothing went wrong, and whether trimming works.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Known {
    pub delay: Option<Duration>,
    pub trims: Option<bool>,
}

/// For the [`Memory`](crate::storage::Memory): `850 no`.
impl fmt::Display for Known {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let delay = self.delay.unwrap_or_default().as_millis();
        let trims = match self.trims {
            None => "",
            Some(true) => " yes",
            Some(false) => " no",
        };
        write!(f, "{delay}{trims}")
    }
}

impl Known {
    /// Whether that is news worth remembering.
    pub fn differs(&self, other: &Known) -> bool {
        let (a, b) = (self.delay, other.delay);
        self.trims != other.trims
            || a.is_some() != b.is_some()
            || a.zip(b).is_some_and(|(a, b)| a.abs_diff(b) > EFFECT)
    }

    pub fn read(text: &str) -> Known {
        let (delay, trims) = text.split_once(' ').unwrap_or((text, ""));
        let delay = delay.parse().ok().filter(|delay| *delay > 0);
        Known {
            delay: delay.map(Duration::from_millis),
            trims: match trims {
                "yes" => Some(true),
                "no" => Some(false),
                _ => None,
            },
        }
    }
}

pub struct Governor {
    known: Known,
    /// The least delay since the stream was offered, and whether it was
    /// trimmed.
    normal: Option<Duration>,
    trimmed: bool,
    /// The network hung since then.
    holed: bool,
    /// The last delays.
    recent: VecDeque<Duration>,
    /// Since when it counts.
    since: Instant,
    /// How far it is behind, as far as is known.
    delay: Option<Duration>,
    /// The clock of the renderer, and since when it shows that.
    clock: Option<(Duration, Instant)>,
    /// The clock has moved since the stream was offered, from zero: it can be
    /// relied on.
    runs: bool,
    /// Since when it is further behind than normal.
    grown: Option<Instant>,
    /// The delay before the last trim, until that is judged.
    before: Option<Duration>,
    reloads: VecDeque<Instant>,
    /// Whether the last reload helped is not known yet.
    proving: bool,
}

impl Governor {
    /// For a renderer that begins to play `now`.
    pub fn new(known: Known, now: Instant) -> Governor {
        Governor {
            known,
            normal: None,
            trimmed: false,
            holed: false,
            recent: VecDeque::new(),
            since: now,
            delay: None,
            clock: None,
            runs: false,
            grown: None,
            before: None,
            reloads: VecDeque::new(),
            proving: false,
        }
    }

    pub fn known(&self) -> Known {
        self.known
    }

    /// How far it is behind, once it plays. The first answers may be wrong by
    /// what its clock leaves out and by what it takes to settle.
    pub fn delay(&self) -> Option<Duration> {
        self.delay
    }

    /// What its clock shows means nothing for now.
    pub fn look_away(&mut self, now: Instant) {
        if let Some((_, since)) = &mut self.clock {
            *since = now;
        }
    }

    /// Whether another interruption is allowed; counts it if so.
    pub fn may_reload(&mut self, now: Instant) -> bool {
        let old = |at: &Instant| now.saturating_duration_since(*at) > RELOADS_WITHIN;
        self.reloads.retain(|at| !old(at));
        let may = self.reloads.len() < RELOADS;
        if may {
            self.reloads.push_back(now);
        }
        may
    }

    /// It plays the stream from the beginning again.
    pub fn reloaded(&mut self, now: Instant) {
        *self = Governor {
            reloads: std::mem::take(&mut self.reloads),
            proving: true,
            ..Governor::new(self.known, now)
        };
    }

    /// The renderer shows `clock`, and would show `length` without a delay.
    /// `hung`: the network did, lately.
    pub fn update(
        &mut self,
        now: Instant,
        clock: Duration,
        length: Duration,
        hung: bool,
    ) -> Action {
        let last = *self.clock.get_or_insert((clock, now));
        self.runs |= !clock.is_zero();
        self.holed |= hung;
        if last.0 != clock {
            self.clock = Some((clock, now));
        } else if self.stands(now - last.1, hung) {
            if self.before.take().is_some() {
                self.known.trims = Some(false);
            }
            return self.reload(now);
        }
        if !self.runs {
            return Action::Nothing;
        }
        let behind = length.saturating_sub(clock);
        let settled = now.saturating_duration_since(self.since) >= SETTLES;
        if settled {
            self.recent.push_back(behind);
        }
        if self.recent.len() > QUESTIONS {
            self.recent.pop_front();
        }
        match self.recent.iter().min() {
            Some(&delay) if self.recent.len() == QUESTIONS => {
                self.delay = Some(delay);
                self.judge(now, delay, hung)
            }
            _ => {
                self.delay = Some(self.delay.map_or(behind, |delay| delay.min(behind)));
                Action::Nothing
            }
        }
    }

    /// Whether a clock that has shown the same `time` for so long waits for
    /// more than beginning anew takes.
    fn stands(&self, time: Duration, hung: bool) -> bool {
        let anew = self.known.delay.unwrap_or_default() + EFFECT;
        let trimmed = self.known.trims.is_none() && self.before.is_some();
        let least = if hung || trimmed {
            STANDS_LIKELY
        } else {
            STANDS
        };
        self.runs && time > least.max(anew)
    }

    fn reload(&mut self, now: Instant) -> Action {
        match self.may_reload(now) {
            true => Action::Reload,
            false => Action::Nothing,
        }
    }

    /// Whether something may be left out. One of which that is not known may
    /// have to begin anew for it.
    fn may_trim(&self) -> bool {
        match self.known.trims {
            Some(works) => works,
            None => self.reloads.len() < RELOADS,
        }
    }

    fn trim(&mut self, now: Instant, delay: Duration, time: Duration) -> Action {
        if self.known.trims.is_none() {
            // It takes a while to run dry.
            self.since = now;
        }
        self.before = Some(delay);
        self.trimmed = true;
        self.grown = None;
        self.recent.clear();
        Action::Trim(time.clamp(LEAST_TRIM, MOST_TRIM))
    }

    fn judge(&mut self, now: Instant, delay: Duration, hung: bool) -> Action {
        let normal = *self.normal.get_or_insert(match self.known.delay {
            // It is not only that some begin further behind than the last time.
            Some(known) if self.holed || delay > known + LATEST => known,
            _ => delay,
        });
        // What came of it cannot be told from what the network did.
        if let Some(before) = self.before.take().filter(|_| !hung) {
            let works = delay + EFFECT <= before;
            self.known.trims = Some(works);
            if !works && self.reloads.is_empty() {
                // A bad start may be all that is wrong.
                return self.reload(now);
            }
        }
        let late = delay.saturating_sub(normal);
        if late > if self.may_trim() { LATE } else { LATER } {
            let since = *self.grown.get_or_insert(now);
            let much = late > LATEST && self.reloads.len() < RELOADS;
            if now.saturating_duration_since(since) < LASTS || hung && !much {
                // It may pass by itself, or be what this network needs.
                return Action::Nothing;
            }
            if self.may_trim() && !much {
                return self.trim(now, delay, late - MARGIN);
            }
            if !self.proving {
                return self.reload(now);
            }
            // That is how it is now.
            self.normal = Some(delay);
            self.known.delay = Some(delay);
        } else {
            let normal = normal.min(delay);
            self.normal = Some(normal);
            if !self.trimmed {
                self.known.delay = Some(self.known.delay.map_or(normal, |d| d.min(normal)));
            }
        }
        self.grown = None;
        self.proving = false;
        let normal = self.normal.unwrap_or(delay);
        // If it runs dry, it has to begin anew.
        let (long, time) = match self.known.trims {
            Some(true) => (TRIMMED, normal.saturating_sub(TRIMMED) / 2),
            _ => (LONG, LEAST_TRIM),
        };
        if !self.may_trim() || hung || normal <= long || delay > normal + EFFECT {
            return Action::Nothing;
        }
        self.trim(now, delay, time)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A renderer in a time of its own. It goes in steps of 0.1 s.
    struct Renderer {
        /// How much it wants to have before it plays, and after it had only
        /// `low` left; `None`: then it plays what comes.
        start: Duration,
        again: Option<Duration>,
        low: Duration,
        /// How far its clock is behind what it shows, besides that it counts
        /// whole seconds.
        clock_lag: Duration,
        /// How much of the stream it got, and shows.
        has: Duration,
        shows: Duration,
        /// How much it waits for.
        wants: Option<Duration>,
    }

    /// What a session came to.
    #[derive(Debug)]
    struct Outcome {
        /// How far the picture was behind in the end.
        delay: Duration,
        /// For how long it stood still, after it had begun.
        stood: Duration,
        reloads: u32,
        trims: u32,
        known: Known,
    }

    const STEP: Duration = millis(100);

    impl Renderer {
        fn new(start: u64, again: Option<u64>) -> Renderer {
            Renderer {
                start: millis(start),
                again: again.map(millis),
                low: Duration::ZERO,
                clock_lag: Duration::ZERO,
                has: Duration::ZERO,
                shows: Duration::ZERO,
                wants: Some(millis(start)),
            }
        }

        fn step(&mut self) {
            let left = self.has - self.shows;
            if self.wants.is_some_and(|wants| left >= wants) {
                self.wants = None;
            }
            if self.wants.is_none() {
                self.shows += STEP.min(left);
                if left < self.low.max(STEP) {
                    self.wants = self.again;
                }
            }
        }

        fn clock(&self) -> Duration {
            Duration::from_secs(self.shows.saturating_sub(self.clock_lag).as_secs())
        }

        /// Plays for `secs` seconds. The network carries nothing for a while:
        /// from when, and for how long, both in seconds.
        fn play(mut self, known: Known, secs: u32, gaps: &[(f64, f64)]) -> Outcome {
            let begun = Instant::now();
            let mut governor = Governor::new(known, begun);
            // How much of the stream there is, and what was left out of it.
            let (mut length, mut trim) = (Duration::ZERO, Duration::ZERO);
            let mut left_out = Duration::ZERO;
            let mut outcome = Outcome {
                delay: Duration::ZERO,
                stood: Duration::ZERO,
                reloads: 0,
                trims: 0,
                known,
            };
            let mut started = false;
            for n in 1..secs * 10 {
                let at = STEP * n;
                match trim {
                    Duration::ZERO => length += STEP,
                    _ => {
                        trim = trim.saturating_sub(STEP);
                        left_out += STEP;
                    }
                }
                let time = at.as_secs_f64();
                let hangs = gaps
                    .iter()
                    .any(|(from, len)| (*from..from + len).contains(&time));
                if !hangs {
                    self.has = length;
                }
                let before = self.shows;
                self.step();
                started |= self.shows > before;
                if started && self.shows == before {
                    outcome.stood += STEP;
                }
                if n % 8 != 0 || hangs {
                    continue;
                }
                let hung = gaps
                    .iter()
                    .any(|(from, _)| (*from..from + 15.0).contains(&time));
                match governor.update(begun + at, self.clock(), length, hung) {
                    Action::Nothing => {}
                    Action::Trim(time) => {
                        outcome.trims += 1;
                        trim = time;
                    }
                    Action::Reload => {
                        outcome.reloads += 1;
                        governor.reloaded(begun + at);
                        // It takes a second to begin.
                        (self.has, self.shows) = (Duration::ZERO, Duration::ZERO);
                        self.wants = Some(self.start);
                        length = Duration::ZERO;
                    }
                }
            }
            outcome.delay = length - self.shows;
            outcome.known = governor.known();
            outcome
        }
    }

    /// Like Kodi: under a second behind, until it has to wait. Then it wants
    /// eight.
    fn hasty() -> Renderer {
        Renderer::new(900, Some(8000))
    }

    #[test]
    fn one_that_waited_begins_anew() {
        let calm = hasty().play(Known::default(), 60, &[]);
        assert_eq!((calm.reloads, calm.trims), (0, 0), "{calm:?}");
        assert_eq!(calm.stood, Duration::ZERO);
        assert_eq!(calm.known.trims, None);

        let hung = hasty().play(calm.known, 60, &[(20.0, 1.5)]);
        assert_eq!(hung.reloads, 1, "{hung:?}");
        assert!(hung.delay < millis(1000), "{hung:?}");
        assert!(hung.stood < millis(5500), "{hung:?}");

        // It never comes to rest: then rather the long delay.
        let gaps: Vec<_> = (1..12).map(|n| (f64::from(n) * 20.0, 1.5)).collect();
        let bad = hasty().play(calm.known, 240, &gaps);
        assert_eq!(bad.reloads, RELOADS as u32, "{bad:?}");
        assert!(bad.delay > millis(7000), "{bad:?}");
    }

    /// The clock of Kodi says that it is a second further behind than it is.
    #[test]
    fn a_wrong_clock_does_no_harm() {
        let mut renderer = hasty();
        renderer.clock_lag = millis(900);
        let outcome = renderer.play(Known::default(), 60, &[]);
        assert_eq!((outcome.reloads, outcome.trims), (0, 0), "{outcome:?}");
        assert_eq!(outcome.stood, Duration::ZERO);
    }

    /// Like those with GStreamer.
    #[test]
    fn a_long_delay_is_trimmed() {
        for (start, secs) in [(2_900, 60), (7_500, 90)] {
            let outcome = Renderer::new(start, None).play(Known::default(), secs, &[]);
            assert!(outcome.delay <= millis(2000) + HEAD, "{outcome:?}");
            // With some left for a bad moment.
            assert!(outcome.delay >= millis(1000), "{outcome:?}");
            assert_eq!(outcome.stood, Duration::ZERO, "{outcome:?}");
            assert_eq!(outcome.reloads, 0);
            assert_eq!(outcome.known.trims, Some(true));
            // As it was before.
            let normal = outcome.known.delay.unwrap();
            assert!(normal.abs_diff(millis(start)) < millis(300), "{normal:?}");
        }
    }

    /// Its clock counts whole seconds, and was seen to do so when it began.
    #[test]
    fn the_first_estimate_is_a_good_one() {
        let begun = Instant::now();
        let mut governor = Governor::new(Known::default(), begun);
        for n in 0..20 {
            let shows = millis(1100) + POLL * n;
            let clock = Duration::from_secs(shows.as_secs());
            governor.update(begun + POLL * n, clock, shows + millis(2000), false);
            let delay = governor.delay().unwrap();
            assert!(delay.abs_diff(millis(2000)) <= millis(200), "{delay:?}");
        }
        // It has not begun to count.
        let mut governor = Governor::new(Known::default(), begun);
        governor.update(begun, Duration::ZERO, millis(3000), false);
        assert_eq!(governor.delay(), None);
    }

    /// Those with GStreamer play on after a hole, later by what it was longer
    /// than their memory. Others want more in it than when they began.
    #[test]
    fn a_hole_leaves_no_delay() {
        let known = |trims| Known {
            delay: Some(millis(1400)),
            trims,
        };
        let trimmed = Renderer::new(3_000, None);
        let trimmed = trimmed.play(Known::default(), 60, &[]);
        assert_eq!(trimmed.known.trims, Some(true));
        for (start, again, known, reloads) in [
            (1400, None, known(Some(true)), 0),
            (1400, None, known(None), 0),
            (3000, None, trimmed.known, 0),
            (1400, Some(2900), known(Some(false)), 1),
        ] {
            let calm = Renderer::new(start, again).play(known, 180, &[]);
            assert_eq!(calm.reloads, 0, "{calm:?}");
            for hole in [2.0, 2.5, 3.0] {
                let holes = [(60.0, hole), (90.0, hole)];
                let renderer = Renderer::new(start, again);
                let after = renderer.play(known, 180, &holes);
                let grown = after.delay.saturating_sub(calm.delay);
                assert!(grown <= millis(800), "{hole}: {calm:?} {after:?}");
                assert!(after.reloads <= 2 * reloads, "{hole}: {after:?}");
                // It does not run dry for it.
                assert!(after.delay + millis(300) >= calm.delay, "{after:?}");
                assert_eq!(
                    after.known.trims.unwrap_or(true),
                    known.trims != Some(false)
                );
            }
        }
        // One that was interrupted enough.
        let holes: Vec<_> = (3..8).map(|n| (f64::from(n) * 30.0, 6.0)).collect();
        let bad = Renderer::new(1_400, None).play(known(Some(true)), 330, &holes);
        assert_eq!(bad.reloads, RELOADS as u32, "{bad:?}");
        assert!(bad.delay <= millis(2200), "{bad:?}");
        // It becomes no less with every hole.
        let holes: Vec<_> = (1..60).map(|n| (f64::from(n) * 60.0, 2.5)).collect();
        let hour = Renderer::new(1_400, None).play(known(Some(true)), 3600, &holes);
        assert!(hour.delay >= millis(1200), "{hour:?}");
        assert!(hour.delay <= millis(2200), "{hour:?}");
        assert_eq!(hour.reloads, 0);
    }

    /// Many are not equally far behind each time they begin. To interrupt them
    /// gains nothing.
    #[test]
    fn a_late_start_is_no_delay_to_take_back() {
        let mut known = Known {
            delay: None,
            trims: Some(false),
        };
        for start in [3000, 4500, 3000, 4500, 3200, 4600] {
            let calm = Renderer::new(start, None).play(known, 60, &[]);
            assert_eq!((calm.reloads, calm.stood), (0, Duration::ZERO), "{calm:?}");
            // Nor does a short hole that they do not notice.
            let hung = Renderer::new(start, None).play(known, 60, &[(30.0, 1.0)]);
            assert_eq!((hung.reloads, hung.stood), (0, Duration::ZERO), "{hung:?}");
            known = calm.known;
        }
        // But a hole right at the beginning is told by what they did before.
        let hung = Renderer::new(1400, None).play(
            Known {
                delay: Some(millis(1400)),
                ..known
            },
            60,
            &[(3.0, 3.0)],
        );
        assert_eq!(hung.reloads, 1, "{hung:?}");
        assert!(hung.delay <= millis(1500), "{hung:?}");
    }

    /// Some want back what was taken from them.
    #[test]
    fn trimming_is_tried_once() {
        let greedy = || Renderer {
            low: millis(2700),
            ..Renderer::new(3000, Some(3000))
        };
        let first = greedy().play(Known::default(), 60, &[]);
        assert_eq!((first.trims, first.reloads), (1, 1), "{first:?}");
        assert!(first.stood < millis(5000), "{first:?}");
        assert_eq!(first.known.trims, Some(false));

        let second = greedy().play(first.known, 60, &[]);
        assert_eq!((second.trims, second.reloads), (0, 0), "{second:?}");
        assert_eq!(second.stood, Duration::ZERO, "{second:?}");
    }

    #[test]
    fn what_is_remembered() {
        for (delay, trims, text) in [
            (Some(850), Some(false), "850 no"),
            (Some(2200), Some(true), "2200 yes"),
            (Some(3000), None, "3000"),
        ] {
            let delay = delay.map(millis);
            let known = Known { delay, trims };
            assert_eq!(known.to_string(), text);
            assert_eq!(Known::read(text), known);
        }
        for odd in ["", "x yes no", "0", "-5 maybe", "99999999999999999999999"] {
            assert_eq!(Known::read(odd), Known::default(), "{odd}");
        }
    }
}
