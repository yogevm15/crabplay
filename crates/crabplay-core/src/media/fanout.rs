//! Fanout: one encode to many sinks.
//!
//! Each sink gets a bounded queue and its own thread, so a slow receiver
//! never stalls the input or the other receivers. Policy per sink:
//!
//! - A sink starts in "waiting for keyframe" state; video is dropped until
//!   the next keyframe.
//! - When the queue is full, the new frame is dropped; if it was video, the
//!   sink waits for the next keyframe again (later frames would reference
//!   the dropped one).
//! - When the sink lost a frame ([`KeyframeNeed::Required`]), queued and
//!   new non-key video is dropped until the next keyframe.
//! - [`SinkStatus::Finished`] or an error removes the sink; the others go on.
//! - One whose receiver is [`Away`](SinkStatus::Away) is asked how it stands
//!   also while nothing is queued: a file waits for it.
//!
//! Timing: the fanout owns the session's [`MediaClock`] and hands it to
//! every sink ([`Sink::set_clock`]) before `start()`.
//! Each frame is scheduled on it as it leaves the input
//! ([`MediaClock::schedule`]: anchored on the first frame, re-anchored
//! after a stall or a jump), before any per-sink queueing, so every
//! receiver gets the same capture instant for the same frame.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::error::{Error, Result};
use crate::events::{Events, ReceiverState};
use crate::media::clock::{MediaClock, SessionClock, Tolerance};
use crate::types::{
    EncodedFrame, KeyframeNeed, Sink, SinkStatus, StreamInfo, TrackKind, VideoProgress,
    VIDEO_CLOCK_RATE,
};
use crate::util::stop::Stop;

/// How long before its time any sink gets a frame of a file. Some receivers play
/// sound as soon as it comes, whatever its time.
const EARLY: Duration = Duration::from_millis(20);
/// How often a sink is asked whether its receiver is back.
const ASK_AGAIN: Duration = Duration::from_millis(50);

#[derive(Debug, Clone)]
pub struct FanoutConfig {
    /// Frames queued per sink (video and audio together).
    pub max_frames: usize,
    /// Bytes queued per sink.
    pub max_bytes: usize,
    /// Time a frame can wait behind a slow sink.
    pub max_age: Duration,
    /// The frames are of a file, and may come long before their time. No sink
    /// gets them more than [`EARLY`] before that, unless it
    /// [wants to](Sink::ahead).
    pub file: bool,
    /// Where receiver state changes go.
    pub events: Events,
    /// Whether the session goes on in another way when a sink does not start with
    /// this error: then it is not told.
    pub goes_on: fn(&Error) -> bool,
    /// The instant of media time 0, when the input knows it; else the
    /// first frame sets it.
    pub epoch: Option<Instant>,
}

impl Default for FanoutConfig {
    fn default() -> FanoutConfig {
        // About half a second of 60 fps video and sound.
        FanoutConfig {
            max_frames: 96,
            max_age: Duration::from_millis(300),
            max_bytes: 16 << 20,
            file: false,
            events: Events::none(),
            goes_on: |_| false,
            epoch: None,
        }
    }
}

/// Per-sink counters.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SinkStats {
    /// Frames handed to `Sink::push`.
    pub pushed: u64,
    /// `push` returned `Dropped`.
    pub sink_dropped: u64,
    /// Dropped because the queue was full.
    pub dropped_full: u64,
    /// Video dropped while waiting for a keyframe.
    pub dropped_waiting: u64,
    /// Frames discarded after exceeding the fanout queue time budget.
    pub dropped_stale: u64,
    /// Audio discarded before the audio timeline started.
    pub audio_preroll: u64,
    /// Video frames written to the receiver, and their bytes.
    pub video_sent: u64,
    pub video_bytes_sent: u64,
    /// Video frames lost anywhere on the way.
    pub video_dropped: u64,
}

/// How a sink ended.
#[derive(Debug)]
pub enum SinkEnd {
    /// Ran until the fanout closed and `stop()` succeeded.
    Stopped,
    /// The receiver ended the session.
    Finished,
    /// `start`, `push` or `stop` failed.
    Failed(Error),
}

/// A queued frame with the instant the session scheduled it at.
struct Queued {
    /// Since when the sink could have it, or from when on it can.
    since: Instant,
    frame: EncodedFrame,
    /// `(rate, instant)`; `None` for audio without an audio track.
    at: Option<(u32, Instant)>,
}

struct State {
    queue: VecDeque<Queued>,
    bytes: usize,
    /// Drop non-key video until a keyframe is queued.
    waiting_for_key: bool,
    /// No more frames will come.
    closed: bool,
    /// Discard the queue instead of draining it on close.
    abort: bool,
    /// The sink thread is gone; drop everything.
    dead: bool,
    /// `start()` returned (successfully or not).
    started: bool,
    /// It did with an error that is not told ([`FanoutConfig::goes_on`]).
    refused: bool,
    /// The receiver is out of reach.
    away: bool,
    /// [`Sink::ahead`].
    ahead: Duration,
    /// The sink wanted or needed a keyframe when last asked (before
    /// pushing a video frame).
    sink_wants_key: bool,
    /// The sink's `video_progress()` when last polled (after a push).
    progress: VideoProgress,
    /// The fanout's part; [`Fanout::stats`] adds the sink's.
    stats: SinkStats,
}

struct Shared {
    max_age: Duration,
    goes_on: fn(&Error) -> bool,
    state: Mutex<State>,
    cond: Condvar,
}

/// What a sink's thread does next.
enum Next {
    Push(Queued),
    /// Ask whether the receiver is back.
    Ask,
    End,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn next(&self) -> Next {
        let mut st = self.lock();
        let mut asks = false;
        loop {
            if st.closed && (st.abort || st.queue.is_empty()) {
                return Next::End;
            }
            let early = match st.queue.front() {
                // It goes on somewhere else once the receiver is back.
                Some(q) if !st.away => q.since.saturating_duration_since(Instant::now()),
                _ => Duration::ZERO,
            };
            if !early.is_zero() {
                let waited = self.cond.wait_timeout(st, early);
                st = waited.unwrap_or_else(|e| e.into_inner()).0;
                continue;
            }
            if let Some(q) = st.queue.pop_front() {
                st.bytes -= q.frame.data.len();
                return Next::Push(q);
            }
            if asks {
                return Next::Ask;
            }
            if st.away {
                let waited = self.cond.wait_timeout(st, ASK_AGAIN);
                let (guard, time) = waited.unwrap_or_else(|e| e.into_inner());
                (st, asks) = (guard, time.timed_out());
            } else {
                st = self.cond.wait(st).unwrap_or_else(|e| e.into_inner());
            }
        }
    }
}

struct Handle {
    name: String,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<SinkEnd>>,
}

pub struct Fanout {
    sinks: Vec<Handle>,
    config: FanoutConfig,
    clock: Arc<MediaClock>,
    /// The audio sample rate (for scheduling audio on the clock).
    audio_rate: Option<u32>,
}

impl Fanout {
    /// Starts one thread per sink; each calls `start()` with the stream
    /// info, then pushes frames.
    pub fn new(
        sinks: Vec<Box<dyn Sink>>,
        info: &StreamInfo,
        config: FanoutConfig,
    ) -> Result<Fanout> {
        let clock = Arc::new(config.epoch.map_or_else(MediaClock::new, MediaClock::fixed));
        let mut fanout = Fanout {
            sinks: Vec::with_capacity(sinks.len()),
            config,
            clock: clock.clone(),
            audio_rate: info.audio.as_ref().map(|a| a.sample_rate.max(1)),
        };
        for mut sink in sinks {
            let view = SessionClock::new(clock.clone());
            sink.set_clock(view.clone());
            let name = sink.name().to_owned();
            let shared = Arc::new(Shared {
                max_age: fanout.config.max_age,
                goes_on: fanout.config.goes_on,
                state: Mutex::new(State {
                    queue: VecDeque::new(),
                    bytes: 0,
                    waiting_for_key: true,
                    closed: false,
                    abort: false,
                    dead: false,
                    started: false,
                    refused: false,
                    away: false,
                    ahead: Duration::ZERO,
                    sink_wants_key: false,
                    progress: VideoProgress::default(),
                    stats: SinkStats::default(),
                }),
                cond: Condvar::new(),
            });
            let video = info.video.clone();
            let audio = info.audio.clone();
            let thread_shared = shared.clone();
            let events = fanout.config.events.clone();
            let thread = std::thread::Builder::new()
                .name(format!("sink-{name}"))
                .spawn(move || {
                    let end =
                        run_sink(sink, &video, audio.as_ref(), &thread_shared, &view, &events);
                    let mut st = thread_shared.lock();
                    st.dead = true;
                    st.started = true;
                    st.queue.clear();
                    st.bytes = 0;
                    drop(st);
                    thread_shared.cond.notify_all();
                    end
                })
                .map_err(|e| Error::io("spawn sink thread", e))?;
            fanout.sinks.push(Handle {
                name,
                shared,
                thread: Some(thread),
            });
        }
        Ok(fanout)
    }

    /// Queues a frame for every sink. Never blocks on sinks. Returns when the
    /// frame is due, before any playout delay.
    pub fn push(&self, frame: &EncodedFrame) -> Option<Instant> {
        let rate = match frame.track {
            TrackKind::Video => Some(VIDEO_CLOCK_RATE),
            TrackKind::Audio => self.audio_rate,
        };
        let now = Instant::now();
        let tolerance = match self.config.file {
            true => Tolerance::FILE,
            false => Tolerance::DEFAULT,
        };
        let at = rate.map(|rate| (rate, self.clock.schedule(frame.pts, rate, now, tolerance)));
        for h in &self.sinks {
            let mut st = h.shared.lock();
            if st.dead || st.closed {
                continue;
            }
            let video = frame.track == TrackKind::Video;
            if video && st.waiting_for_key {
                if !frame.keyframe {
                    st.stats.dropped_waiting += 1;
                    st.stats.video_dropped += 1;
                    continue;
                }
                st.waiting_for_key = false;
            }
            let full = st.queue.len() >= self.config.max_frames
                || st.bytes + frame.data.len() > self.config.max_bytes;
            if full {
                st.stats.dropped_full += 1;
                if video {
                    st.stats.video_dropped += 1;
                    if !st.waiting_for_key {
                        debug!("{}: queue full, skipping to the next keyframe", h.name);
                    }
                    st.waiting_for_key = true;
                }
                continue;
            }
            st.bytes += frame.data.len();
            let from = at.and_then(|(_, at)| at.checked_sub(EARLY + st.ahead));
            let from = from.filter(|_| self.config.file);
            let since = from.map_or(now, |from| from.max(now));
            // Sound and picture do not wait for each other.
            let place = st.queue.partition_point(|q| q.since <= since);
            let queued = Queued {
                since,
                frame: frame.clone(),
                at,
            };
            st.queue.insert(place, queued);
            drop(st);
            h.shared.cond.notify_one();
        }
        at.map(|(_, at)| at)
    }

    /// The input goes on somewhere else; no sink has a receiver.
    pub fn start_over(&self) {
        self.clock.start_over();
    }

    /// Whether some sink has as much in its queue as it should have.
    pub fn is_filled(&self) -> bool {
        self.sinks.iter().any(|h| {
            let st = h.shared.lock();
            st.queue.len() >= self.config.max_frames / 2 || st.bytes >= self.config.max_bytes / 2
        })
    }

    /// Whether every sink's `start()` returned.
    pub fn started(&self) -> bool {
        self.sinks.iter().all(|h| h.shared.lock().started)
    }

    /// Waits until every sink's `start()` returned, at most `timeout`
    /// (polling `stop`). A live source pulled before that piles up frames
    /// in the queues of sinks that are still setting up, and they anchor
    /// their clocks on the stale first one: the backlog would become
    /// latency. Returns whether all sinks started in time.
    pub fn wait_started(&self, timeout: Duration, stop: &Stop) -> bool {
        let until = Instant::now() + timeout;
        for h in &self.sinks {
            let mut st = h.shared.lock();
            while !st.started {
                let now = Instant::now();
                if now >= until || stop.requested() {
                    return false;
                }
                let wait = (until - now).min(Duration::from_millis(50));
                st = h
                    .shared
                    .cond
                    .wait_timeout(st, wait)
                    .map(|(g, _)| g)
                    .unwrap_or_else(|e| e.into_inner().0);
            }
        }
        true
    }

    /// Whether some running sink is waiting for a keyframe: it just
    /// joined, lost a frame, or its receiver asked.
    ///
    /// A *hint* polled by the session, not an event: it stays true until
    /// a keyframe went through, and the sink's own [`Sink::keyframe_need`]
    /// is only sampled when a video frame is about to be pushed to it. A
    /// source that can make keyframes on demand is
    /// asked for one while this is true, rate-limited by the source.
    pub fn keyframe_wanted(&self) -> bool {
        self.sinks.iter().any(|h| {
            let st = h.shared.lock();
            !st.dead && !st.closed && (st.waiting_for_key || st.sink_wants_key)
        })
    }

    /// How long frames wait for the slowest running sink's network.
    pub fn backlog(&self) -> Duration {
        self.sinks
            .iter()
            .map(|h| h.shared.lock())
            .filter(|st| !st.dead)
            .map(|st| st.progress.backlog)
            .max()
            .unwrap_or_default()
    }

    /// Whether a sink did not start, and the session goes on in another way.
    pub fn refused(&self) -> bool {
        self.sinks.iter().any(|h| h.shared.lock().refused)
    }

    /// Sinks still running.
    pub fn active(&self) -> usize {
        self.sinks.iter().filter(|h| !h.shared.lock().dead).count()
    }

    /// Whether every receiver is out of reach for now, of those that did not
    /// end the session.
    pub fn is_away(&self) -> bool {
        let mut away = false;
        for h in &self.sinks {
            let st = h.shared.lock();
            if !st.dead && !st.away {
                return false;
            }
            away |= !st.dead;
        }
        away
    }

    /// Up to when a receiver got everything ([`VideoProgress::shown`]): the
    /// last one that did.
    pub fn shown(&self) -> Option<Instant> {
        let states = self.sinks.iter().map(|h| h.shared.lock());
        states.filter_map(|st| st.progress.shown).max()
    }

    /// Frames currently queued per sink.
    #[cfg(test)]
    pub fn queued(&self) -> Vec<(String, usize)> {
        self.sinks
            .iter()
            .map(|h| (h.name.clone(), h.shared.lock().queue.len()))
            .collect()
    }

    pub fn stats(&self) -> Vec<(String, SinkStats)> {
        self.sinks
            .iter()
            .map(|h| {
                let st = h.shared.lock();
                let stats = SinkStats {
                    video_sent: st.progress.sent,
                    video_bytes_sent: st.progress.bytes_sent,
                    video_dropped: st.stats.video_dropped + st.progress.dropped,
                    ..st.stats.clone()
                };
                (h.name.clone(), stats)
            })
            .collect()
    }

    /// Ends the stream: with `drain`, sinks get their queued frames first;
    /// otherwise queues are discarded (Ctrl-C). Then every sink's `stop()`
    /// runs and the threads are joined.
    pub fn close(&mut self, drain: bool) -> Vec<(String, SinkEnd)> {
        for h in &self.sinks {
            let mut st = h.shared.lock();
            st.closed = true;
            st.abort = !drain;
            drop(st);
            h.shared.cond.notify_all();
        }
        let mut out = Vec::new();
        for h in &mut self.sinks {
            let end = match h.thread.take().map(JoinHandle::join) {
                Some(Ok(end)) => end,
                Some(Err(_)) => {
                    SinkEnd::Failed(Error::process(format!("{}: sink thread panicked", h.name)))
                }
                None => SinkEnd::Stopped,
            };
            out.push((h.name.clone(), end));
        }
        out
    }
}

impl Drop for Fanout {
    fn drop(&mut self) {
        // Not closed explicitly: abort and stop the sinks anyway.
        for h in &self.sinks {
            let mut st = h.shared.lock();
            st.closed = true;
            st.abort = true;
            drop(st);
            h.shared.cond.notify_all();
        }
        for h in &mut self.sinks {
            if let Some(t) = h.thread.take() {
                let _ = t.join();
            }
        }
    }
}

/// `status`, unless the session with the receiver is over.
fn go_on(name: &str, status: Result<SinkStatus>) -> Result<SinkStatus, SinkEnd> {
    match status {
        Ok(SinkStatus::Finished) => {
            info!("{name}: receiver ended the session");
            Err(SinkEnd::Finished)
        }
        Ok(status) => Ok(status),
        Err(e) => {
            error!("{name}: {e}");
            Err(SinkEnd::Failed(e))
        }
    }
}

fn run_sink(
    mut sink: Box<dyn Sink>,
    video: &crate::types::VideoInfo,
    audio: Option<&crate::types::AudioInfo>,
    shared: &Shared,
    clock: &SessionClock,
    events: &Events,
) -> SinkEnd {
    let name = sink.name().to_owned();
    let started = sink.start(video, audio);
    let refused = matches!(&started, Err(e) if (shared.goes_on)(e));
    let mut st = shared.lock();
    st.started = true;
    st.refused = refused;
    st.ahead = sink.ahead();
    drop(st);
    shared.cond.notify_all();
    if let Err(e) = started {
        if !refused {
            error!("{name}: start failed: {e}");
            events.receiver(&name, ReceiverState::Failed, Some(&e));
        }
        let _ = sink.stop();
        return SinkEnd::Failed(e);
    }
    let mut end = SinkEnd::Stopped;
    let mut lost_video = false;
    loop {
        let queued = match shared.next() {
            Next::Push(queued) => queued,
            Next::Ask => match go_on(&name, sink.poll()) {
                Ok(status) => {
                    shared.lock().away = status == SinkStatus::Away;
                    continue;
                }
                Err(how) => {
                    end = how;
                    break;
                }
            },
            Next::End => break,
        };
        let Queued { frame, at, since } = queued;
        if since.elapsed() > shared.max_age {
            let mut st = shared.lock();
            st.stats.dropped_stale += 1;
            if frame.track == TrackKind::Video {
                st.stats.video_dropped += 1;
                lost_video = true;
                st.sink_wants_key = true;
            }
            continue;
        }
        if frame.track == TrackKind::Video && frame.keyframe {
            lost_video = false;
        }
        if frame.track == TrackKind::Video {
            let need = if lost_video {
                KeyframeNeed::Required
            } else {
                sink.keyframe_need()
            };
            let mut st = shared.lock();
            st.sink_wants_key = need != KeyframeNeed::None && !frame.keyframe;
            if need == KeyframeNeed::Required && !frame.keyframe {
                // Skip this and everything queued up to the next keyframe.
                if !st.waiting_for_key {
                    debug!("{name}: a frame was lost; skipping to the next keyframe");
                }
                let before = st.queue.len();
                let mut removed = 0usize;
                let mut seen_key = false;
                st.queue.retain(|q| {
                    let f = &q.frame;
                    seen_key |= f.track == TrackKind::Video && f.keyframe;
                    let drop = !seen_key && f.track == TrackKind::Video;
                    if drop {
                        removed += f.data.len();
                    }
                    !drop
                });
                st.bytes -= removed;
                let dropped = 1 + (before - st.queue.len()) as u64;
                st.stats.dropped_waiting += dropped;
                st.stats.video_dropped += dropped;
                if !seen_key {
                    st.waiting_for_key = true;
                }
                continue;
            }
        }
        if let Some((rate, t)) = at {
            clock.pin(frame.pts, rate, t);
        }
        let pushed = sink.push(&frame);
        let progress = sink.video_progress();
        let mut st = shared.lock();
        st.progress = progress;
        match go_on(&name, pushed) {
            Ok(status) => {
                st.away = status == SinkStatus::Away;
                st.stats.pushed += 1;
                match status {
                    SinkStatus::Dropped | SinkStatus::Away => {
                        st.stats.sink_dropped += 1;
                        st.stats.video_dropped += u64::from(frame.track == TrackKind::Video);
                    }
                    SinkStatus::AudioPreroll => st.stats.audio_preroll += 1,
                    SinkStatus::Accepted | SinkStatus::Finished => {}
                }
            }
            Err(how) => {
                end = how;
                break;
            }
        }
    }
    let stopped = sink.stop();
    shared.lock().progress = sink.video_progress();
    if let Err(e) = stopped {
        warn!("{name}: stop failed: {e}");
        if matches!(end, SinkEnd::Stopped) {
            end = SinkEnd::Failed(e);
        }
    }
    match &end {
        SinkEnd::Stopped => events.receiver(&name, ReceiverState::Stopped, None),
        SinkEnd::Finished => events.receiver(&name, ReceiverState::Ended, None),
        SinkEnd::Failed(e) => events.receiver(&name, ReceiverState::Failed, Some(e)),
    }
    end
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{AudioInfo, Capabilities, Profile, VideoCodec, VideoInfo};
    use crate::util::ratio::Ratio;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;

    #[derive(Default)]
    struct Log {
        frames: Mutex<Vec<(TrackKind, u64, bool)>>,
        started_audio: Mutex<Option<AudioInfo>>,
        stopped: AtomicBool,
        clock: Mutex<Option<SessionClock>>,
        /// The clock was set before start().
        clock_before_start: AtomicBool,
    }

    struct MockSink {
        name: String,
        caps: Capabilities,
        log: Arc<Log>,
        /// Each push waits for a token (to simulate a stalled receiver).
        gate: Option<mpsc::Receiver<()>>,
        wants_key: Arc<AtomicBool>,
        /// What `wants_key` means.
        need: KeyframeNeed,
        finish_after: Option<usize>,
        progress: VideoProgress,
        ahead: Duration,
    }

    impl Sink for MockSink {
        fn name(&self) -> &str {
            &self.name
        }
        fn capabilities(&self) -> &Capabilities {
            &self.caps
        }
        fn set_clock(&mut self, clock: SessionClock) {
            *self.log.clock.lock().unwrap() = Some(clock);
        }
        fn ahead(&self) -> Duration {
            self.ahead
        }
        fn start(&mut self, _v: &VideoInfo, a: Option<&AudioInfo>) -> Result<()> {
            *self.log.started_audio.lock().unwrap() = a.cloned();
            let set = self.log.clock.lock().unwrap().is_some();
            self.log.clock_before_start.store(set, Ordering::SeqCst);
            Ok(())
        }
        fn push(&mut self, f: &EncodedFrame) -> Result<SinkStatus> {
            if let Some(g) = &self.gate {
                let _ = g.recv();
            }
            let mut frames = self.log.frames.lock().unwrap();
            frames.push((f.track, f.pts, f.keyframe));
            if f.keyframe && f.track == TrackKind::Video {
                self.wants_key.store(false, Ordering::SeqCst);
            }
            if f.track == TrackKind::Video {
                self.progress.sent += 1;
                self.progress.bytes_sent += f.data.len() as u64;
            }
            if self.finish_after.is_some_and(|n| frames.len() >= n) {
                return Ok(SinkStatus::Finished);
            }
            Ok(SinkStatus::Accepted)
        }
        fn keyframe_need(&self) -> KeyframeNeed {
            if self.wants_key.load(Ordering::SeqCst) {
                self.need
            } else {
                KeyframeNeed::None
            }
        }
        fn video_progress(&self) -> VideoProgress {
            self.progress
        }
        fn stop(&mut self) -> Result<()> {
            self.log.stopped.store(true, Ordering::SeqCst);
            Ok(())
        }
    }

    fn caps() -> Capabilities {
        Capabilities {
            max_width: 1920,
            max_height: 1080,
            max_fps: Ratio::integer(60),
            modes: vec![],
            profile: Profile::High,
            audio_rate: None,
            max_bitrate_kbps: None,
            min_latency_ms: None,
        }
    }

    fn mock(name: &str) -> (MockSink, Arc<Log>, Arc<AtomicBool>) {
        let log = Arc::new(Log::default());
        let wants = Arc::new(AtomicBool::new(false));
        (
            MockSink {
                name: name.into(),
                caps: caps(),
                log: log.clone(),
                gate: None,
                wants_key: wants.clone(),
                need: KeyframeNeed::Required,
                finish_after: None,
                progress: VideoProgress::default(),
                ahead: Duration::ZERO,
            },
            log,
            wants,
        )
    }

    fn info() -> StreamInfo {
        let audio = AudioInfo {
            sample_rate: 48_000,
            channels: 2,
        };
        StreamInfo {
            video: VideoInfo {
                codec: VideoCodec::H264,
                width: 1280,
                height: 720,
                fps: Ratio::integer(30),
                avcc: vec![1],
            },
            audio: Some(audio),
        }
    }

    fn video(pts: u64, key: bool) -> EncodedFrame {
        EncodedFrame {
            track: TrackKind::Video,
            pts,
            keyframe: key,
            data: Arc::from(vec![0u8; 100]),
        }
    }

    fn audio(pts: u64) -> EncodedFrame {
        EncodedFrame {
            track: TrackKind::Audio,
            pts,
            keyframe: true,
            data: Arc::from(vec![0u8; 10]),
        }
    }

    fn videos(log: &Log) -> Vec<u64> {
        log.frames
            .lock()
            .unwrap()
            .iter()
            .filter(|f| f.0 == TrackKind::Video)
            .map(|f| f.1)
            .collect()
    }

    #[test]
    fn every_sink_gets_audio_and_waits_for_first_keyframe() {
        let (a, alog, _) = mock("a");
        let (c, clog, _) = mock("c");
        let mut f = Fanout::new(
            vec![Box::new(a), Box::new(c)],
            &info(),
            FanoutConfig::default(),
        )
        .unwrap();
        f.push(&video(0, false)); // before the first keyframe: dropped
        f.push(&video(1, true));
        f.push(&audio(10));
        f.push(&video(2, false));
        let ends = f.close(true);
        assert!(ends.iter().all(|(_, e)| matches!(e, SinkEnd::Stopped)));
        assert_eq!(videos(&alog), [1, 2]);
        assert_eq!(videos(&clog), [1, 2]);
        let audio_pts = |log: &Log| -> Vec<u64> {
            log.frames
                .lock()
                .unwrap()
                .iter()
                .filter(|f| f.0 != TrackKind::Video)
                .map(|f| f.1)
                .collect()
        };
        assert_eq!(audio_pts(&alog), [10]);
        assert_eq!(audio_pts(&clog), [10]);
        for log in [&alog, &clog] {
            assert_eq!(*log.started_audio.lock().unwrap(), info().audio);
        }
        assert!(alog.stopped.load(Ordering::SeqCst));
    }

    #[test]
    fn every_sink_gets_the_session_clock() {
        let (a, alog, _) = mock("a");
        let (c, clog, _) = mock("c");
        let mut f = Fanout::new(
            vec![Box::new(a), Box::new(c)],
            &info(),
            FanoutConfig::default(),
        )
        .unwrap();
        let t0 = Instant::now();
        f.push(&video(9_000, true));
        let t1 = Instant::now();
        // Audio is scheduled at its rate: 48 kHz, 100 ms.
        f.push(&audio(4_800));
        f.push(&video(12_000, false));
        let ends = f.close(true);
        assert!(ends.iter().all(|(_, e)| matches!(e, SinkEnd::Stopped)));
        for log in [&alog, &clog] {
            assert!(log.clock_before_start.load(Ordering::SeqCst));
        }
        let ca = alog.clock.lock().unwrap().clone().unwrap();
        let cc = clog.clock.lock().unwrap().clone().unwrap();
        assert!(Arc::ptr_eq(ca.clock(), cc.clock()));
        // Anchored when the first frame left the input.
        let at = ca.instant_for(9_000, VIDEO_CLOCK_RATE).unwrap();
        assert!(at >= t0 && at <= t1);
        assert_eq!(ca.instant_for(4_800, 48_000), Some(at));
    }

    /// The input is ahead for one of them; for the other one that changes nothing.
    #[test]
    fn who_wants_a_film_ahead_gets_it_so() {
        let ahead = Duration::from_secs(1);
        let (mut a, alog, _) = mock("a");
        a.ahead = ahead;
        let (c, clog, _) = mock("c");
        let config = FanoutConfig {
            file: true,
            ..FanoutConfig::default()
        };
        let mut f = Fanout::new(vec![Box::new(a), Box::new(c)], &info(), config).unwrap();
        assert!(f.wait_started(Duration::from_secs(5), &Stop::new()));
        let t0 = Instant::now();
        // 1.2 s, in no time.
        for n in 0..12 {
            f.push(&video(n * 9_000, n == 0));
        }
        std::thread::sleep(Duration::from_millis(550).saturating_sub(t0.elapsed()));
        assert_eq!(videos(&alog).len(), 12);
        let (got, passed) = (videos(&clog).len(), t0.elapsed().as_millis() as usize);
        assert!(got >= 6 && got <= passed / 100 + 2, "{got} in {passed} ms");
        f.close(true);
        assert_eq!(videos(&clog).len(), 12);
        assert_eq!(f.stats()[1].1.dropped_stale, 0);
    }

    #[test]
    fn a_picture_passes_sound_that_is_not_due() {
        let (sink, log, _) = mock("a");
        let config = FanoutConfig {
            file: true,
            ..FanoutConfig::default()
        };
        let mut f = Fanout::new(vec![Box::new(sink)], &info(), config).unwrap();
        for frame in [audio(0), audio(48_000), video(0, true), video(3_000, false)] {
            f.push(&frame);
        }
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(videos(&log), [0, 3_000]);
        f.close(true);
        assert_eq!(
            log.frames.lock().unwrap()[3],
            (TrackKind::Audio, 48_000, true)
        );
    }

    #[test]
    fn slow_sink_skips_to_next_keyframe_without_blocking_others() {
        let (mut slow, slog, _) = mock("slow");
        let (gate_tx, gate_rx) = mpsc::channel();
        slow.gate = Some(gate_rx);
        let (fast, flog, _) = mock("fast");
        let cfg = FanoutConfig {
            max_frames: 3,
            max_bytes: 1 << 20,
            ..FanoutConfig::default()
        };
        let mut f = Fanout::new(vec![Box::new(slow), Box::new(fast)], &info(), cfg).unwrap();
        let wait_for = |log: &Log, n: usize| {
            while videos(log).len() < n {
                std::thread::yield_now();
            }
        };
        // GOP of 5: keyframes at 0, 5, 10. The fast sink keeps up.
        for i in 0..12u64 {
            f.push(&video(i, i % 5 == 0));
            wait_for(&flog, i as usize + 1);
            if i == 0 {
                // The slow sink has taken frame 0 and is stuck in push.
                while f.queued()[0].1 > 0 {
                    std::thread::yield_now();
                }
            }
        }
        // The slow sink is stuck in push(0) with 1..=3 queued; 4 hit the
        // full queue, so 5..=11 were skipped as well (5 and 10 because the
        // queue was still full, the rest waiting for a keyframe).
        for _ in 0..4 {
            gate_tx.send(()).unwrap();
        }
        wait_for(&slog, 4);
        while f.stats()[0].1.pushed < 4 {
            std::thread::yield_now();
        }
        // Deltas are still skipped; it resumes at the next keyframe.
        for i in 12..18u64 {
            f.push(&video(i, i == 15));
            wait_for(&flog, i as usize + 1);
        }
        for _ in 0..10 {
            let _ = gate_tx.send(());
        }
        drop(gate_tx);
        let stats = f.stats();
        f.close(true);
        assert_eq!(videos(&flog), (0..18).collect::<Vec<_>>());
        assert_eq!(videos(&slog), [0, 1, 2, 3, 15, 16, 17]);
        let slow_stats = &stats.iter().find(|s| s.0 == "slow").unwrap().1;
        assert_eq!(slow_stats.dropped_full, 3); // 4, 5, 10
        assert_eq!(slow_stats.dropped_waiting, 8); // 6..=9, 11..=14

        // Every frame of either sink either went out or was dropped.
        for (name, s) in f.stats() {
            assert_eq!(s.video_sent + s.video_dropped, 18, "{name}: {s:?}");
            assert_eq!(s.video_bytes_sent, s.video_sent * 100, "{name}");
        }
    }

    #[test]
    fn expired_video_resumes_at_a_fresh_keyframe() {
        let (mut sink, log, _) = mock("slow");
        let (release, gate) = mpsc::channel();
        sink.gate = Some(gate);
        let mut fanout =
            Fanout::new(vec![Box::new(sink)], &info(), FanoutConfig::default()).unwrap();
        fanout.push(&video(0, true));
        while fanout.queued()[0].1 != 0 {
            std::thread::yield_now();
        }
        fanout.push(&video(1, false));
        fanout.sinks[0]
            .shared
            .lock()
            .queue
            .front_mut()
            .unwrap()
            .since -= Duration::from_secs(1);
        fanout.push(&video(2, false));
        fanout.push(&video(3, true));
        drop(release);
        fanout.close(true);
        assert_eq!(videos(&log), [0, 3]);
        let stats = &fanout.stats()[0].1;
        assert_eq!((stats.dropped_stale, stats.dropped_waiting), (1, 1));
    }

    #[test]
    fn a_lost_frame_drops_queued_and_new_deltas() {
        let (mut s, log, wants) = mock("pli");
        let (gate_tx, gate_rx) = mpsc::channel();
        s.gate = Some(gate_rx);
        let mut f = Fanout::new(vec![Box::new(s)], &info(), FanoutConfig::default()).unwrap();
        // A new sink waits for its first keyframe.
        assert!(f.keyframe_wanted());
        f.push(&video(0, true));
        assert!(!f.keyframe_wanted());
        // Let frame 0 through, then the sink loses a frame.
        gate_tx.send(()).unwrap();
        while videos(&log).is_empty() {
            std::thread::yield_now();
        }
        wants.store(true, Ordering::SeqCst);
        for i in 1..8u64 {
            f.push(&video(i, i == 6));
            if i == 1 {
                // Seen when the sink thread takes the next video frame.
                let t0 = std::time::Instant::now();
                while !f.keyframe_wanted() && t0.elapsed() < std::time::Duration::from_secs(5) {
                    std::thread::yield_now();
                }
                assert!(f.keyframe_wanted());
            }
        }
        f.push(&audio(99));
        for _ in 0..20 {
            let _ = gate_tx.send(());
        }
        drop(gate_tx);
        while videos(&log).len() < 3 {
            std::thread::yield_now();
        }
        assert!(!f.keyframe_wanted());
        f.close(true);
        assert_eq!(videos(&log), [0, 6, 7]);
        // Audio is not dropped for a keyframe.
        assert!(log.frames.lock().unwrap().iter().any(|f| f.1 == 99));
        let stats = &f.stats()[0].1;
        assert_eq!((stats.video_sent, stats.video_dropped), (3, 5));
    }

    /// The receiver asks for a keyframe although nothing is missing: the
    /// input hears of it, and the frames go on.
    #[test]
    fn a_wanted_keyframe_drops_nothing() {
        let (mut s, log, wants) = mock("asks");
        s.need = KeyframeNeed::Wanted;
        let mut f = Fanout::new(vec![Box::new(s)], &info(), FanoutConfig::default()).unwrap();
        let push = |i, key| {
            f.push(&video(i, key));
            while videos(&log).len() <= i as usize {
                std::thread::yield_now();
            }
        };
        push(0, true);
        wants.store(true, Ordering::SeqCst);
        for i in 1..5 {
            push(i, false);
            assert!(f.keyframe_wanted());
        }
        push(5, true);
        assert!(!f.keyframe_wanted());
        f.close(true);
        assert_eq!(f.stats()[0].1.video_dropped, 0);
    }

    #[test]
    fn finished_sink_is_removed_and_abort_discards() {
        let (mut s, log, _) = mock("done");
        s.finish_after = Some(2);
        let (other, olog, _) = mock("other");
        let mut f = Fanout::new(
            vec![Box::new(s), Box::new(other)],
            &info(),
            FanoutConfig::default(),
        )
        .unwrap();
        for i in 0..5u64 {
            f.push(&video(i, i == 0));
        }
        while f.active() == 2 {
            std::thread::yield_now();
        }
        assert_eq!(f.active(), 1);
        let ends = f.close(false);
        assert!(matches!(ends[0].1, SinkEnd::Finished));
        assert_eq!(videos(&log), [0, 1]);
        assert!(log.stopped.load(Ordering::SeqCst));
        assert!(olog.stopped.load(Ordering::SeqCst));
    }

    /// A sink whose `start()` takes a while (an AirPlay SETUP) or fails.
    struct SlowStart {
        caps: Capabilities,
        delay: std::time::Duration,
        fail: bool,
    }

    impl Sink for SlowStart {
        fn name(&self) -> &str {
            "slow"
        }
        fn capabilities(&self) -> &Capabilities {
            &self.caps
        }
        fn set_clock(&mut self, _clock: SessionClock) {}
        fn start(&mut self, _v: &VideoInfo, _a: Option<&AudioInfo>) -> Result<()> {
            std::thread::sleep(self.delay);
            if self.fail {
                return Err(Error::protocol("no"));
            }
            Ok(())
        }
        fn push(&mut self, _f: &EncodedFrame) -> Result<SinkStatus> {
            Ok(SinkStatus::Accepted)
        }
        fn keyframe_need(&self) -> KeyframeNeed {
            KeyframeNeed::None
        }
        fn video_progress(&self) -> VideoProgress {
            VideoProgress::default()
        }
        fn stop(&mut self) -> Result<()> {
            Ok(())
        }
    }

    /// A sink that stands as it is told.
    struct Told(Capabilities, Arc<Mutex<SinkStatus>>);

    impl Sink for Told {
        fn name(&self) -> &str {
            "told"
        }
        fn capabilities(&self) -> &Capabilities {
            &self.0
        }
        fn set_clock(&mut self, _clock: SessionClock) {}
        fn start(&mut self, _v: &VideoInfo, _a: Option<&AudioInfo>) -> Result<()> {
            Ok(())
        }
        fn push(&mut self, _f: &EncodedFrame) -> Result<SinkStatus> {
            self.poll()
        }
        fn poll(&mut self) -> Result<SinkStatus> {
            Ok(*self.1.lock().unwrap())
        }
        fn keyframe_need(&self) -> KeyframeNeed {
            KeyframeNeed::None
        }
        fn video_progress(&self) -> VideoProgress {
            VideoProgress::default()
        }
        fn stop(&mut self) -> Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_receiver_that_is_away_is_heard_of_without_frames() {
        let status = Arc::new(Mutex::new(SinkStatus::Away));
        let sinks = || -> Vec<Box<dyn Sink>> { vec![Box::new(Told(caps(), status.clone()))] };
        let start = |sinks| Fanout::new(sinks, &info(), FanoutConfig::default()).unwrap();
        let wait = |what: &str, f: &dyn Fn() -> bool| {
            let t0 = Instant::now();
            while !f() {
                assert!(t0.elapsed() < Duration::from_secs(5), "{what}");
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        let one = start(sinks());
        let (other, ..) = mock("stays");
        let mut both = sinks();
        both.push(Box::new(other));
        let two = start(both);
        assert!(!one.is_away());
        one.push(&video(0, true));
        two.push(&video(0, true));
        wait("away", &|| one.is_away());
        *status.lock().unwrap() = SinkStatus::Accepted;
        wait("back", &|| !one.is_away());
        assert_eq!(one.stats()[0].1.pushed, 1);
        *status.lock().unwrap() = SinkStatus::Away;
        one.push(&video(1, true));
        two.push(&video(1, true));
        wait("away again", &|| one.is_away());
        assert!(!two.is_away());
        *status.lock().unwrap() = SinkStatus::Finished;
        wait("the end", &|| one.active() + two.active() == 1);
        assert!(!one.is_away());
    }

    #[test]
    fn waits_for_sinks_to_start() {
        let slow = |ms, fail| -> Box<dyn Sink> {
            Box::new(SlowStart {
                caps: caps(),
                delay: Duration::from_millis(ms),
                fail,
            })
        };
        let mut f = Fanout::new(
            vec![slow(150, false), slow(10, false)],
            &info(),
            FanoutConfig::default(),
        )
        .unwrap();
        let t0 = Instant::now();
        assert!(f.wait_started(Duration::from_secs(5), &Stop::new()));
        assert!(
            t0.elapsed() >= Duration::from_millis(140),
            "{:?}",
            t0.elapsed()
        );
        assert!(t0.elapsed() < Duration::from_secs(2));
        f.close(false);
        // A failed start counts as done; a hanging one times out.
        let mut f = Fanout::new(vec![slow(20, true)], &info(), FanoutConfig::default()).unwrap();
        assert!(f.wait_started(Duration::from_secs(5), &Stop::new()));
        f.close(false);
        let mut f = Fanout::new(vec![slow(400, false)], &info(), FanoutConfig::default()).unwrap();
        let t0 = Instant::now();
        assert!(!f.wait_started(Duration::from_millis(100), &Stop::new()));
        assert!(t0.elapsed() < Duration::from_millis(300));
        f.close(false);
    }
}
