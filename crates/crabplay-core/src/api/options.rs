//! [`Options`]: the settings of a session, one builder for every call.

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::Stopper;
use crate::ctx::Ctx;
use crate::error::{Error, Result};
use crate::events::{Event, PinRequest};
use crate::net::direct::{Direct, DirectLink};
use crate::net::discover::DeviceInfo;
use crate::net::target::Wanted;
use crate::opts::{FileOptions, InputSpec, PlayOptions, RawAudioSpec, RawVideoSpec, Size};
use crate::session::Remote;
use crate::storage::Storage;
use crate::types::{Encoder, Protocol};
use crate::util::ratio::Ratio;

/// How long a receiver that dropped out is reconnected by default.
const DEFAULT_RECONNECT: Duration = Duration::from_secs(120);

/// The pixel layout of raw frames given to a [`Stream`](crate::Stream).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PixelFormat {
    /// 4 bytes per pixel: R, G, B, A (A ignored).
    Rgba,
    /// 4 bytes per pixel: B, G, R, A (A ignored).
    Bgra,
    /// 4 bytes per pixel: R, G, B, unused.
    Rgb0,
    /// 4 bytes per pixel: B, G, R, unused: a little-endian `u32`
    /// `0x00RRGGBB` (softbuffer, minifb).
    Bgr0,
    /// 3 bytes per pixel: R, G, B.
    Rgb24,
    /// 3 bytes per pixel: B, G, R.
    Bgr24,
    /// Planar Y, then interleaved U/V at half resolution (two planes).
    Nv12,
    /// Planar Y, U, V, the chroma planes at half resolution (three planes).
    Yuv420p,
}

impl PixelFormat {
    /// The format's ffmpeg name.
    pub fn as_str(self) -> &'static str {
        match self {
            PixelFormat::Rgba => "rgba",
            PixelFormat::Bgra => "bgra",
            PixelFormat::Rgb0 => "rgb0",
            PixelFormat::Bgr0 => "bgr0",
            PixelFormat::Rgb24 => "rgb24",
            PixelFormat::Bgr24 => "bgr24",
            PixelFormat::Nv12 => "nv12",
            PixelFormat::Yuv420p => "yuv420p",
        }
    }

    /// Bytes per pixel of the first plane.
    pub(crate) fn bytes_per_pixel(self) -> usize {
        match self {
            PixelFormat::Rgba | PixelFormat::Bgra | PixelFormat::Rgb0 | PixelFormat::Bgr0 => 4,
            PixelFormat::Rgb24 | PixelFormat::Bgr24 => 3,
            PixelFormat::Nv12 | PixelFormat::Yuv420p => 1,
        }
    }

    /// The planes: (bytes per row per pixel column numerator, row count)
    /// as fractions of the frame size, for packing.
    pub(crate) fn planes(self, width: usize, height: usize) -> Vec<(usize, usize)> {
        let (cw, ch) = (width.div_ceil(2), height.div_ceil(2));
        match self {
            PixelFormat::Nv12 => vec![(width, height), (cw * 2, ch)],
            PixelFormat::Yuv420p => vec![(width, height), (cw, ch), (cw, ch)],
            f => vec![(width * f.bytes_per_pixel(), height)],
        }
    }

    /// Bytes of one packed frame.
    pub fn frame_size(self, width: u32, height: u32) -> usize {
        self.planes(width as usize, height as usize)
            .iter()
            .map(|(row, rows)| row * rows)
            .sum()
    }
}

/// What [`play`](crate::play) streams.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Input {
    /// A local file, anything ffmpeg plays (`ffmpeg`).
    Path(PathBuf),
    /// A URL ffmpeg opens (`ffmpeg`).
    Url(String),
    /// ffmpeg input arguments, e.g. a capture device (`ffmpeg`).
    Ffmpeg(Vec<OsString>),
}

impl Input {
    /// A local file.
    pub fn path(p: impl Into<PathBuf>) -> Input {
        Input::Path(p.into())
    }

    /// A URL (http, rtsp, …) for ffmpeg.
    pub fn url(u: impl Into<String>) -> Input {
        Input::Url(u.into())
    }

    /// ffmpeg input arguments (`["-f", "avfoundation", "-i", "1:0"]`).
    pub fn ffmpeg<I, S>(args: I) -> Input
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        Input::Ffmpeg(args.into_iter().map(Into::into).collect())
    }

    pub(crate) fn spec(&self) -> InputSpec {
        match self {
            Input::Path(p) => InputSpec::Path(p.clone().into_os_string()),
            Input::Url(u) => InputSpec::Path(u.into()),
            Input::Ffmpeg(a) => InputSpec::FfmpegArgs(a.clone()),
        }
    }
}

/// Raw frames in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct VideoSpec {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// `None`: the program's own H.264.
    pub format: Option<PixelFormat>,
}

type PinFn = dyn FnMut(&PinRequest) -> Option<String> + Send;
type EventFn = dyn FnMut(&Event) + Send;

/// The settings of a session: receivers, the stream's shape, storage and
/// callbacks. Settings a call does not use are ignored. Cloning shares
/// the callbacks.
///
/// ```no_run
/// use crabplay_core::{Options, PixelFormat};
/// let options = Options::new()
///     .to("Living Room")
///     .video(1280, 720, 60, PixelFormat::Rgba)
///     .audio(48_000, 2);
/// ```
#[derive(Clone)]
#[non_exhaustive]
pub struct Options {
    pub(crate) to: Vec<Wanted>,
    pub(crate) protocol: Option<Protocol>,
    pub(crate) video: Option<VideoSpec>,
    pub(crate) audio: Option<(u32, u8)>,
    pub(crate) size: Option<(u32, u32)>,
    pub(crate) fps: Option<u32>,
    pub(crate) bitrate_kbps: Option<u32>,
    pub(crate) latency: Option<Duration>,
    pub(crate) reconnect: Duration,
    pub(crate) encoder: Encoder,
    pub(crate) encoder_threads: usize,
    pub(crate) ffmpeg: Option<PathBuf>,
    pub(crate) no_audio: bool,
    pub(crate) start_at: Duration,
    pub(crate) looped: bool,
    pub(crate) realtime: Option<bool>,
    pub(crate) storage: Option<Storage>,
    pub(crate) on_pin: Option<Arc<Mutex<PinFn>>>,
    pub(crate) on_event: Option<Arc<Mutex<EventFn>>>,
    pub(crate) stopper: Option<Stopper>,
    pub(crate) remote: Remote,
    pub(crate) direct: Option<Direct>,
}

impl std::fmt::Debug for Options {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Options")
            .field(
                "to",
                &self.to.iter().map(Wanted::to_string).collect::<Vec<_>>(),
            )
            .field("video", &self.video)
            .field("audio", &self.audio)
            .field("size", &self.size)
            .field("fps", &self.fps)
            .field("bitrate_kbps", &self.bitrate_kbps)
            .field("latency", &self.latency)
            .field("storage", &self.storage)
            .finish_non_exhaustive()
    }
}

impl Default for Options {
    fn default() -> Options {
        Options::new()
    }
}

impl Options {
    /// No receivers yet, defaults everywhere.
    pub fn new() -> Options {
        Options {
            to: Vec::new(),
            protocol: None,
            video: None,
            audio: None,
            size: None,
            fps: None,
            bitrate_kbps: None,
            latency: None,
            reconnect: DEFAULT_RECONNECT,
            encoder: Encoder::Auto,
            encoder_threads: 0,
            ffmpeg: None,
            no_audio: false,
            start_at: Duration::ZERO,
            looped: false,
            realtime: None,
            storage: None,
            on_pin: None,
            on_event: None,
            stopper: None,
            remote: Remote::new(),
            direct: None,
        }
    }

    /// A receiver (repeatable: several receivers play on one timeline): a
    /// name from [`discover`](crate::discover) or a unique part of one
    /// (`"Living Room"`, `"living"`), an [id](DeviceInfo::id), or an address
    /// (`"192.168.1.20"`). An address with a port is not asked what it
    /// speaks: that is Google Cast at 8009, Miracast at 7250, and AirPlay at
    /// any other, unless [`protocol`](Self::protocol) says it.
    pub fn to(mut self, target: impl Into<String>) -> Self {
        self.to.push(Wanted::Name(target.into()));
        self
    }

    /// A receiver from [`discover`](crate::discover) (repeatable). It is
    /// reached where discovery found it, and only looked up again if it
    /// does not answer there.
    pub fn to_device(mut self, device: &DeviceInfo) -> Self {
        self.to
            .push(Wanted::Device(Box::new(device.receiver.clone())));
        self
    }

    /// Uses this protocol and no other. Without it, one that the user
    /// [chose](crate::choose_protocol) is used; else what suits the receiver
    /// best, and the next when that does not work.
    pub fn protocol(mut self, protocol: Protocol) -> Self {
        self.protocol = Some(protocol);
        self
    }

    /// Raw frames of this size, rate and layout
    /// ([`Stream::write_video`](crate::Stream::write_video)).
    pub fn video(mut self, width: u32, height: u32, fps: u32, format: PixelFormat) -> Self {
        self.video = Some(VideoSpec {
            width,
            height,
            fps,
            format: Some(format),
        });
        self
    }

    /// The program's own H.264 ([`Stream::write_h264`](crate::Stream::write_h264)),
    /// at best of this size and rate:
    /// [`Stream::picture`](crate::Stream::picture) says what the receivers take.
    pub fn h264(mut self, width: u32, height: u32, fps: u32) -> Self {
        self.video = Some(VideoSpec {
            width,
            height,
            fps,
            format: None,
        });
        self
    }

    /// Interleaved PCM at this rate and channel count
    /// ([`Stream::write_audio`](crate::Stream::write_audio)).
    pub fn audio(mut self, sample_rate: u32, channels: u8) -> Self {
        self.audio = Some((sample_rate, channels));
        self
    }

    /// The largest picture sent (default: the input's, at most 1920x1080);
    /// the receivers' limits still apply. An explicit size may go up to a
    /// receiver's decoder maximum, past its nominal screen size. Receivers
    /// that play files by themselves do so only within this size, frame rate
    /// and bitrate; a larger file is sent as a picture.
    pub fn size(mut self, width: u32, height: u32) -> Self {
        self.size = Some((width, height));
        self
    }

    /// The output frame rate (default: the input's, at most 60; 60 for
    /// screen sharing on Wayland, 30 elsewhere); the receivers' limits
    /// still apply.
    pub fn fps(mut self, fps: u32) -> Self {
        self.fps = Some(fps);
        self
    }

    /// The video bitrate (default: from the size and rate).
    pub fn bitrate_kbps(mut self, kbps: u32) -> Self {
        self.bitrate_kbps = Some(kbps);
        self
    }

    /// The playout delay every receiver presents frames with (5–2000 ms;
    /// default: the receivers' automatic leads).
    pub fn latency(mut self, latency: Duration) -> Self {
        self.latency = Some(latency);
        self
    }

    /// How long a receiver whose connection was lost is reconnected
    /// (default 120 s; zero: never). A file that is sent as a picture waits
    /// meanwhile, unless another receiver is still there or it has no length;
    /// everything else goes on.
    pub fn reconnect(mut self, window: Duration) -> Self {
        self.reconnect = window;
        self
    }

    /// Threads of the built-in encoder (0, the default: one per core, up
    /// to its slice limit).
    pub fn encoder_threads(mut self, threads: usize) -> Self {
        self.encoder_threads = threads;
        self
    }

    /// Which encoder makes the video (default: the best ffmpeg has, the
    /// built-in one for raw frames without ffmpeg).
    pub fn encoder(mut self, encoder: Encoder) -> Self {
        self.encoder = encoder;
        self
    }

    /// The ffmpeg to use (default: `$CRABPLAY_FFMPEG`, next to the
    /// program, or `PATH`).
    pub fn ffmpeg_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.ffmpeg = Some(path.into());
        self
    }

    /// Video only.
    pub fn no_audio(mut self) -> Self {
        self.no_audio = true;
        self
    }

    /// Starts a file at this place, whether the receiver plays it by itself or
    /// is sent a picture of it; [`Playback::position`](crate::Playback::position)
    /// and [`Stats::position`](crate::Stats::position) say how far one got. A
    /// file that has nothing left there starts at its beginning, and so does
    /// what has no length, like a live stream.
    pub fn start_at(mut self, position: Duration) -> Self {
        self.start_at = position;
        self
    }

    /// Starts a file over at its end, from its beginning.
    pub fn looped(mut self, looped: bool) -> Self {
        self.looped = looped;
        self
    }

    /// Paces a file at its timestamps (default for files) or reads it as
    /// fast as it comes (default for live inputs).
    pub fn realtime(mut self, realtime: bool) -> Self {
        self.realtime = Some(realtime);
        self
    }

    /// Where pairings and choices are kept (default: [`Storage::default`]).
    pub fn storage(mut self, storage: Storage) -> Self {
        self.storage = Some(storage);
        self
    }

    /// Pairs a receiver that needs it when a session starts: `f` gets the
    /// request and returns the PIN the TV shows (`None`: give up).
    pub fn on_pin(mut self, f: impl FnMut(&PinRequest) -> Option<String> + Send + 'static) -> Self {
        self.on_pin = Some(Arc::new(Mutex::new(f)));
        self
    }

    /// Calls `f` for every event, on a thread of the session's own (so a
    /// slow callback never stalls the media threads).
    pub fn on_event(mut self, f: impl FnMut(&Event) + Send + 'static) -> Self {
        self.on_event = Some(Arc::new(Mutex::new(f)));
        self
    }

    /// Stops the session with `stopper` from the start: while it finds,
    /// pairs and connects the receivers too (starting it then fails with the
    /// code `stopped`). Use a new one for each session.
    pub fn stopper(mut self, stopper: Stopper) -> Self {
        self.stopper = Some(stopper);
        self
    }

    /// Pauses and moves a file that the receiver plays by itself
    /// ([`Event::Playback`] tells that it does). Use a new one for each
    /// session.
    pub fn remote(mut self, remote: Remote) -> Self {
        self.remote = remote;
        self
    }

    /// Lets the session join Miracast receivers by Wi-Fi Direct, which is the
    /// only way to those from [`Discovery::set_direct`](crate::Discovery::set_direct).
    pub fn direct(mut self, link: impl DirectLink + 'static) -> Self {
        self.direct = Some(Direct::new(link));
        self
    }

    // -----------------------------------------------------------------
    // To the internal options

    pub(crate) fn ctx(&self) -> Ctx {
        let mut ctx = Ctx::new(self.storage.clone().unwrap_or_default());
        if let Some(s) = &self.stopper {
            ctx.stop = s.0.clone();
        }
        ctx.direct = self.direct.clone();
        ctx
    }

    /// Refuses settings no session can run with.
    pub(crate) fn check(&self) -> Result<()> {
        if self.fps == Some(0) {
            return Err(Error::usage("the frame rate must be positive"));
        }
        if self.size.is_some_and(|(w, h)| w == 0 || h == 0) {
            return Err(Error::usage("the picture size must be positive"));
        }
        Ok(())
    }

    pub(crate) fn file_options(&self) -> FileOptions {
        FileOptions {
            protocol: self.protocol,
            reconnect: self.reconnect,
            start_at: self.start_at,
            looped: self.looped,
            remote: self.remote.clone(),
        }
    }

    pub(crate) fn play_options(&self, input: InputSpec) -> PlayOptions {
        let (raw_video, raw_audio) = match input {
            InputSpec::Frames => (
                self.video.map(|v| RawVideoSpec {
                    size: Size {
                        width: v.width,
                        height: v.height,
                    },
                    fps: Ratio::integer(v.fps.max(1)),
                    pix_fmt: v
                        .format
                        .map_or(crate::opts::H264_PIX_FMT, PixelFormat::as_str)
                        .to_owned(),
                }),
                self.audio.map(|(sample_rate, channels)| RawAudioSpec {
                    sample_rate,
                    channels,
                }),
            ),
            _ => (None, None),
        };
        PlayOptions {
            to: self.to.clone(),
            protocol: self.protocol,
            reconnect: self.reconnect,
            latency_ms: self.latency.map(|l| l.as_millis().clamp(5, 2000) as u32),
            size: self.size.map(|(width, height)| Size { width, height }),
            fps: self.fps.map(Ratio::integer),
            bitrate_kbps: self.bitrate_kbps,
            encoder: self.encoder,
            no_audio: self.no_audio || (input == InputSpec::Frames && self.audio.is_none()),
            start_at: self.start_at,
            looped: self.looped,
            remote: self.remote.clone(),
            #[cfg(feature = "ffmpeg")]
            realtime: self.realtime,
            raw_video,
            raw_audio,
            ffmpeg: self.ffmpeg.clone(),
            input,
            threads: self.encoder_threads,
        }
    }
}
