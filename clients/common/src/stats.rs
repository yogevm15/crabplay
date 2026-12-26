use crabplay_core::Stats;

/// Turns the running totals of a session's [`Stats`] into what reached the
/// receiver since the last ones: `1:05 · 60 fps · 8.1 Mbit/s`. An average
/// since the start would hide that the picture stutters now.
#[derive(Default)]
pub struct StatsLine {
    previous: Stats,
}

impl StatsLine {
    /// The line for `now`, the session's latest stats.
    pub fn next(&mut self, now: &Stats) -> String {
        let before = std::mem::replace(&mut self.previous, now.clone());
        let interval = now.elapsed_ms.saturating_sub(before.elapsed_ms);
        // The receiver that gets the least, if there are several.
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
        let mut line = format!(
            "{}:{:02} · {:.0} fps · {:.1} Mbit/s",
            now.elapsed_ms / 60_000,
            now.elapsed_ms / 1000 % 60,
            frames as f64 / secs,
            bytes as f64 * 8.0 / secs / 1e6,
        );
        if dropped > 0 {
            line += &format!(" · {dropped} dropped");
        }
        line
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
        let mut line = StatsLine::default();
        let s = stats(60_000, vec![receiver("TV", 3600, 60_000_000, 0)]);
        assert_eq!(line.next(&s), "1:00 · 60 fps · 8.0 Mbit/s");
        // Then the network stalls.
        let s = stats(62_000, vec![receiver("TV", 3610, 60_250_000, 110)]);
        assert_eq!(line.next(&s), "1:02 · 5 fps · 1.0 Mbit/s · 110 dropped");
        // The receiver is away: nothing arrives.
        let s = stats(63_000, vec![receiver("TV", 3610, 60_250_000, 110)]);
        assert_eq!(line.next(&s), "1:03 · 0 fps · 0.0 Mbit/s");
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
        let line = StatsLine::default().next(&s);
        assert_eq!(line, "0:01 · 20 fps · 2.0 Mbit/s · 40 dropped");
    }

    #[test]
    fn before_the_first_frame() {
        let line = StatsLine::default().next(&Stats::default());
        assert_eq!(line, "0:00 · 0 fps · 0.0 Mbit/s");
    }
}
