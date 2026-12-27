//! What a session is asked to do, as the API ([`crate::Options`]) builds
//! it: the input, the receivers and the encode the program wants.

use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

#[cfg(feature = "ffmpeg")]
use crate::error::{Error, Result};
use crate::net::target::Wanted;
use crate::session::Remote;
use crate::types::{Encoder, Protocol};
use crate::util::ratio::Ratio;

/// Where the media comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputSpec {
    /// A file path or URL given to ffmpeg's `-i`.
    Path(OsString),
    /// Audio with a generated title card.
    Audio(OsString),
    /// The program's own frames: the session's
    /// [`Frames`](crate::session::Frames).
    Frames,
    /// A user's own ffmpeg input arguments.
    FfmpegArgs(Vec<OsString>),
    /// The built-in test pattern.
    TestPattern,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Size {
    pub width: u32,
    pub height: u32,
}

/// The program's raw video: `WxH@FPS` in a pixel format (an ffmpeg name,
/// or `h264` for frames it encoded itself).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawVideoSpec {
    pub size: Size,
    pub fps: Ratio,
    pub pix_fmt: String,
}

/// The [`RawVideoSpec::pix_fmt`] of H.264 the program encoded itself.
pub const H264_PIX_FMT: &str = "h264";

#[cfg(feature = "ffmpeg")]
impl RawVideoSpec {
    /// Bytes of one packed raw frame.
    pub fn frame_size(&self) -> Result<usize> {
        let pixels = self.size.width as usize * self.size.height as usize;
        match self.pix_fmt.as_str() {
            "bgr0" | "bgra" | "rgb0" | "rgba" => Ok(pixels * 4),
            "bgr24" | "rgb24" => Ok(pixels * 3),
            "nv12" => Ok(pixels * 3 / 2),
            f => Err(Error::unsupported(format!("live {f} frames"))),
        }
    }
}

/// The program's raw audio: interleaved s16le PCM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawAudioSpec {
    pub sample_rate: u32,
    pub channels: u8,
}

/// One session: the input, where it goes, and how it is encoded.
#[derive(Debug, Clone)]
pub struct PlayOptions {
    pub to: Vec<Wanted>,
    /// The only one to use; `None`: whatever works best.
    pub protocol: Option<Protocol>,
    /// How long a lost receiver is reconnected (zero: never).
    pub reconnect: Duration,
    /// 5 to 2000; `None`: what suits the receivers.
    pub latency_ms: Option<u32>,
    pub size: Option<Size>,
    pub fps: Option<Ratio>,
    pub bitrate_kbps: Option<u32>,
    pub encoder: Encoder,
    pub no_audio: bool,
    /// Where a file starts, if it is that long.
    pub start_at: Duration,
    /// Starts a file over at its end, from its beginning.
    pub looped: bool,
    /// For a file that the receiver plays by itself.
    pub remote: Remote,
    /// `None` means: decide from the input (files yes, live no).
    #[cfg(feature = "ffmpeg")]
    pub realtime: Option<bool>,
    pub raw_video: Option<RawVideoSpec>,
    pub raw_audio: Option<RawAudioSpec>,
    pub ffmpeg: Option<PathBuf>,
    pub input: InputSpec,
    /// Threads of the built-in encoder (0: automatic).
    pub threads: usize,
}

/// One session with a receiver that plays a file by itself.
#[derive(Debug, Clone)]
pub struct FileOptions {
    /// The only one to use; `None`: whatever works best.
    pub protocol: Option<Protocol>,
    /// How long a lost receiver is reconnected (zero: never).
    pub reconnect: Duration,
    /// Where the file starts, if it is that long.
    pub start_at: Duration,
    /// Starts it over at its end, from its beginning.
    pub looped: bool,
    pub remote: Remote,
}

/// What a screen share captures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScreenTarget {
    /// Screen N (1 is the main screen).
    Display(u32),
    /// A window by a part of its title (X11 and Windows).
    Window(String),
    /// The window with this ID (an X11 ID, an `HWND`).
    WindowId(u64),
    /// The user chooses (the desktop's picker).
    Pick,
}
