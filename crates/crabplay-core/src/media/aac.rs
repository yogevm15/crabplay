//! AAC-LC encoder for receivers that do not take PCM.
//!
//! Sources: ISO/IEC 14496-3 §1.A.2 (ADTS), §4.5.2.1 (frames of 1024 samples).

use std::collections::VecDeque;

use ruaac::{AacEncoder, EncoderOptions, ENCODER_DELAY};

use crate::error::{Error, Result};

/// Samples per channel of a frame.
pub const FRAME: usize = 1024;

/// The length of the header that each frame begins with.
pub const ADTS_HEADER: usize = 7;

const BITRATE: u32 = 192_000;

/// A stereo encoder. It holds back one frame, because it has to know the
/// next one.
pub struct Encoder {
    encoder: AacEncoder,
    /// The number that stands for the sample rate in the headers.
    rate_index: u8,
    /// When the sound of the frames to come begins.
    times: VecDeque<Option<u64>>,
    /// The input as the encoder wants it: all of the left channel, then the
    /// right one.
    planar: Vec<f32>,
    raw: Vec<u8>,
}

impl Encoder {
    pub fn new(sample_rate: u32) -> Result<Encoder> {
        let options = EncoderOptions::new(sample_rate, 2).bitrate(BITRATE);
        let encoder = AacEncoder::new(&options).map_err(error)?;
        // In the AudioSpecificConfig it follows 5 bits for the object type.
        let config = encoder.config().to_bytes();
        let rate_index = (u16::from_be_bytes([config[0], config[1]]) >> 7) as u8 & 0x0f;
        Ok(Encoder {
            encoder,
            rate_index,
            times: VecDeque::new(),
            planar: Vec::new(),
            raw: Vec::new(),
        })
    }

    /// Takes the next [`FRAME`] stereo samples, interleaved, and returns an
    /// encoded frame with its ADTS header. Both come with the time of their
    /// first sample, counted in samples: what an AAC decoder plays is one
    /// frame late, and the returned time makes up for it.
    pub fn encode(&mut self, pts: u64, pcm: &[i16]) -> Result<Option<(u64, Vec<u8>)>> {
        if self.times.is_empty() {
            // The first encoded frame ends where the sound begins, and has
            // no time if that is at 0.
            self.times.push_back(pts.checked_sub(ENCODER_DELAY as u64));
        }
        self.times.push_back(Some(pts));
        self.planar.clear();
        for channel in 0..2 {
            let samples = pcm.iter().skip(channel).step_by(2);
            self.planar.extend(samples.map(|s| f32::from(*s) / 32768.0));
        }
        let encoded = self.encoder.encode(&self.planar, &mut self.raw);
        if !encoded.map_err(error)? {
            return Ok(None);
        }
        let Some(pts) = self.times.pop_front().flatten() else {
            return Ok(None);
        };
        let mut frame = self.adts_header().to_vec();
        frame.extend_from_slice(&self.raw);
        Ok(Some((pts, frame)))
    }

    /// MPEG-4 without a checksum, AAC-LC, stereo, one frame of variable size.
    fn adts_header(&self) -> [u8; ADTS_HEADER] {
        const LC: u8 = 1;
        const STEREO: u8 = 2;
        let len = ADTS_HEADER + self.raw.len();
        [
            0xff,
            0xf1,
            LC << 6 | self.rate_index << 2,
            STEREO << 6 | (len >> 11) as u8,
            (len >> 3) as u8,
            (len << 5) as u8 | 0x1f,
            0xfc,
        ]
    }
}

fn error(e: ruaac::EncodeError) -> Error {
    Error::unsupported(format!("AAC: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::oracle::chord;

    #[test]
    fn frames_and_their_times() {
        let mut encoder = Encoder::new(44_100).unwrap();
        let pcm = chord(44_100, FRAME);
        // At the start, and after a gap.
        let mut encode = |pts| {
            let (pts, frame) = encoder.encode(pts, &pcm).unwrap()?;
            assert_eq!(frame[..3], [0xff, 0xf1, 0x50]);
            let len = u32::from_be_bytes([0, frame[3] & 3, frame[4], frame[5]]) >> 5;
            assert_eq!((frame[3] >> 6, len as usize), (2, frame.len()));
            Some(pts)
        };
        let times = [5000, 6024, 7048, 50_000, 51_024, 52_048].map(&mut encode);
        let expected = [
            None,
            Some(3976),
            Some(5000),
            Some(6024),
            Some(7048),
            Some(50_000),
        ];
        assert_eq!(times, expected);

        // Nothing comes before 0.
        let mut encoder = Encoder::new(48_000).unwrap();
        let times = [0, 1024, 2048].map(|pts| encoder.encode(pts, &pcm).unwrap().map(|f| f.0));
        assert_eq!(times, [None, None, Some(0)]);
        assert!(Encoder::new(48_001).is_err());
    }

    /// ffmpeg decodes every frame, at the right time and close to what went
    /// in.
    #[test]
    #[cfg(feature = "ffmpeg")]
    fn ffmpeg_decodes_it() {
        use crate::media::ffmpeg::tests::real_ffmpeg;
        use crate::media::oracle::{read_back, snr};
        if real_ffmpeg().is_none() {
            return;
        }
        for rate in [44_100, 48_000] {
            const FRAMES: usize = 100;
            let pcm = chord(rate, FRAMES * FRAME);
            let mut encoder = Encoder::new(rate).unwrap();
            let mut adts = Vec::new();
            for (i, pcm) in pcm.chunks(2 * FRAME).enumerate() {
                let frame = encoder.encode(((i + 1) * FRAME) as u64, pcm).unwrap();
                if let Some((pts, frame)) = frame {
                    // The first one begins at 0.
                    assert_eq!(pts as usize, (i - 1) * FRAME);
                    adts.extend(frame);
                }
            }
            let kbps = adts.len() * 8 * rate as usize / (FRAMES * FRAME) / 1000;
            assert!((180..=200).contains(&kbps), "{kbps} kbit/s");
            let decoded = read_back("ffmpeg", &adts, "-f s16le -");
            assert_eq!(decoded.len(), (FRAMES - 1) * FRAME * 4);
            let decoded = decoded.chunks(2).map(|b| i16::from_le_bytes([b[0], b[1]]));
            let decoded: Vec<i16> = decoded.skip(2 * FRAME).collect();
            let snr = snr(&pcm, &decoded);
            assert!(snr > 25.0, "{rate} Hz: {snr:.1} dB");
        }
    }
}
