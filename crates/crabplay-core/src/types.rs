//! Types the inputs, the fanout and the sinks share: frames, stream
//! descriptions, receiver capabilities, the encode plan and [`Sink`].

use std::sync::Arc;
use std::time::Duration;

use crate::error::Result;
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AudioCodec {
    /// Apple Lossless.
    Alac,
    /// Signed 16-bit little-endian interleaved PCM.
    PcmS16le,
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
    /// codes, no in-band SPS/PPS required). Audio: one raw codec frame.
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioInfo {
    pub codec: AudioCodec,
    pub sample_rate: u32,
    pub channels: u8,
    /// Samples per channel per frame (352 for AirPlay ALAC).
    pub frame_samples: u32,
    /// Codec configuration (the ALAC magic cookie); empty if the codec has
    /// none.
    pub config: Vec<u8>,
}

/// An audio format a receiver accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AudioFormat {
    pub codec: AudioCodec,
    pub sample_rate: u32,
    pub channels: u8,
}

/// What a connected receiver can take. Filled in by the sink once it is
/// connected, before the input starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capabilities {
    pub max_width: u32,
    pub max_height: u32,
    pub max_fps: Ratio,
    /// Preferred first.
    pub video_codecs: Vec<VideoCodec>,
    /// Preferred first. Empty means the receiver takes no audio.
    pub audio_formats: Vec<AudioFormat>,
    pub max_bitrate_kbps: Option<u32>,
    /// The lowest playout delay the receiver accepts, if it says.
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
    pub width: u32,
    pub height: u32,
    pub fps: Ratio,
    pub bitrate_kbps: u32,
    /// Keyframe interval in frames.
    pub gop: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg(any(feature = "ffmpeg", feature = "h264"))]
pub struct AudioPlan {
    pub codec: AudioCodec,
    pub sample_rate: u32,
    pub channels: u8,
    pub frame_samples: u32,
    pub bitrate_kbps: Option<u32>,
}

/// What the encoder must produce. Built by `session.rs` from the
/// intersection of all sinks' [`Capabilities`] and the program's options.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg(any(feature = "ffmpeg", feature = "h264"))]
pub struct EncodePlan {
    pub video: VideoPlan,
    /// `None`: video only.
    pub audio: Option<AudioPlan>,
    /// Target playout delay shared by all sinks.
    pub latency_ms: u32,
}

/// Result of [`Sink::push`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SinkStatus {
    /// The frame was queued or sent.
    Accepted,
    /// The frame was dropped (congestion, or waiting for a keyframe). Not an
    /// error; the fanout keeps going.
    Dropped,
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

    /// Sets up the media streams; `audio` is `None` for video only.
    fn start(&mut self, video: &VideoInfo, audio: Option<&AudioInfo>) -> Result<()>;

    /// Hands over one frame. Must not block for long: queue internally and
    /// return [`SinkStatus::Dropped`] when full.
    fn push(&mut self, frame: &EncodedFrame) -> Result<SinkStatus>;

    /// Whether the input should make a keyframe soon, and whether the
    /// fanout can skip this sink's video until then.
    fn keyframe_need(&self) -> KeyframeNeed;

    /// Counts from the sink's first frame, also after [`Sink::stop`].
    fn video_progress(&self) -> VideoProgress;

    /// Tears the session down so the TV leaves mirroring mode. Must be safe
    /// to call more than once.
    fn stop(&mut self) -> Result<()>;
}

impl Capabilities {
    /// Whether this receiver accepts a given audio format.
    pub fn accepts_audio(&self, fmt: &AudioFormat) -> bool {
        self.audio_formats.contains(fmt)
    }
}

/// What an input yields: the video and, maybe, an audio track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamInfo {
    pub video: VideoInfo,
    pub audio: Option<AudioInfo>,
}
