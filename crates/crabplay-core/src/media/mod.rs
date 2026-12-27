//! Media pipeline: the inputs (ffmpeg, the built-in encoder, a program's
//! own frames), the Matroska demuxer for ffmpeg's output, H.264 helpers,
//! the media clock and the fanout to the sinks.

// Until a sink uses it, too.
#[cfg_attr(not(any(test, feature = "ffmpeg")), expect(dead_code))]
pub mod aac;
#[cfg(feature = "h264")]
pub mod builtin;
#[cfg(feature = "ffmpeg")]
pub mod capture;
pub mod clock;
#[cfg(feature = "h264")]
pub mod convert;
pub mod fanout;
#[cfg(feature = "ffmpeg")]
pub mod ffmpeg;
// Only files that ffmpeg converts need it so far.
#[cfg_attr(not(feature = "ffmpeg"), expect(dead_code))]
pub mod fmp4;
pub mod h264;
#[cfg(feature = "h264")]
pub mod h264enc;
pub mod input;
pub mod item;
#[cfg(feature = "ffmpeg")]
pub mod live;
#[cfg(feature = "ffmpeg")]
pub mod mkv;
#[cfg(feature = "ffmpeg")]
pub mod nut;
// Until a sink uses it.
#[cfg_attr(not(test), expect(dead_code))]
pub mod opus;
#[cfg(test)]
pub mod oracle;
pub mod pacer;
pub mod packet;
pub mod pcm;
#[cfg(all(target_os = "linux", feature = "portal"))]
pub mod portal;
#[cfg(feature = "ffmpeg")]
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "MPEG-TS is for DLNA, which is not there yet")
)]
pub mod remux;
#[cfg(feature = "ffmpeg")]
pub mod screencap;
#[cfg(feature = "ffmpeg")]
pub mod source;
// Until a sink uses it.
#[cfg_attr(not(test), expect(dead_code))]
pub mod ts;
#[cfg(all(windows, feature = "ffmpeg"))]
pub mod windows;
