//! Media pipeline: the inputs (ffmpeg, the built-in encoder, a program's
//! own frames), the Matroska demuxer for ffmpeg's output, H.264 helpers,
//! the media clock and the fanout to the sinks.

#[cfg(feature = "h264")]
pub mod builtin;
pub mod clock;
#[cfg(feature = "h264")]
pub mod convert;
pub mod fanout;
#[cfg(feature = "ffmpeg")]
pub mod ffmpeg;
pub mod h264;
#[cfg(feature = "h264")]
pub mod h264enc;
pub mod input;
#[cfg(feature = "ffmpeg")]
pub mod mkv;
#[cfg(all(target_os = "linux", feature = "portal"))]
pub mod portal;
#[cfg(feature = "ffmpeg")]
pub mod rawin;
#[cfg(feature = "ffmpeg")]
pub mod screencap;
pub mod slrw;
#[cfg(feature = "ffmpeg")]
pub mod source;
