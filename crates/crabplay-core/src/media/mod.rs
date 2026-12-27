//! Media pipeline: the inputs (ffmpeg, the built-in encoder, a program's
//! own frames), the Matroska demuxer for ffmpeg's output, H.264 helpers,
//! the media clock and the fanout to the sinks.

pub mod aac;
#[cfg(feature = "h264")]
pub mod builtin;
#[cfg(feature = "ffmpeg")]
pub mod capture;
pub mod clock;
#[cfg(feature = "h264")]
pub mod convert;
#[cfg(feature = "ffmpeg")]
pub mod desktop;
pub mod fanout;
#[cfg(feature = "ffmpeg")]
pub mod ffmpeg;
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
pub mod monitor;
#[cfg(feature = "ffmpeg")]
pub mod nut;
pub mod opus;
#[cfg(test)]
pub mod oracle;
pub mod pacer;
pub mod packet;
pub mod pcm;
#[cfg(all(target_os = "linux", feature = "portal"))]
pub mod portal;
#[cfg(feature = "ffmpeg")]
pub mod remux;
#[cfg(feature = "ffmpeg")]
pub mod screencap;
#[cfg(feature = "ffmpeg")]
pub mod source;
pub mod ts;
#[cfg(all(windows, feature = "ffmpeg"))]
pub mod windows;
