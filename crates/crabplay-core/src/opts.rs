//! What a session is asked to do, as the API ([`crate::Options`]) builds
//! it: the input, the receivers and the encode the program wants.

use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

use crate::types::Encoder;
use crate::util::ratio::Ratio;

/// Where the media comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputSpec {
    /// A file path or URL given to ffmpeg's `-i`.
    Path(OsString),
    /// Audio with a generated title card.
    Audio(OsString),
    /// The program's own frames, as SLRW on the session's [`GameIo`]
    /// (`crate::session::GameIo`).
    Stdin,
    /// Raw ffmpeg input arguments (screen capture, custom inputs).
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

/// The program's raw audio: interleaved PCM at a rate and channel count
/// (`sample_fmt` is an ffmpeg name, always `s16le` today).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawAudioSpec {
    pub sample_rate: u32,
    pub channels: u8,
    pub sample_fmt: String,
}

impl RawAudioSpec {
    /// Interleaved s16le PCM.
    pub fn s16le(sample_rate: u32, channels: u8) -> RawAudioSpec {
        RawAudioSpec {
            sample_rate,
            channels,
            sample_fmt: "s16le".into(),
        }
    }
}

/// One session: the input, where it goes, and how it is encoded.
#[derive(Debug, Clone)]
pub struct PlayOptions {
    /// Receivers by name (or part of it) or address.
    pub to: Vec<String>,
    /// How long a lost receiver is reconnected (zero: never).
    pub reconnect: Duration,
    pub latency_ms: Option<u32>,
    pub size: Option<Size>,
    pub fps: Option<Ratio>,
    pub bitrate_kbps: Option<u32>,
    pub encoder: Encoder,
    pub no_audio: bool,
    #[cfg(feature = "ffmpeg")]
    pub looped: bool,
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

/// What a screen share captures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScreenTarget {
    /// Screen N (1 is the main screen).
    Display(u32),
    /// A window by a part of its title (X11 and Windows).
    Window(String),
    /// The user chooses (the desktop's picker).
    Pick,
}
