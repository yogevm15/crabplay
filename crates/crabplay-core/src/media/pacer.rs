//! Cutting a source that is faster than the stream down to its rate.

use crate::util::ratio::Ratio;

/// Picks which frames of a source to keep so that they come at an even
/// rate. Times are in microseconds on any one clock.
///
/// Frames are due on a grid. Measuring from the last frame kept instead
/// would halve a source that is only a little too fast: 75 Hz has no two
/// frames that are nearly 1/60 s apart, but one every 2/75 s.
#[derive(Debug, Clone)]
pub struct FramePacer {
    interval: u64,
    due: Option<u64>,
}

impl FramePacer {
    /// At most `rate`.
    pub fn new(rate: Ratio) -> FramePacer {
        FramePacer {
            interval: 1_000_000 * u64::from(rate.den) / u64::from(rate.num.max(1)),
            due: None,
        }
    }

    /// Cuts a source of `from` down to `rate`; one that is not faster
    /// keeps every frame, however uneven they come.
    #[cfg(any(feature = "h264", feature = "ffmpeg", test))]
    pub fn cutting(from: Ratio, rate: Ratio) -> FramePacer {
        let mut pacer = FramePacer::new(rate);
        if from.as_f64() < rate.as_f64() + 0.01 {
            pacer.interval = 0;
        }
        pacer
    }

    /// The earliest time of the next frame. A quarter of an interval
    /// before it is due: a source at exactly the rate has jitter.
    pub fn next(&self) -> u64 {
        self.due.map_or(0, |due| due - self.interval / 4)
    }

    /// The frame at `at` was kept.
    pub fn keep(&mut self, at: u64) {
        let next = self.due.unwrap_or(at) + self.interval;
        // More than an interval late, the source paused: start afresh
        // instead of catching up with a burst.
        self.due = Some(if at > next { at + self.interval } else { next });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jitter(n: u64) -> u64 {
        n.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 40
    }

    /// The times kept of `secs` seconds at `from` Hz, each up to
    /// `jitter_us` late.
    fn kept(from: u64, to: u32, secs: u64, jitter_us: u64) -> Vec<u64> {
        let mut pacer = FramePacer::new(Ratio::integer(to));
        (0..from * secs)
            .map(|n| 7_000_000 + n * 1_000_000 / from + jitter(n) % (jitter_us + 1))
            .filter(|&at| {
                let keep = at >= pacer.next();
                if keep {
                    pacer.keep(at);
                }
                keep
            })
            .collect()
    }

    #[test]
    fn a_faster_source_comes_out_evenly_at_the_rate() {
        for (from, to) in [
            (60, 60),
            (75, 60),
            (90, 60),
            (100, 60),
            (120, 60),
            (144, 60),
            (165, 60),
            (240, 60),
            (60, 50),
            (60, 30),
        ] {
            for jitter_us in [0, 3000] {
                let times = kept(from, to, 10, jitter_us);
                let want = to as usize * 10;
                assert!(
                    (want - 3..=want + 1).contains(&times.len()),
                    "{from} -> {to}: {} frames",
                    times.len()
                );
                // Never two frames missing in a row.
                let gap = times.windows(2).map(|w| w[1] - w[0]).max().unwrap();
                let most = 1_000_000 / u64::from(to) + 1_000_000 / from + jitter_us + 10;
                assert!(gap <= most, "{from} -> {to}: a gap of {gap} us");
            }
        }
    }

    #[test]
    fn a_slower_source_keeps_every_frame() {
        assert_eq!(kept(50, 60, 10, 3000).len(), 500);
        assert_eq!(kept(24, 60, 10, 3000).len(), 240);
        let mut pacer = FramePacer::cutting(Ratio::integer(60), Ratio::integer(60));
        for at in [0, 1, 2, 50_000, 50_001] {
            assert!(at >= pacer.next());
            pacer.keep(at);
        }
    }

    #[test]
    fn no_burst_after_a_pause() {
        let mut pacer = FramePacer::new(Ratio::integer(60));
        pacer.keep(0);
        let mut kept = Vec::new();
        for n in 0..144 {
            let at = 5_000_000 + n * 1_000_000 / 144;
            if at >= pacer.next() {
                pacer.keep(at);
                kept.push(at);
            }
        }
        assert!(kept.len() <= 61, "{}", kept.len());
        assert!(kept[1] - kept[0] > 12_000, "{:?}", &kept[..3]);
    }
}
