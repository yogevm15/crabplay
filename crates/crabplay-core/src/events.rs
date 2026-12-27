//! What sessions report: [`Event`], and [`Events`], the per-session handle
//! they go out through.

use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::error::Error;
use crate::types::{Playback, Protocol};

/// One thing that happened in a session.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Event {
    /// A receiver changed state.
    Receiver(ReceiverEvent),
    /// Every receiver that could be connected is; the input opens next. Comes
    /// once more when a receiver does not take the picture with that protocol,
    /// but does with another.
    Connected(ConnectedEvent),
    /// The input is open and the receivers started.
    Started(Started),
    /// Once a second while a picture is sent.
    Stats(Stats),
    /// How the file plays that the receiver plays by itself: on every change,
    /// and about once a second while it moves on. Comes instead of
    /// [`Started`](Event::Started) and [`Stats`](Event::Stats).
    Playback(Playback),
    /// How far a receiver is behind that keeps seconds of the picture in its
    /// memory, as DLNA renderers do: once that is known, and whenever it
    /// changed by a second or more.
    Behind(Behind),
    /// Pairing needs the PIN the TV shows.
    PinRequired(PinRequest),
    /// Pairing succeeded and was verified.
    Paired(Paired),
    /// The session is over.
    End(EndInfo),
    /// A step that takes a while began or ended.
    Progress(Progress),
}

/// A step of a session that takes a while, in [`Progress`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Step {
    /// Looking for a receiver by its name on the network.
    Find(String),
    /// Connecting to a receiver (ends with its [`ReceiverEvent`]).
    Connect(String),
}

/// A [`Step`] began, ended or failed.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Progress {
    /// The step began.
    Begin(Step),
    /// The step is done; the detail says with what, if anything.
    Done(Step, Option<String>),
    /// The step failed (the error follows as the session's error).
    Failed(Step, String),
}

/// A receiver's state in [`ReceiverEvent`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ReceiverState {
    /// It asks its viewer whether to allow this; it goes on when somebody
    /// does.
    Asks,
    /// Connected and ready to play.
    Connected,
    /// Could not resolve, connect or start, or failed mid-stream.
    Failed,
    /// The connection broke; reconnecting.
    Lost,
    /// Back after [`Lost`](ReceiverState::Lost).
    Reconnected,
    /// Reconnecting failed.
    GaveUp,
    /// The receiver's user ended the session.
    Ended,
    /// The session stopped it.
    Stopped,
}

/// Where the frames come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Route {
    /// Encoded by ffmpeg.
    Ffmpeg,
    /// Raw frames or the test pattern through the built-in encoder.
    Builtin,
    /// The program's own H.264.
    Encoded,
}

/// Why a session ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum EndReason {
    /// The input ended (and its tail played out).
    Eof,
    /// Stopped on request.
    Stopped,
    /// Every receiver ended the session.
    ReceiversGone,
    /// The input failed.
    Error,
}

/// How one receiver ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ReceiverEnd {
    /// The session stopped it.
    Stopped,
    /// The receiver ended the session.
    Ended,
    /// It failed.
    Failed,
}

/// A receiver's state change.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ReceiverEvent {
    /// The receiver, as given or as discovered.
    pub name: String,
    /// What happened.
    pub state: ReceiverState,
    /// What went wrong (`Failed`, `Lost`, `GaveUp`).
    pub error: Option<String>,
    /// A stable code for the error, e.g. `pairing-required`.
    pub code: Option<String>,
}

impl ReceiverEvent {
    pub(crate) fn new(name: &str, state: ReceiverState, error: Option<&Error>) -> ReceiverEvent {
        ReceiverEvent {
            name: name.to_owned(),
            state,
            error: error.map(|e| e.to_string()),
            code: error.and_then(|e| e.code()).map(str::to_owned),
        }
    }
}

/// The receivers connected.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ConnectedEvent {
    /// The receivers that connected.
    pub receivers: Vec<ConnectedReceiver>,
    /// The picture they get; `None` when a receiver plays the file by itself.
    pub picture: Option<Picture>,
}

/// A receiver that connected.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ConnectedReceiver {
    /// Its name.
    pub name: String,
    /// How it is reached, also after a loss: the first of its protocols that
    /// worked.
    pub protocol: Protocol,
}

/// A picture that every receiver takes, as near as possible to the wanted one.
/// A program that encodes its own H.264 makes it like this
/// ([`Stream::picture`](crate::Stream::picture)).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Picture {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels. Some receivers take only a few sizes: the picture
    /// then needs bars where it has another shape.
    pub height: u32,
    /// Frames per second.
    pub fps: u32,
    /// A receiver decodes nothing beyond the Constrained Baseline profile.
    pub baseline: bool,
    /// The highest bitrate, if there is one.
    pub max_kbps: Option<u32>,
}

/// The video being sent.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct VideoStarted {
    /// `h264`.
    pub codec: String,
    /// Encoded width.
    pub width: u32,
    /// Encoded height.
    pub height: u32,
    /// Frames per second.
    pub fps: f64,
}

/// The audio being sent.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct AudioStarted {
    /// `pcm-s16le` (sent as ALAC), …
    pub codec: String,
    /// Samples per second.
    pub sample_rate: u32,
    /// Channels.
    pub channels: u8,
}

/// The plan once streaming started.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Started {
    /// Where the frames come from.
    pub route: Route,
    /// The video.
    pub video: VideoStarted,
    /// The audio, if any.
    pub audio: Option<AudioStarted>,
    /// The playout delay every receiver presents frames with.
    pub latency_ms: u32,
}

/// Counters of one receiver.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ReceiverStats {
    /// The receiver.
    pub name: String,
    /// Frames handed to the receiver's sink.
    pub pushed: u64,
    /// Frames the sink dropped (its writer was full).
    pub dropped: u64,
    /// Frames dropped because the receiver's queue was full.
    pub dropped_full: u64,
    /// Frames dropped while waiting for a keyframe.
    pub dropped_waiting: u64,
    /// Frames discarded after exceeding the fanout queue time budget.
    pub dropped_stale: u64,
    /// Audio discarded before the audio timeline started.
    pub audio_preroll: u64,
    /// Video frames written to the receiver's connection.
    pub video_sent: u64,
    /// Bytes of those frames on the wire.
    pub video_bytes_sent: u64,
    /// Video frames the receiver did not get, for whatever reason: a slow
    /// network, a full queue, waiting for a keyframe, reconnecting.
    pub video_dropped: u64,
}

/// Once a second while a picture is sent, or waits for its receiver.
///
/// All counters count from the start. For the current rates, keep the last
/// `Stats` and divide what was added since by the time between the two:
/// `(video_sent - last.video_sent) * 1000 / (elapsed_ms - last.elapsed_ms)`
/// is the frame rate a receiver gets now. Dividing by the whole session
/// hides a slowdown for minutes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Stats {
    /// Time since streaming started.
    pub elapsed_ms: u64,
    /// Video frames the input or encoder made, before any receiver dropped
    /// one ([`ReceiverStats::video_sent`] counts what went out).
    pub video_frames: u64,
    /// Audio frames it made.
    pub audio_frames: u64,
    /// Bytes of the video frames it made.
    pub video_bytes: u64,
    /// The picture is encoded with a lower bitrate for now, because the
    /// network does not carry the planned one (screen shares only; files keep
    /// theirs and lose frames).
    pub quality_lowered: bool,
    /// How far a file was sent as a picture; `None` for anything else, and for
    /// what has no length. While no receiver is there, the file waits where one
    /// last showed it, and this goes back to there: another session can
    /// [start](crate::Options::start_at) there, too.
    pub position: Option<Duration>,
    /// A receiver has shown what was sent before this, by its last sign of
    /// life. After a loss, a program that sends a film itself goes back to what
    /// it sent then. `None`: there was no sign yet.
    pub shown: Option<Instant>,
    /// Per receiver.
    pub receivers: Vec<ReceiverStats>,
}

/// How far a receiver is behind.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Behind {
    /// The receiver.
    pub name: String,
    /// The time from the screen here to the picture there. It may be wrong by
    /// a second.
    pub by: Duration,
}

/// Pairing needs a PIN.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PinRequest {
    /// The receiver's name.
    pub name: String,
    /// Its address (`ip:port`).
    pub address: String,
}

/// A pairing succeeded.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Paired {
    /// The receiver.
    pub name: String,
    /// Its model, if it said.
    pub model: Option<String>,
    /// The credentials file, when the storage is a directory.
    pub file: Option<String>,
}

/// A pairing was forgotten.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Unpaired {
    /// The receiver.
    pub name: String,
    /// Its pairing identifier.
    pub id: String,
}

/// How one receiver ended, with its counters.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ReceiverEndInfo {
    /// Its counters.
    pub stats: ReceiverStats,
    /// How it ended.
    pub end: ReceiverEnd,
    /// What went wrong (`Failed`).
    pub error: Option<String>,
}

/// How a session ended.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct EndInfo {
    /// Why.
    pub reason: EndReason,
    /// Per receiver (empty when the session ended before streaming).
    pub receivers: Vec<ReceiverEndInfo>,
}

impl EndInfo {
    /// An end without per-receiver details.
    pub(crate) fn new(reason: EndReason) -> EndInfo {
        EndInfo {
            reason,
            receivers: Vec::new(),
        }
    }
}

type Sink = dyn Fn(Event) + Send + Sync;

/// Where a session's events go: nowhere by default, or a function (the
/// API's queue and callback). Cloning shares the destination.
#[derive(Clone, Default)]
pub struct Events(Option<Arc<Sink>>);

impl Events {
    /// Events that go nowhere.
    pub fn none() -> Events {
        Events(None)
    }

    /// Events handed to `f`, on whatever thread emits them (so `f` must be
    /// quick).
    pub fn to(f: impl Fn(Event) + Send + Sync + 'static) -> Events {
        Events(Some(Arc::new(f)))
    }

    /// Whether anything listens (skip building events nobody reads).
    pub fn active(&self) -> bool {
        self.0.is_some()
    }

    /// Sends an event.
    pub fn emit(&self, e: Event) {
        if let Some(f) = &self.0 {
            f(e);
        }
    }

    /// A [`Progress`] event.
    pub(crate) fn progress(&self, p: Progress) {
        self.emit(Event::Progress(p));
    }

    /// A [`ReceiverEvent`].
    pub(crate) fn receiver(&self, name: &str, state: ReceiverState, error: Option<&Error>) {
        if self.active() {
            self.emit(Event::Receiver(ReceiverEvent::new(name, state, error)));
        }
    }
}

impl std::fmt::Debug for Events {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.active() {
            "Events(active)"
        } else {
            "Events(none)"
        })
    }
}
