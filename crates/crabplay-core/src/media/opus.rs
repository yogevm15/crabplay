//! Opus encoder for Google Cast: libopus with the one format that all
//! receivers take, 48 kHz stereo in frames of 10 ms.
//!
//! Sources: RFC 6716 (Opus), RFC 7845 §4.2 (the encoder's delay).

use std::ffi::{c_int, CStr};
use std::ptr::NonNull;

use opusic_sys as sys;

use crate::error::{Error, Result};

pub const SAMPLE_RATE: u32 = 48_000;
/// Samples per channel of a frame.
pub const FRAME: usize = 480;
/// A decoder plays the sound this many samples late.
pub const DELAY: u32 = 312;

const CHANNELS: usize = 2;
/// Bits per second.
pub const BITRATE: i32 = 128_000;
/// The longest that a frame can become (RFC 6716 §3.2.1).
const MAX_PACKET: usize = 1276;

pub struct Encoder(NonNull<sys::OpusEncoder>);

// SAFETY: libopus keeps nothing outside the encoder and does not mind which
// thread calls it.
unsafe impl Send for Encoder {}

impl Encoder {
    pub fn new() -> Result<Encoder> {
        let mut code = sys::OPUS_OK;
        // SAFETY: `code` outlives the call.
        let encoder = unsafe {
            sys::opus_encoder_create(
                SAMPLE_RATE as i32,
                CHANNELS as c_int,
                sys::OPUS_APPLICATION_AUDIO,
                &mut code,
            )
        };
        let encoder = Encoder(NonNull::new(encoder).ok_or_else(|| error(code))?);
        // SAFETY: the encoder is valid, and this request takes an `i32`.
        check(unsafe {
            sys::opus_encoder_ctl(encoder.0.as_ptr(), sys::OPUS_SET_BITRATE_REQUEST, BITRATE)
        })?;
        Ok(encoder)
    }

    /// Encodes [`FRAME`] stereo samples, interleaved. Silence becomes a small
    /// packet, never none.
    pub fn encode(&mut self, pcm: &[i16]) -> Result<Vec<u8>> {
        assert_eq!(pcm.len(), FRAME * CHANNELS);
        let mut packet = vec![0; MAX_PACKET];
        // SAFETY: the encoder is valid, `pcm` has as many samples as said and
        // `packet` as many bytes.
        let len = check(unsafe {
            sys::opus_encode(
                self.0.as_ptr(),
                pcm.as_ptr(),
                FRAME as c_int,
                packet.as_mut_ptr(),
                MAX_PACKET as i32,
            )
        })?;
        packet.truncate(len as usize);
        Ok(packet)
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: nothing uses the encoder after this.
        unsafe { sys::opus_encoder_destroy(self.0.as_ptr()) }
    }
}

/// libopus' results are errors when they are negative.
fn check(code: c_int) -> Result<c_int> {
    if code < 0 {
        return Err(error(code));
    }
    Ok(code)
}

fn error(code: c_int) -> Error {
    // SAFETY: a static string for every code.
    let text = unsafe { CStr::from_ptr(sys::opus_strerror(code)) };
    Error::unsupported(format!("Opus: {}", text.to_string_lossy()))
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::media::oracle::{chord, snr};

    pub struct Decoder(*mut sys::OpusDecoder);

    // SAFETY: as for the encoder.
    unsafe impl Send for Decoder {}

    impl Decoder {
        pub fn new() -> Decoder {
            let mut code = 0;
            // SAFETY: `code` outlives the call.
            let decoder = unsafe { sys::opus_decoder_create(48_000, 2, &mut code) };
            assert_eq!(code, sys::OPUS_OK);
            Decoder(decoder)
        }

        /// The [`FRAME`] stereo samples of `packet`.
        pub fn decode(&mut self, packet: &[u8]) -> Vec<i16> {
            let mut pcm = vec![0; 5760 * 2];
            let (len, room) = (packet.len() as i32, 5760);
            // SAFETY: the decoder is valid, and the lengths are the slices'.
            let samples = unsafe {
                sys::opus_decode(self.0, packet.as_ptr(), len, pcm.as_mut_ptr(), room, 0)
            };
            assert_eq!(samples, FRAME as i32);
            pcm.truncate(FRAME * 2);
            pcm
        }
    }

    impl Drop for Decoder {
        fn drop(&mut self) {
            // SAFETY: nothing uses the decoder after this.
            unsafe { sys::opus_decoder_destroy(self.0) }
        }
    }

    #[test]
    fn sound_comes_back_after_the_delay() {
        let pcm = chord(SAMPLE_RATE, 200 * FRAME);
        let (mut encoder, mut decoder) = (Encoder::new().unwrap(), Decoder::new());
        let (mut decoded, mut bytes) = (Vec::new(), 0);
        for frame in pcm.chunks(2 * FRAME) {
            let packet = encoder.encode(frame).unwrap();
            // One stereo frame of 10 ms, full bandwidth or nearly.
            assert_eq!((packet[0] & 0b111, packet[0] >> 7), (0b100, 1));
            bytes += packet.len();
            decoded.extend(decoder.decode(&packet));
        }
        assert_eq!(decoded.len(), pcm.len());
        let kbps = bytes * 8 / 2000;
        assert!((110..=145).contains(&kbps), "{kbps} kbit/s");
        let snr = snr(&pcm, &decoded[DELAY as usize * 2..]);
        assert!(snr > 20.0, "{snr:.1} dB");
    }

    /// A Chromecast that got packets without sound data played nothing.
    #[test]
    fn silence_is_sent_too() {
        let mut encoder = Encoder::new().unwrap();
        for _ in 0..200 {
            let packet = encoder.encode(&[0; 2 * FRAME]).unwrap();
            assert!(packet.len() > 2, "{packet:?}");
        }
    }
}
