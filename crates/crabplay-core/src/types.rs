//! Types the inputs, the fanout and the sinks share: frames, stream
//! descriptions, receiver capabilities, the encode plan and [`Sink`].

use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::error::Result;
use crate::media::item::Item;
use crate::net::serve::MediaServer;
use crate::util::ratio::Ratio;

/// Video timestamps are always in this clock rate.
pub const VIDEO_CLOCK_RATE: u32 = 90_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TrackKind {
    Video,
    Audio,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VideoCodec {
    H264,
}

/// A way to talk to a receiver; many speak several.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Protocol {
    /// Apple's.
    AirPlay,
    /// Google Cast, of Chromecasts and Android TVs.
    Cast,
    /// Of the Wi-Fi Alliance: for the screen, with or without a network.
    Miracast,
    /// UPnP media renderers.
    Dlna,
}

impl Protocol {
    pub(crate) const ALL: [Protocol; 4] = [
        Protocol::AirPlay,
        Protocol::Cast,
        Protocol::Miracast,
        Protocol::Dlna,
    ];

    /// Its short name, in ids and files: it never changes.
    pub fn as_str(self) -> &'static str {
        match self {
            Protocol::AirPlay => "airplay",
            Protocol::Cast => "cast",
            Protocol::Miracast => "miracast",
            Protocol::Dlna => "dlna",
        }
    }

    /// The one with this [short name](Self::as_str).
    pub fn from_name(name: &str) -> Option<Protocol> {
        Self::ALL.into_iter().find(|p| p.as_str() == name)
    }
}

impl fmt::Display for Protocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Protocol::AirPlay => "AirPlay",
            Protocol::Cast => "Google Cast",
            Protocol::Miracast => "Miracast",
            Protocol::Dlna => "DLNA",
        })
    }
}

/// What a session wants of a receiver it connects to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Wish {
    /// The playout delay the user asked for; `None`: what suits the receiver.
    pub latency_ms: Option<u32>,
    /// The session has sound.
    pub audio: bool,
    /// The user chose the resolution: all that the receiver decodes will do,
    /// not only what it asks for.
    pub explicit_size: bool,
    /// The receiver was lost and is connected again. It may have been switched
    /// off or taken over meanwhile, and then it stays that way: connecting
    /// fails with the code `taken`, which ends the session.
    pub again: bool,
}

/// The H.264 profiles that receivers are told apart by, the lesser first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Profile {
    /// For the simplest decoders: also with a single slice in each picture.
    ConstrainedBaseline,
    High,
}

/// A picture format of a receiver that takes only some.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mode {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

/// One encoded access unit as it leaves the demuxer.
#[derive(Debug, Clone)]
pub struct EncodedFrame {
    pub track: TrackKind,
    /// Presentation timestamp: [`VIDEO_CLOCK_RATE`] ticks for video, sample
    /// ticks (`AudioInfo::sample_rate`) for audio. Starts near zero and is
    /// monotonic per track (no B-frames, so pts == dts for video).
    pub pts: u64,
    /// Video: IDR frame. Audio: always `true`.
    pub keyframe: bool,
    /// Video: AVCC (4-byte big-endian length-prefixed NAL units, no start
    /// codes, no in-band SPS/PPS required). Audio: [`PCM_FRAME`] samples.
    pub data: Arc<[u8]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoInfo {
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    pub fps: Ratio,
    /// The `avcC` (AVCDecoderConfigurationRecord) or `hvcC` record.
    pub avcc: Vec<u8>,
}

/// Sound within a session: interleaved s16le PCM. Every sink encodes it for
/// its receiver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioInfo {
    pub sample_rate: u32,
    pub channels: u8,
}

/// Samples per channel in an audio [`EncodedFrame`]: as many as in an ALAC
/// frame of AirPlay. `media::pcm` cuts them for other codecs.
pub const PCM_FRAME: u32 = 352;

/// What a connected receiver can take. Filled in by the sink once it is
/// connected, before the input starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capabilities {
    pub max_width: u32,
    pub max_height: u32,
    pub max_fps: Ratio,
    /// The only pictures it takes; empty: any up to the maximum.
    pub modes: Vec<Mode>,
    /// The highest profile it decodes.
    pub profile: Profile,
    /// The PCM rate the sink takes without resampling; `None`: no sound.
    pub audio_rate: Option<u32>,
    pub max_bitrate_kbps: Option<u32>,
    /// The lowest playout delay for this receiver, given what the user asked
    /// for ([`Wish::latency_ms`]); `None`: any.
    pub min_latency_ms: Option<u32>,
}

/// Which encoder makes the video: one of ffmpeg's, or our own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum Encoder {
    /// Probe `ffmpeg -encoders` and pick the best available (the built-in
    /// encoder when raw input has no ffmpeg).
    #[default]
    Auto,
    /// `media::h264enc` in-process (raw frames and the test pattern).
    /// Never handed to ffmpeg.
    Builtin,
    /// ffmpeg's libx264.
    X264,
    /// ffmpeg's h264_videotoolbox (macOS).
    VideoToolbox,
    /// ffmpeg's h264_nvenc (NVIDIA).
    Nvenc,
    /// ffmpeg's h264_qsv (Intel).
    Qsv,
    /// ffmpeg's h264_amf (AMD, on Windows).
    Amf,
    /// ffmpeg's h264_vaapi (Linux).
    Vaapi,
    /// ffmpeg's h264_mf (Windows), for whatever graphics card there is.
    MediaFoundation,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg(any(feature = "ffmpeg", feature = "h264"))]
pub struct VideoPlan {
    pub codec: VideoCodec,
    pub encoder: Encoder,
    pub profile: Profile,
    pub width: u32,
    pub height: u32,
    pub fps: Ratio,
    pub bitrate_kbps: u32,
    /// Keyframe interval in frames.
    pub gop: u32,
}

/// What the encoder must produce. Built by `session.rs` from the
/// intersection of all sinks' [`Capabilities`] and the program's options.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg(any(feature = "ffmpeg", feature = "h264"))]
pub struct EncodePlan {
    pub video: VideoPlan,
    /// `None`: video only.
    pub audio: Option<AudioInfo>,
    /// Target playout delay shared by all sinks.
    pub latency_ms: u32,
    /// The session holds back what comes before its time.
    pub held_back: bool,
}

/// Result of [`Sink::push`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SinkStatus {
    /// The frame was queued or sent.
    Accepted,
    /// The frame was dropped (congestion, or waiting for a keyframe). Not an
    /// error; the fanout keeps going.
    Dropped,
    /// Dropped, too: the receiver is out of reach, but may come back.
    Away,
    /// Audio discarded before the audio timeline started.
    AudioPreroll,
    /// The receiver ended the session (user stopped mirroring on the TV).
    /// The session removes the sink.
    Finished,
}

/// Whether a receiver needs a keyframe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyframeNeed {
    None,
    /// It asked for one, but it lost nothing: the frames until then still
    /// show.
    Wanted,
    /// It did not get every frame: nothing decodes until the next keyframe.
    Required,
}

/// What became of the video frames a sink accepted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VideoProgress {
    /// How long the frame that has waited longest for the network has
    /// waited.
    pub backlog: Duration,
    /// Frames written to the receiver, and their bytes on the wire.
    pub sent: u64,
    pub bytes_sent: u64,
    /// Accepted frames that were never written.
    pub dropped: u64,
    /// The receiver misses nothing that was captured before this: it was there
    /// then, by its last sign of life. One that tells how far behind it is has
    /// shown that, too. `None`: there was no sign yet.
    pub shown: Option<Instant>,
}

/// A receiver we stream to: the AirPlay mirroring sink, the reconnecting
/// wrapper around it, and the tests' fakes.
///
/// Lifecycle: connect (returns the sink) → `capabilities()` → `start()`
/// once the input's stream info is known → `push()` for every frame →
/// `stop()`.
pub trait Sink: Send {
    /// Human-readable receiver name, for logs.
    fn name(&self) -> &str;

    /// Valid after connect.
    fn capabilities(&self) -> &Capabilities;

    /// The session's media clock, handed over by the fanout before
    /// [`Sink::start`]: the sink maps pts to instants on it instead of
    /// anchoring a clock of its own on the first frame it gets, so every
    /// receiver shares one timeline.
    fn set_clock(&mut self, clock: crate::media::clock::SessionClock);

    /// How long before its time it takes what comes from a file, to have
    /// something to play while nothing comes.
    fn ahead(&self) -> Duration {
        Duration::ZERO
    }

    /// Sets up the media streams; `audio` is `None` for video only.
    fn start(&mut self, video: &VideoInfo, audio: Option<&AudioInfo>) -> Result<()>;

    /// Hands over one frame. Must not block for long: queue internally and
    /// return [`SinkStatus::Dropped`] when full.
    fn push(&mut self, frame: &EncodedFrame) -> Result<SinkStatus>;

    /// How it stands without a frame. Asked again and again while the receiver
    /// is [`Away`](SinkStatus::Away) and nothing is pushed.
    fn poll(&mut self) -> Result<SinkStatus> {
        Ok(SinkStatus::Accepted)
    }

    /// Whether the input should make a keyframe soon, and whether the
    /// fanout can skip this sink's video until then.
    fn keyframe_need(&self) -> KeyframeNeed;

    /// Counts from the sink's first frame, also after [`Sink::stop`].
    fn video_progress(&self) -> VideoProgress;

    /// Tears the session down so the TV leaves mirroring mode. Must be safe
    /// to call more than once.
    fn stop(&mut self) -> Result<()>;
}

/// What an input yields: the video and, maybe, an audio track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamInfo {
    pub video: VideoInfo,
    pub audio: Option<AudioInfo>,
}

/// What a receiver does with the file it plays.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PlayState {
    /// It loads the file, or waits for more of it.
    #[default]
    Buffering,
    /// It plays.
    Playing,
    /// It is paused, by us or at the receiver.
    Paused,
    /// It played to its end.
    Ended,
    /// Someone stopped it there, or something else plays now.
    Taken,
}

/// How a file plays that the receiver plays by itself. It is the receiver
/// that says so, whoever paused it or moved it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Playback {
    /// What the receiver does.
    pub state: PlayState,
    /// How far it is into the file.
    pub position: Duration,
    /// How long the file is, if anybody knows.
    pub duration: Option<Duration>,
    /// [`Remote::seek`](crate::Remote::seek) works.
    pub seekable: bool,
}

/// The error code of a [`Player`] that stopped in the middle of the file: it
/// could not fetch more of it, say, and may play on once the file is loaded
/// again from there.
pub const BROKE_OFF: &str = "broke-off";

/// A receiver that fetches a file and plays it by itself.
///
/// Lifecycle: connect (returns the player) → `load()` → `status()` again and
/// again, with commands in between → `stop()`. Every call gives up soon after
/// the session is stopped.
pub trait Player: Send {
    /// Human-readable receiver name, for logs and events.
    fn name(&self) -> &str;

    /// Plays `item` from `at` on, from a URL of `server`: the file as it is,
    /// or converted. [`Unsupported`](crate::ErrorKind::Unsupported): the
    /// receiver refused every form of it, or there is none for it. With the
    /// code `blocked`: it took a URL but never [asked](MediaServer::asked) for
    /// the file, so a firewall may be in the way.
    fn load(&mut self, item: &Item, server: &MediaServer, at: Duration) -> Result<()>;

    fn set_playing(&mut self, on: bool) -> Result<()>;

    /// Goes on from `to`, playing or paused as before. A converted file is
    /// loaded again from there.
    fn seek(&mut self, to: Duration) -> Result<()>;

    /// Waits up to `wait` for news, then says how it stands. The position is
    /// one in the file, also when a converted one began later;
    /// [`PlayState::Buffering`] is for waits that a viewer would notice. Fails
    /// with the code [`BROKE_OFF`] when the file is over before its end, but
    /// nobody ended it.
    fn status(&mut self, wait: Duration) -> Result<Playback>;

    /// Connects again after a loss; `Ok` once the receiver answers. It goes on
    /// playing meanwhile.
    fn reconnect(&mut self) -> Result<()>;

    /// Ends the playback, unless something else plays there by now. Must be
    /// safe to call more than once.
    fn stop(&mut self) -> Result<()>;
}
