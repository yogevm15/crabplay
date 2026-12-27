//! Tick conversions, and the date.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Converts `ticks` at `rate` Hz to another rate, rounding down, without
/// overflowing for any realistic stream length.
pub fn rescale(ticks: u64, from_rate: u32, to_rate: u32) -> u64 {
    if from_rate == 0 {
        return 0;
    }
    ((ticks as u128 * to_rate as u128) / from_rate as u128) as u64
}

pub fn ticks_to_duration(ticks: u64, rate: u32) -> Duration {
    Duration::from_nanos(rescale(ticks, rate, 1_000_000_000))
}

/// How long ago 1970 is, for what is written down with its date.
pub fn since_1970() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rescale_ticks() {
        assert_eq!(rescale(90_000, 90_000, 48_000), 48_000);
        assert_eq!(rescale(1, 0, 48_000), 0);
        assert_eq!(
            ticks_to_duration(45_000, 90_000),
            Duration::from_millis(500)
        );
    }
}
