//! The session's PCM as a sink needs it: stereo, at the sample rate of its
//! codec and in frames of the codec's size, each with its own timestamp.

use crate::types::AudioInfo;
use crate::util::ratio::Ratio;

/// Input samples that make one output sample.
const TAPS: usize = 32;
/// How many of them come before the output sample.
const PAST: usize = TAPS / 2 - 1;
/// The most positions between two input samples that get a filter of their
/// own (44.1 to 48 kHz has 160); others take the nearest before them.
const MAX_PHASES: u64 = 1024;

/// Resamples and cuts a session's sound (module docs).
pub struct Pcm {
    channels: usize,
    /// So many output samples for every `down` input samples.
    up: u64,
    down: u64,
    /// One for each position between two input samples; `None`: the rate
    /// stays.
    filters: Option<Vec<[f32; TAPS]>>,
    /// Samples per channel in a frame that comes out.
    frame: usize,
    /// Input still needed. The next output sample is `at / up` samples after
    /// the first [`PAST`] of it.
    input: Vec<[f32; 2]>,
    at: u64,
    /// The pts the next input continues at.
    next_in: Option<u64>,
    /// Output that is not a whole frame yet, and the pts of its first sample.
    out: Vec<i16>,
    out_pts: u64,
}

/// Low-pass filters (a windowed sinc) for `up` positions between two input
/// samples.
fn filters(up: u64, down: u64) -> Vec<[f32; TAPS]> {
    use std::f64::consts::PI;
    let phases = up.min(MAX_PHASES);
    // Just below the lower of the two Nyquist frequencies.
    let cut = (up as f64 / down as f64).min(1.0) * 0.96;
    (0..phases)
        .map(|phase| {
            let shift = phase as f64 / phases as f64;
            let taps: [f64; TAPS] = std::array::from_fn(|i| {
                let x = i as f64 - PAST as f64 - shift;
                let sinc = if x == 0.0 {
                    cut
                } else {
                    (PI * x * cut).sin() / (PI * x)
                };
                // Blackman-Harris.
                let w = PI * x / (TAPS / 2) as f64;
                let window = 0.35875
                    + 0.48829 * w.cos()
                    + 0.14128 * (2.0 * w).cos()
                    + 0.01168 * (3.0 * w).cos();
                sinc * window
            });
            let sum: f64 = taps.iter().sum();
            taps.map(|t| (t / sum) as f32)
        })
        .collect()
}

impl Pcm {
    /// From the session's `input` to frames of `frame` samples at `rate`.
    /// Mono is doubled, channels past the second are left out.
    pub fn new(input: &AudioInfo, rate: u32, frame: u32) -> Pcm {
        let ratio = Ratio::reduced(rate.into(), input.sample_rate.into())
            .unwrap_or(Ratio::new(rate, input.sample_rate));
        let (up, down) = (ratio.num.into(), ratio.den.into());
        Pcm {
            channels: input.channels.into(),
            up,
            down,
            filters: (up != down).then(|| filters(up, down)),
            frame: frame as usize,
            input: Vec::new(),
            at: 0,
            next_in: None,
            out: Vec::new(),
            out_pts: 0,
        }
    }

    /// Takes s16le PCM whose first sample is `pts` (in input samples), and
    /// calls `f` with the pts (in output samples) and the PCM of every whole
    /// frame. After a gap it starts over at the new time.
    pub fn push(&mut self, pts: u64, data: &[u8], mut f: impl FnMut(u64, &[i16])) {
        if self.next_in != Some(pts) {
            self.input.clear();
            self.input.resize(PAST, [0.0; 2]);
            self.at = 0;
            self.out.clear();
            self.out_pts = pts * self.up / self.down;
        }
        let right = if self.channels > 1 { 2 } else { 0 };
        let samples = data
            .chunks_exact(2 * self.channels)
            .map(|s| [0, right].map(|c| i16::from_le_bytes([s[c], s[c + 1]])));
        self.next_in = Some(pts + samples.len() as u64);
        match &self.filters {
            None => self.out.extend(samples.flatten()),
            Some(filters) => {
                self.input.extend(samples.map(|s| s.map(f32::from)));
                loop {
                    let first = (self.at / self.up) as usize;
                    let Some(window) = self.input.get(first..first + TAPS) else {
                        break;
                    };
                    let phase = self.at % self.up * filters.len() as u64 / self.up;
                    let mut sum = [0f32; 2];
                    for (s, tap) in window.iter().zip(&filters[phase as usize]) {
                        sum[0] += s[0] * tap;
                        sum[1] += s[1] * tap;
                    }
                    self.out.extend(sum.map(|s| s.round() as i16));
                    self.at += self.down;
                }
                let used = (self.at / self.up).min(self.input.len() as u64);
                self.input.drain(..used as usize);
                self.at -= used * self.up;
            }
        }
        let mut frames = self.out.chunks_exact(2 * self.frame);
        for frame in &mut frames {
            f(self.out_pts, frame);
            self.out_pts += self.frame as u64;
        }
        let rest = frames.remainder().len();
        self.out.drain(..self.out.len() - rest);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(samples: impl IntoIterator<Item = i16>) -> Vec<u8> {
        samples.into_iter().flat_map(i16::to_le_bytes).collect()
    }

    /// One second of a 10 kHz tone, pushed in pieces of `chunk` samples:
    /// every frame's pts and size, and the signal to noise ratio in dB.
    fn convert(from: u32, to: u32, frame: u32, chunk: usize) -> (Vec<(u64, usize)>, f64) {
        let info = AudioInfo {
            sample_rate: from,
            channels: 2,
        };
        let tone = |i: usize, rate: u32| {
            let t = i as f64 / f64::from(rate);
            10_000.0 * (t * 10_000.0 * std::f64::consts::TAU).sin()
        };
        let data = bytes((0..from as usize).flat_map(|i| [tone(i, from).round() as i16; 2]));
        let (mut frames, mut out) = (Vec::new(), Vec::new());
        let mut pcm = Pcm::new(&info, to, frame);
        let mut pts = 1000;
        for c in data.chunks(chunk * 4) {
            pcm.push(pts, c, |pts, samples| {
                frames.push((pts, samples.len() / 2));
                out.extend_from_slice(samples);
            });
            pts += (c.len() / 4) as u64;
        }
        let (mut signal, mut noise) = (0.0, 0.0);
        // The first and the last samples lack the sound around them.
        for i in TAPS..out.len() / 2 - TAPS {
            let want = tone(i, to);
            signal += want * want;
            noise += (want - f64::from(out[2 * i])).powi(2);
        }
        (frames, 10.0 * (signal / noise).log10())
    }

    #[test]
    fn resamples_cleanly_whatever_the_chunks() {
        for (from, to) in [(44_100, 48_000), (48_000, 44_100), (96_000, 44_100)] {
            for chunk in [1, 352, 441, 5000] {
                let (frames, snr) = convert(from, to, 480, chunk);
                assert!(snr > 70.0, "{from}->{to}: {snr:.1} dB");
                assert_eq!(frames[0].0, 1000 * u64::from(to) / u64::from(from));
                assert!(frames.windows(2).all(|w| w[1].0 == w[0].0 + 480));
                assert!(frames.iter().all(|f| f.1 == 480));
                let missing = to as usize - frames.len() * 480;
                assert!(missing < 480 + TAPS, "{missing}");
            }
        }
    }

    #[test]
    fn the_same_rate_is_only_cut() {
        let (frames, snr) = convert(48_000, 48_000, 1024, 352);
        assert!(snr > 80.0, "{snr:.1} dB");
        assert_eq!(frames.len(), 48_000 / 1024);
    }

    /// Far apart rates: one input sample gives many, or many give one.
    #[test]
    fn unusual_rates_keep_the_time() {
        for (from, to) in [(300, 44_100), (4_410_000, 44_100)] {
            let info = AudioInfo {
                sample_rate: from,
                channels: 1,
            };
            let mut pcm = Pcm::new(&info, to, 1);
            let mut last = None;
            for pts in (0..from).step_by(30) {
                pcm.push(pts.into(), &bytes([500; 30]), |pts, _| last = Some(pts));
            }
            let end = u64::from(to) - TAPS as u64 * u64::from(to.div_ceil(from));
            assert!((end..to.into()).contains(&last.unwrap()), "{last:?}");
        }
    }

    #[test]
    fn a_gap_starts_over_at_its_time() {
        let info = AudioInfo {
            sample_rate: 48_000,
            channels: 1,
        };
        let mut pcm = Pcm::new(&info, 48_000, 100);
        let mut seen = Vec::new();
        for pts in [0, 150, 1000] {
            pcm.push(pts, &bytes([1; 150]), |pts, s| seen.push((pts, s.len())));
        }
        assert_eq!(seen, [(0, 200), (100, 200), (200, 200), (1000, 200)]);
    }

    #[test]
    fn channels_become_stereo() {
        let stereo = |channels, data: &[i16]| {
            let info = AudioInfo {
                sample_rate: 44_100,
                channels,
            };
            let mut out = Vec::new();
            Pcm::new(&info, 44_100, 2).push(0, &bytes(data.iter().copied()), |_, s| {
                out.extend_from_slice(s)
            });
            out
        };
        assert_eq!(stereo(1, &[1, 2]), [1, 1, 2, 2]);
        assert_eq!(stereo(4, &[1, 2, 3, 4, 5, 6, 7, 8]), [1, 2, 5, 6]);
    }

    /// Also when it starts or resumes, and at full volume.
    #[test]
    fn a_constant_level_stays() {
        let info = AudioInfo {
            sample_rate: 48_000,
            channels: 1,
        };
        for level in [1000, i16::MIN, i16::MAX] {
            let mut out = Vec::new();
            Pcm::new(&info, 44_100, 1).push(0, &bytes(vec![level; 4800]), |_, s| {
                out.extend_from_slice(s)
            });
            assert!(out[2 * TAPS..].iter().all(|&s| s == level));
        }
    }
}
