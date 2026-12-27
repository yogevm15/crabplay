use std::fmt;
use std::time::Duration;

use crabplay_core::Stats;

/// What reached the receiver during the last second or so. An average since
/// the start would hide that the picture stutters now.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Rates {
    /// Since the session started.
    pub elapsed_ms: u64,
    pub fps: f64,
    pub mbit_per_s: f64,
    /// Pictures that did not make it.
    pub dropped: u64,
    /// The quality is lowered for now, because the network is slow.
    pub lowered: bool,
    /// How far a file was sent as a picture. It stays there while the
    /// connection is lost, so another session can start there.
    pub position: Option<Duration>,
}

/// `1:05 · 60 fps · 8.1 Mbit/s`
impl fmt::Display for Rates {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} · {:.0} fps · {:.1} Mbit/s",
            self.clock(),
            self.fps,
            self.mbit_per_s
        )?;
        if self.dropped > 0 {
            write!(f, " · {} dropped", self.dropped)?;
        }
        Ok(())
    }
}

impl Rates {
    /// The elapsed time.
    pub fn clock(&self) -> String {
        clock(Duration::from_millis(self.elapsed_ms))
    }
}

/// A time or a length: `1:05`, `1:02:03`.
pub fn clock(time: Duration) -> String {
    let s = time.as_secs();
    let (h, m, s) = (s / 3600, s / 60 % 60, s % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// Turns the running totals of a session's [`Stats`] into [`Rates`].
#[derive(Default)]
pub struct RateMeter {
    previous: Stats,
}

impl RateMeter {
    /// The rates since the last call, for the receiver that gets the least
    /// if there are several.
    pub fn next(&mut self, now: &Stats) -> Rates {
        let before = std::mem::replace(&mut self.previous, now.clone());
        let interval = now.elapsed_ms.saturating_sub(before.elapsed_ms);
        let (frames, bytes, dropped) = now
            .receivers
            .iter()
            .map(|r| {
                let old = before.receivers.iter().find(|o| o.name == r.name);
                let since = |new: u64, old: Option<u64>| new.saturating_sub(old.unwrap_or(0));
                (
                    since(r.video_sent, old.map(|o| o.video_sent)),
                    since(r.video_bytes_sent, old.map(|o| o.video_bytes_sent)),
                    since(r.video_dropped, old.map(|o| o.video_dropped)),
                )
            })
            .min()
            .unwrap_or_default();
        let secs = interval.max(1) as f64 / 1000.0;
        Rates {
            elapsed_ms: now.elapsed_ms,
            fps: frames as f64 / secs,
            mbit_per_s: bytes as f64 * 8.0 / secs / 1e6,
            dropped,
            lowered: now.quality_lowered,
            position: now.position,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabplay_core::events::ReceiverStats;

    fn receiver(name: &str, sent: u64, bytes: u64, dropped: u64) -> ReceiverStats {
        let mut r = ReceiverStats::default();
        r.name = name.into();
        r.video_sent = sent;
        r.video_bytes_sent = bytes;
        r.video_dropped = dropped;
        r
    }

    fn stats(elapsed_ms: u64, receivers: Vec<ReceiverStats>) -> Stats {
        let mut s = Stats::default();
        s.elapsed_ms = elapsed_ms;
        s.receivers = receivers;
        s
    }

    #[test]
    fn shows_the_last_interval_and_not_the_average() {
        let mut line = RateMeter::default();
        let mut s = stats(60_000, vec![receiver("TV", 3600, 60_000_000, 0)]);
        s.position = Some(Duration::from_secs(90));
        assert_eq!(RateMeter::default().next(&s).position, s.position);
        assert_eq!(line.next(&s).to_string(), "1:00 · 60 fps · 8.0 Mbit/s");
        // Then the network stalls.
        let s = stats(62_000, vec![receiver("TV", 3610, 60_250_000, 110)]);
        assert_eq!(
            line.next(&s).to_string(),
            "1:02 · 5 fps · 1.0 Mbit/s · 110 dropped"
        );
        // The receiver is away: nothing arrives.
        let s = stats(63_000, vec![receiver("TV", 3610, 60_250_000, 110)]);
        assert_eq!(line.next(&s).to_string(), "1:03 · 0 fps · 0.0 Mbit/s");
    }

    #[test]
    fn shows_the_receiver_that_gets_the_least() {
        let s = stats(
            1000,
            vec![
                receiver("A", 60, 1_000_000, 0),
                receiver("B", 20, 250_000, 40),
            ],
        );
        let line = RateMeter::default().next(&s).to_string();
        assert_eq!(line, "0:01 · 20 fps · 2.0 Mbit/s · 40 dropped");
    }

    #[test]
    fn long_sessions_show_hours() {
        let at = |elapsed_ms| Rates {
            elapsed_ms,
            ..Rates::default()
        };
        assert_eq!(at(3_599_999).clock(), "59:59");
        assert_eq!(at(3_723_000).clock(), "1:02:03");
    }

    #[test]
    fn before_the_first_frame() {
        let line = RateMeter::default().next(&Stats::default()).to_string();
        assert_eq!(line, "0:00 · 0 fps · 0.0 Mbit/s");
    }
}
