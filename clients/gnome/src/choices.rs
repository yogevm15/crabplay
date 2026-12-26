//! The frame rates and resolutions offered for a receiver, and asking each
//! receiver what it takes.

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// The largest picture and the highest frame rate a receiver takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

impl Default for Limits {
    /// For a receiver that does not say (the safe mirroring default).
    fn default() -> Limits {
        Limits {
            width: 1920,
            height: 1080,
            fps: 60,
        }
    }
}

/// The screen-sharing frame rates.
const FPS: &[u32] = &[30, 60, 120, 144];

/// The resolution that leaves it to the input and the receiver (at most
/// 1080p).
pub const AUTOMATIC: &str = "Automatic";

/// The other resolutions: a box the picture is scaled to fit, keeping its
/// shape.
const SIZES: &[(&str, (u32, u32))] = &[
    ("4K", (3840, 2160)),
    ("1440p", (2560, 1440)),
    ("1080p", (1920, 1080)),
    ("720p", (1280, 720)),
    ("540p", (960, 540)),
];

/// Which of the receivers `names` to select. One the user acted on
/// (`settled`) stays; before that, the one used last is taken once it is
/// found, whatever is `shown` until then.
pub fn receiver(names: &[&str], shown: Option<&str>, last: Option<&str>, settled: bool) -> usize {
    let find = |name: Option<&str>| names.iter().position(|n| Some(*n) == name);
    let (first, second) = if settled {
        (shown, last)
    } else {
        (last, shown)
    };
    find(first).or_else(|| find(second)).unwrap_or(0)
}

/// The frame rates within `limits` (at least the lowest one), and which of
/// them is the best for someone who wants `wanted`.
pub fn fps(limits: Limits, wanted: u32) -> (Vec<u32>, usize) {
    let mut offered: Vec<u32> = FPS.iter().copied().filter(|&f| f <= limits.fps).collect();
    if offered.is_empty() {
        offered.push(FPS[0]);
    }
    let pick = offered.iter().rposition(|&f| f <= wanted).unwrap_or(0);
    (offered, pick)
}

/// The resolutions within `limits`, and which of them stands for `wanted`.
pub fn sizes(limits: Limits, wanted: &str) -> (Vec<&'static str>, usize) {
    let fitting = SIZES
        .iter()
        .filter(|(_, (w, h))| *w <= limits.width && *h <= limits.height)
        .map(|(label, _)| *label);
    let offered: Vec<_> = std::iter::once(AUTOMATIC).chain(fitting).collect();
    let pick = offered.iter().position(|l| *l == wanted).unwrap_or(0);
    (offered, pick)
}

/// The pixels of a resolution; `None` for [`AUTOMATIC`].
pub fn pixels(label: &str) -> Option<(u32, u32)> {
    SIZES.iter().find(|(l, _)| *l == label).map(|(_, px)| *px)
}

/// How long until a receiver that did not answer is asked again: it may
/// have been asleep.
const RETRY: [Duration; 3] = [
    Duration::from_secs(5),
    Duration::from_secs(15),
    Duration::from_secs(60),
];

/// What the receivers said they take, and which to ask.
#[derive(Default)]
pub struct Probes(HashMap<String, Probe>);

#[derive(Default)]
struct Probe {
    /// Where it was asked last.
    address: (String, u16),
    limits: Limits,
    failures: usize,
    /// When to ask again.
    again: Option<Instant>,
}

impl Probes {
    /// The latest answer of the receiver `name`.
    pub fn limits(&self, name: &str) -> Limits {
        self.0.get(name).map(|p| p.limits).unwrap_or_default()
    }

    /// Whether to ask the receiver now: it is new, it moved, or it did not
    /// answer a while ago. The caller then does.
    pub fn due(&mut self, name: &str, address: &(String, u16), now: Instant) -> bool {
        let p = self.0.entry(name.to_owned()).or_default();
        if p.address != *address {
            p.address = address.clone();
            p.failures = 0;
            p.again = Some(now);
        }
        let due = p.again.is_some_and(|t| t <= now);
        if due {
            p.again = None;
        }
        due
    }

    /// The receiver answered with its limits, or did not answer (`None`).
    pub fn done(
        &mut self,
        name: &str,
        address: &(String, u16),
        limits: Option<Limits>,
        now: Instant,
    ) {
        let Some(p) = self.0.get_mut(name).filter(|p| p.address == *address) else {
            return;
        };
        match limits {
            Some(l) => p.limits = l,
            None => {
                p.again = Some(now + RETRY[p.failures.min(RETRY.len() - 1)]);
                p.failures += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TV_4K: Limits = Limits {
        width: 3840,
        height: 2160,
        fps: 120,
    };

    #[test]
    fn offers_what_the_receiver_takes() {
        assert_eq!(fps(Limits::default(), 60), (vec![30, 60], 1));
        assert_eq!(fps(TV_4K, 60), (vec![30, 60, 120], 1));
        let slow = Limits {
            fps: 24,
            ..Limits::default()
        };
        assert_eq!(fps(slow, 60), (vec![30], 0));
        let (offered, _) = sizes(Limits::default(), AUTOMATIC);
        assert_eq!(offered, [AUTOMATIC, "1080p", "720p", "540p"]);
        assert_eq!(pixels("1440p"), Some((2560, 1440)));
        assert_eq!(pixels(AUTOMATIC), None);
    }

    #[test]
    fn the_wanted_choice_returns_with_a_receiver_that_takes_it() {
        assert_eq!(fps(Limits::default(), 120).1, 1); // 60
        assert_eq!(fps(TV_4K, 120).1, 2);
        assert_eq!(sizes(Limits::default(), "4K").1, 0); // automatic
        assert_eq!(sizes(TV_4K, "4K").1, 1);
    }

    #[test]
    fn the_receiver_does_not_change_under_the_user() {
        // The one used last is off: another one is shown, and stays when a
        // third one comes.
        let last = Some("Living Room");
        assert_eq!(receiver(&["Bedroom"], None, last, false), 0);
        let shown = Some("Bedroom");
        assert_eq!(receiver(&["Attic", "Bedroom"], shown, last, false), 1);
        // The one used last comes: taken, unless the user did something.
        let names = ["Attic", "Bedroom", "Living Room"];
        assert_eq!(receiver(&names, shown, last, false), 2);
        assert_eq!(receiver(&names, shown, last, true), 1);
        assert_eq!(receiver(&[], None, None, false), 0);
    }

    #[test]
    fn asks_again_after_a_failure_or_a_move() {
        let mut probes = Probes::default();
        let old = ("192.168.1.5".to_owned(), 7000);
        let new = ("192.168.1.9".to_owned(), 7000);
        let t0 = Instant::now();
        let at = |s| t0 + Duration::from_secs(s);

        assert!(probes.due("TV", &old, t0));
        assert!(!probes.due("TV", &old, at(100)), "still being asked");
        probes.done("TV", &old, None, at(100));
        assert!(!probes.due("TV", &old, at(104)));
        assert!(probes.due("TV", &old, at(105)));
        probes.done("TV", &old, None, at(105));
        assert!(!probes.due("TV", &old, at(119)), "backs off");
        assert!(probes.due("TV", &old, at(120)));

        // It gets another address: ask there, and ignore the late answer.
        assert!(probes.due("TV", &new, at(121)));
        probes.done("TV", &old, None, at(122));
        probes.done("TV", &new, Some(TV_4K), at(123));
        assert_eq!(probes.limits("TV"), TV_4K);
        assert!(!probes.due("TV", &new, at(10_000)), "answered");
        assert_eq!(probes.limits("another"), Limits::default());
    }
}
