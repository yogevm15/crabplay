//! Reconnecting receivers that drop out mid-session.
//!
//! Every sink of a session is wrapped in a [`Rejoining`] sink. When the
//! inner sink fails with a connection error (the control channel broke,
//! writes or feedback timed out: the receiver left the network or changed
//! its address), the wrapper keeps its place in the fanout and a worker
//! thread connects again with backoff ([`Backoff`]) for at most
//! [`Rejoin::window`]:
//!
//! - a receiver found by discovery is looked up again (mDNS; it may have
//!   a new address); one given as an address is retried at that address;
//! - the connection uses the session's options (pair-verify with the
//!   stored credentials, FairPlay, SETUP);
//! - the new sink must take the running stream ([`compatible`]: profile,
//!   size, frame rate); otherwise it stays dropped;
//! - it gets the session's clock and the running stream's
//!   [`VideoInfo`]/[`AudioInfo`], so it joins the shared timeline, and
//!   its first video frame is a keyframe (the wrapper asks the fanout for
//!   one, which asks the input).
//!
//! While the receiver is away, frames are dropped for it; the other sinks
//! are not affected (each has its own fanout thread). When all are away, the
//! session holds a file back ([`SinkStatus::Away`]). A receiver that
//! ended the session itself ([`SinkStatus::Finished`]: the user stopped
//! mirroring, the receiver closed the stream) is not reconnected, and
//! neither is a sink that failed for another reason (bad media, a protocol
//! error). One that was taken over or switched off while it was away has
//! ended the session, too ([`Wish::again`]).
//!
//! A receiver that does not take the stream to begin with is connected in
//! another way, if there is one ([`Rejoining::or_else`]).
//!
//! Logs (INFO): "lost X (reason); reconnecting…", "X back after N s",
//! "gave up on X after N s".

use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::ways::{self, Contact, How, Way};
use crate::ctx::Ctx;
use crate::error::{Error, ErrorKind, Result};
use crate::events::{ConnectedEvent, Event, ReceiverState};
use crate::media::clock::SessionClock;
use crate::net::target::{self, Target};
use crate::types::{
    AudioInfo, Capabilities, EncodedFrame, KeyframeNeed, Mode, Sink, SinkStatus, TrackKind,
    VideoInfo, VideoProgress, Wish,
};
use crate::util::stop::Stop;
use crate::util::thread::join_until;

/// Looks a receiver up again.
pub(super) type LookUp = Arc<dyn Fn(&Target) -> Target + Send + Sync>;
/// Connects a target (like [`ways::connect`]).
pub(super) type Connect = Arc<dyn Fn(&Target, &Wish, &Ctx) -> Result<Box<dyn Sink>> + Send + Sync>;

/// How long the first attempt waits for the lost sink to stop.
const STOPS: Duration = Duration::from_secs(1);

/// Retry delays: `first`, doubled up to `max`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Backoff {
    pub first: Duration,
    pub max: Duration,
}

impl Backoff {
    pub const DEFAULT: Backoff = Backoff {
        first: Duration::from_secs(1),
        max: Duration::from_secs(30),
    };

    pub fn next(&self, d: Duration) -> Duration {
        (d * 2).min(self.max)
    }
}

/// How lost receivers come back.
#[derive(Clone)]
pub(super) struct Rejoin {
    /// How long to keep trying after a loss; zero: never.
    pub window: Duration,
    pub backoff: Backoff,
    pub look_up: LookUp,
    pub connect: Connect,
    /// The session's.
    pub ctx: Ctx,
}

impl Rejoin {
    /// Discovery and the real protocols.
    pub fn system(window: Duration, ctx: &Ctx) -> Rejoin {
        Rejoin {
            window,
            backoff: Backoff::DEFAULT,
            look_up: Arc::new(target::look_up),
            connect: Arc::new(|target, wish, ctx| {
                target::on_any_port(target, |t| ways::connect(t, wish, ctx))
            }),
            ctx: ctx.clone(),
        }
    }
}

/// Retries one closed RECORD during setup and reconnects lost receivers
/// during playback when a reconnect window is configured.
pub(super) fn wrap(
    target: &Target,
    initial: Result<Box<dyn Sink>>,
    rejoin: &Rejoin,
    wish: &Wish,
) -> Result<Rejoining> {
    let (sink, retry_record) = match initial {
        Err(e) if e.code() == Some("record-closed") => {
            ((rejoin.connect)(target, wish, &rejoin.ctx)?, false)
        }
        result => (result?, true),
    };
    Ok(Rejoining {
        retry_record,
        others: None,
        name: sink.name().to_owned(),
        caps: sink.capabilities().clone(),
        job: Arc::new(Job {
            name: sink.name().to_owned(),
            target: target.clone(),
            rejoin: rejoin.clone(),
            wish: *wish,
        }),
        clock: None,
        media: None,
        before: VideoProgress::default(),
        state: State::Live {
            sink,
            need_key: false,
        },
    })
}

/// Whether a sink's error means the receiver is out of reach (and might
/// come back), rather than that the stream or the protocol went wrong.
pub(super) fn is_loss(e: &Error) -> bool {
    matches!(
        e.kind(),
        ErrorKind::Io | ErrorKind::Closed | ErrorKind::Timeout
    )
}

/// Whether a (re)connected receiver takes the running stream: its limits
/// may have changed (another device answers at that name, a different
/// screen), and the session's encode does not change for one receiver. One
/// that takes as much as at the `first` connection is fine: H.264 a program
/// encoded itself may be larger than what receivers ask for.
fn compatible(caps: &Capabilities, first: &Capabilities, video: &VideoInfo) -> Result<()> {
    if caps.profile < first.profile {
        return Err(Error::unsupported(format!(
            "it now takes only H.264 {:?}",
            caps.profile
        )));
    }
    let smaller = caps.max_width < first.max_width || caps.max_height < first.max_height;
    if smaller && (video.width > caps.max_width || video.height > caps.max_height) {
        return Err(Error::unsupported(format!(
            "the stream is {}x{}, it now takes at most {}x{}",
            video.width, video.height, caps.max_width, caps.max_height
        )));
    }
    let (fps, max_fps) = (video.fps.as_f64(), caps.max_fps.as_f64());
    if max_fps < first.max_fps.as_f64() && fps > max_fps + 0.01 {
        return Err(Error::unsupported(format!(
            "the stream has {} fps, it now takes at most {}",
            video.fps, caps.max_fps
        )));
    }
    let running = |m: &Mode| {
        (m.width, m.height) == (video.width, video.height) && (f64::from(m.fps) - fps).abs() <= 0.01
    };
    if !caps.modes.is_empty() && caps.modes != first.modes && !caps.modes.iter().any(running) {
        return Err(Error::unsupported(format!(
            "it no longer takes {}x{} at {} fps",
            video.width, video.height, video.fps
        )));
    }
    Ok(())
}

/// What the wrapper needs to connect again.
struct Job {
    /// For logs.
    name: String,
    target: Target,
    rejoin: Rejoin,
    wish: Wish,
}

/// What a reconnect worker reports.
enum Outcome {
    /// Connected and started.
    Back(Box<dyn Sink>),
    /// Every attempt failed within the window: the last error.
    GaveUp(Error),
    /// It answered but cannot take the running stream.
    Incompatible(Error),
    /// It answered but shows something else now, or was switched off.
    Taken,
}

enum State {
    Live {
        sink: Box<dyn Sink>,
        /// Rejoined: drop video until a keyframe went through.
        need_key: bool,
    },
    Away {
        since: Instant,
        outcome: Receiver<Outcome>,
        /// Ends the attempts, also one under way: it could start an app on
        /// the receiver after the session.
        stop: Stop,
    },
    Gone,
}

/// A sink that reconnects its receiver (module docs).
pub(super) struct Rejoining {
    retry_record: bool,
    /// The other ways, and what was said about the one that is used.
    others: Option<(Contact, ConnectedEvent)>,
    name: String,
    /// The first connection's, which the fanout planned with.
    caps: Capabilities,
    job: Arc<Job>,
    clock: Option<SessionClock>,
    /// What `start` got, for the sinks that replace this one.
    media: Option<(VideoInfo, Option<AudioInfo>)>,
    /// What the sinks that are gone sent.
    before: VideoProgress,
    state: State,
}

impl Rejoining {
    /// Connects in one of the `others` where the stream is not taken, and says
    /// so by `connected`, which came for this one.
    pub fn or_else(&mut self, others: Contact, connected: ConnectedEvent) {
        self.others = Some((others, connected));
    }

    /// Connects `target`, and starts the stream there that is made for this
    /// receiver.
    fn open(
        &self,
        target: &Target,
        video: &VideoInfo,
        audio: Option<&AudioInfo>,
    ) -> Result<Box<dyn Sink>> {
        let Job { rejoin, wish, .. } = &*self.job;
        let mut sink = (rejoin.connect)(target, wish, &rejoin.ctx)?;
        let started = compatible(sink.capabilities(), &self.caps, video).and_then(|()| {
            if let Some(clock) = &self.clock {
                sink.set_clock(clock.clone());
            }
            sink.start(video, audio)
        });
        match started {
            Ok(()) => Ok(sink),
            Err(e) => {
                let _ = sink.stop();
                Err(e)
            }
        }
    }

    /// The receiver is connected, but the stream failed there with `e`: goes on
    /// in another way.
    fn start_elsewhere(
        &mut self,
        e: Error,
        video: &VideoInfo,
        audio: Option<&AudioInfo>,
    ) -> Result<()> {
        let Rejoin { ctx, .. } = self.job.rejoin.clone();
        let may_work = !ctx.stop.requested() && ways::another_may_work(&e);
        let Some((others, mut connected)) = self.others.take().filter(|_| may_work) else {
            return Err(e);
        };
        let failed = Way {
            protocol: self.job.target.protocol,
            how: How::Mirrors,
        };
        info!("{}: {failed} does not work: {e}", self.name);
        if !is_loss(&e) {
            others.put_last(&[failed], &ctx.storage);
        }
        if let State::Live { sink, .. } = &mut self.state {
            let _ = sink.stop();
        }
        let open = |t: &Target, _| Ok((t.clone(), self.open(t, video, audio)?));
        let Ok((target, sink)) = others.connect(open, &ctx) else {
            return Err(e);
        };
        for receiver in &mut connected.receivers {
            receiver.protocol = target.protocol;
        }
        ctx.events.emit(Event::Connected(connected));
        self.caps = sink.capabilities().clone();
        self.job = Arc::new(Job {
            name: self.name.clone(),
            target,
            rejoin: self.job.rejoin.clone(),
            wish: self.job.wish,
        });
        self.state = State::Live {
            sink,
            need_key: false,
        };
        Ok(())
    }

    /// Keeps the counts of a sink that ends.
    fn retire(&mut self, sink: &dyn Sink) {
        self.before = add(self.before, sink.video_progress());
        self.before.backlog = Duration::ZERO;
    }

    /// The receiver is out of reach: start reconnecting.
    fn lose(&mut self, e: Error) {
        let old = std::mem::replace(&mut self.state, State::Gone);
        let mut stopping = None;
        if let State::Live { sink, .. } = old {
            self.retire(&*sink);
            // Tell it we are done, if it still listens (a TEARDOWN can
            // take seconds on a receiver that does not answer).
            stopping = stop_detached(sink);
        }
        let Some((video, audio)) = self.media.clone() else {
            // Lost before it started: nothing to rejoin.
            return;
        };
        info!("lost {} ({e}); reconnecting…", self.name);
        self.job
            .rejoin
            .ctx
            .events
            .receiver(&self.name, ReceiverState::Lost, Some(&e));
        let (tx, rx) = mpsc::channel();
        let stop = self.job.rejoin.ctx.stop.part();
        let worker = Worker {
            job: self.job.clone(),
            clock: self.clock.clone(),
            caps: self.caps.clone(),
            video,
            audio,
            ctx: Ctx {
                stop: stop.clone(),
                ..self.job.rejoin.ctx.clone()
            },
            stopping,
            outcome: tx,
            last: e,
        };
        let spawned = std::thread::Builder::new()
            .name(format!("rejoin-{}", self.name))
            .spawn(move || worker.run());
        if let Err(e) = spawned {
            error!("{}: cannot reconnect: {e}", self.name);
            return;
        }
        self.state = State::Away {
            since: Instant::now(),
            outcome: rx,
            stop,
        };
    }
}

fn add(a: VideoProgress, b: VideoProgress) -> VideoProgress {
    VideoProgress {
        backlog: a.backlog.max(b.backlog),
        sent: a.sent + b.sent,
        bytes_sent: a.bytes_sent + b.bytes_sent,
        dropped: a.dropped + b.dropped,
        shown: a.shown.max(b.shown),
    }
}

/// Stops a sink on a thread of its own.
fn stop_detached(mut sink: Box<dyn Sink>) -> Option<JoinHandle<()>> {
    let name = sink.name().to_owned();
    let r = std::thread::Builder::new()
        .name(format!("rejoin-stop-{name}"))
        .spawn(move || {
            if let Err(e) = sink.stop() {
                debug!("{}: stop after the loss: {e}", sink.name());
            }
        });
    r.inspect_err(|e| debug!("{name}: cannot stop the lost sink: {e}"))
        .ok()
}

impl Sink for Rejoining {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &Capabilities {
        &self.caps
    }

    fn set_clock(&mut self, clock: SessionClock) {
        self.clock = Some(clock.clone());
        if let State::Live { sink, .. } = &mut self.state {
            sink.set_clock(clock);
        }
    }

    fn ahead(&self) -> Duration {
        match &self.state {
            State::Live { sink, .. } => sink.ahead(),
            _ => Duration::ZERO,
        }
    }

    fn start(&mut self, video: &VideoInfo, audio: Option<&AudioInfo>) -> Result<()> {
        let State::Live { sink, .. } = &mut self.state else {
            return Err(Error::protocol("rejoin: start after a loss"));
        };
        let mut started = sink.start(video, audio);
        if matches!(&started, Err(e) if e.code() == Some("record-closed")) && self.retry_record {
            self.retry_record = false;
            let _ = sink.stop();
            started = self.open(&self.job.target, video, audio).map(|sink| {
                self.state = State::Live {
                    sink,
                    need_key: false,
                }
            });
        }
        if let Err(e) = started {
            self.start_elsewhere(e, video, audio)?;
        }
        self.media = Some((video.clone(), audio.cloned()));
        Ok(())
    }

    fn push(&mut self, frame: &EncodedFrame) -> Result<SinkStatus> {
        let status = self.poll()?;
        let State::Live { sink, need_key } = &mut self.state else {
            return Ok(status);
        };
        let video = frame.track == TrackKind::Video;
        if *need_key && video && !frame.keyframe {
            return Ok(SinkStatus::Dropped);
        }
        let r = sink.push(frame);
        if video && matches!(r, Ok(SinkStatus::Accepted)) {
            *need_key = false;
        }
        match r {
            Err(e) if !self.job.rejoin.window.is_zero() && is_loss(&e) && self.media.is_some() => {
                self.lose(e);
                Ok(SinkStatus::Away)
            }
            other => other,
        }
    }

    /// Takes the worker's outcome, if there is one. `Err` once the worker gave
    /// up.
    fn poll(&mut self) -> Result<SinkStatus> {
        let (since, outcome, stop) = match &self.state {
            State::Live { .. } => return Ok(SinkStatus::Accepted),
            State::Away {
                since,
                outcome,
                stop,
            } => (since, outcome, stop),
            State::Gone => return Err(Error::closed(format!("{} is gone", self.name))),
        };
        let secs = since.elapsed().as_secs_f64();
        match outcome.try_recv() {
            Err(TryRecvError::Empty) => Ok(SinkStatus::Away),
            Ok(Outcome::Back(sink)) => {
                info!("{} back after {secs:.1} s", self.name);
                self.job
                    .rejoin
                    .ctx
                    .events
                    .receiver(&self.name, ReceiverState::Reconnected, None);
                self.state = State::Live {
                    sink,
                    need_key: true,
                };
                Ok(SinkStatus::Accepted)
            }
            Ok(Outcome::Taken) => {
                self.state = State::Gone;
                Ok(SinkStatus::Finished)
            }
            Ok(Outcome::GaveUp(e)) => {
                info!("gave up on {} after {secs:.1} s", self.name);
                self.state = State::Gone;
                let e = Error::new(
                    e.kind(),
                    format!("gave up reconnecting after {secs:.1} s: {e}"),
                );
                self.job
                    .rejoin
                    .ctx
                    .events
                    .receiver(&self.name, ReceiverState::GaveUp, Some(&e));
                Err(e)
            }
            Ok(Outcome::Incompatible(e)) => {
                error!(
                    "{} is back but cannot take the running stream ({e}); leaving it out",
                    self.name
                );
                self.state = State::Gone;
                Err(e)
            }
            // The session is about to end.
            Err(TryRecvError::Disconnected) if stop.requested() => Ok(SinkStatus::Away),
            Err(TryRecvError::Disconnected) => {
                self.state = State::Gone;
                Err(Error::process(format!(
                    "{}: reconnect thread died",
                    self.name
                )))
            }
        }
    }

    fn keyframe_need(&self) -> KeyframeNeed {
        match &self.state {
            State::Live { need_key: true, .. } => KeyframeNeed::Required,
            State::Live { sink, .. } => sink.keyframe_need(),
            // Nobody to send one to.
            State::Away { .. } | State::Gone => KeyframeNeed::None,
        }
    }

    fn video_progress(&self) -> VideoProgress {
        match &self.state {
            State::Live { sink, .. } => add(self.before, sink.video_progress()),
            State::Away { .. } | State::Gone => self.before,
        }
    }

    fn stop(&mut self) -> Result<()> {
        match std::mem::replace(&mut self.state, State::Gone) {
            State::Live { mut sink, .. } => {
                let r = sink.stop();
                self.retire(&*sink);
                r
            }
            State::Away { stop, .. } => {
                stop.request();
                Ok(())
            }
            State::Gone => Ok(()),
        }
    }
}

impl Drop for Rejoining {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

/// Connects a lost receiver again, on a thread of its own.
struct Worker {
    job: Arc<Job>,
    clock: Option<SessionClock>,
    /// The first connection's.
    caps: Capabilities,
    video: VideoInfo,
    audio: Option<AudioInfo>,
    /// Its stop ends the attempts.
    ctx: Ctx,
    /// The lost sink ends there.
    stopping: Option<JoinHandle<()>>,
    outcome: Sender<Outcome>,
    /// Why the last attempt (or the stream) failed.
    last: Error,
}

/// What one attempt came to.
enum Attempt {
    Back(Box<dyn Sink>),
    Failed(Error),
    Incompatible(Error),
}

impl Worker {
    fn run(mut self) {
        let job = self.job.clone();
        let deadline = Instant::now() + job.rejoin.window;
        let mut delay = job.rejoin.backoff.first;
        if let Some(stopping) = self.stopping.take() {
            // It has the port that a firewall lets in.
            join_until(stopping, Instant::now() + STOPS);
        }
        loop {
            if self.cancelled() {
                return;
            }
            match self.attempt() {
                Attempt::Back(mut sink) if self.cancelled() => {
                    let _ = sink.stop();
                    return;
                }
                _ if self.cancelled() => return,
                Attempt::Back(sink) => {
                    if let Err(mpsc::SendError(Outcome::Back(mut sink))) =
                        self.outcome.send(Outcome::Back(sink))
                    {
                        let _ = sink.stop();
                    }
                    return;
                }
                Attempt::Incompatible(e) => {
                    let _ = self.outcome.send(Outcome::Incompatible(e));
                    return;
                }
                Attempt::Failed(e) if e.code() == Some("taken") => {
                    debug!("{}: not again: {e}", job.name);
                    let _ = self.outcome.send(Outcome::Taken);
                    return;
                }
                Attempt::Failed(e) => {
                    debug!("{}: reconnecting: {e}", job.name);
                    self.last = e;
                }
            }
            let now = Instant::now();
            if now >= deadline {
                let _ = self.outcome.send(Outcome::GaveUp(self.last));
                return;
            }
            // The last attempt at the deadline.
            let until = (now + delay).min(deadline);
            while Instant::now() < until {
                if self.cancelled() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20).min(until - Instant::now()));
            }
            delay = job.rejoin.backoff.next(delay);
        }
    }

    fn cancelled(&self) -> bool {
        self.ctx.stop.requested()
    }

    fn attempt(&self) -> Attempt {
        let job = &self.job;
        let target = (job.rejoin.look_up)(&job.target);
        if target.addr != job.target.addr {
            debug!(
                "{}: now at {} (was {})",
                job.name, target.addr, job.target.addr
            );
        }
        let wish = Wish {
            again: true,
            ..job.wish
        };
        let mut sink = match (job.rejoin.connect)(&target, &wish, &self.ctx) {
            Ok(s) => s,
            Err(e) => return Attempt::Failed(e),
        };
        if let Err(e) = compatible(sink.capabilities(), &self.caps, &self.video) {
            let _ = sink.stop();
            return Attempt::Incompatible(e);
        }
        if let Some(c) = &self.clock {
            sink.set_clock(c.clone());
        }
        match sink.start(&self.video, self.audio.as_ref()) {
            Ok(()) => Attempt::Back(sink),
            Err(e) => {
                let _ = sink.stop();
                if e.kind() == ErrorKind::Unsupported {
                    Attempt::Incompatible(e)
                } else {
                    Attempt::Failed(e)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Profile, VideoCodec};
    use crate::util::ratio::Ratio;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    #[test]
    fn backoff_doubles_up_to_the_cap() {
        let b = Backoff::DEFAULT;
        let mut d = b.first;
        let mut seen = Vec::new();
        for _ in 0..8 {
            seen.push(d.as_secs());
            d = b.next(d);
        }
        assert_eq!(seen, [1, 2, 4, 8, 16, 30, 30, 30]);
    }

    /// A receiver may announce a port at which nobody listens, and be lost.
    #[test]
    fn connects_again_at_the_other_port_that_it_announces() {
        use crate::airplay::fake_mirror::{Behaviour, FakeMirror};
        let tv = FakeMirror::start(Behaviour::default());
        let mut device = crate::net::device::tests::lan_devices().remove(0);
        let raop = device.airplay.clone().unwrap();
        device.raop.insert(raop).endpoint.port = tv.addr.port();
        let nobody = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let target = Target::airplay(nobody.local_addr().unwrap(), Some(device));
        drop(nobody);
        let ctx = Ctx::new(crate::storage::Storage::memory());
        let rejoin = Rejoin::system(Duration::ZERO, &ctx);
        // The fake refuses this kind of pairing: it was there.
        let answer = (rejoin.connect)(&target, &WISH, &ctx).map(drop);
        assert_eq!(answer.unwrap_err().kind(), ErrorKind::Auth);
    }

    #[test]
    fn losses() {
        let io = Error::io("x", std::io::Error::other("reset"));
        assert!(is_loss(&io));
        assert!(is_loss(&Error::closed("control channel ended")));
        assert!(is_loss(&Error::timeout("no feedback")));
        assert!(!is_loss(&Error::malformed("avcC")));
        assert!(!is_loss(&Error::protocol("audio too late")));
        assert!(!is_loss(&Error::unsupported("codec")));
    }

    #[test]
    fn compatibility() {
        let caps = Capabilities {
            max_width: 1280,
            max_height: 720,
            max_fps: Ratio::integer(30),
            modes: Vec::new(),
            profile: Profile::High,
            audio_rate: None,
            max_bitrate_kbps: None,
            min_latency_ms: None,
        };
        let video = VideoInfo {
            codec: VideoCodec::H264,
            width: 1280,
            height: 720,
            fps: Ratio::new(30000, 1001),
            avcc: Vec::new(),
        };
        let tv = Capabilities {
            max_width: 1920,
            max_height: 1080,
            max_fps: Ratio::integer(60),
            ..caps.clone()
        };
        assert!(compatible(&caps, &tv, &video).is_ok());
        let big = VideoInfo {
            width: 1920,
            height: 1080,
            ..video.clone()
        };
        let e = compatible(&caps, &tv, &big).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Unsupported);
        assert!(e.to_string().contains("1920x1080"), "{e}");
        let fast = VideoInfo {
            fps: Ratio::integer(60),
            ..video.clone()
        };
        assert!(compatible(&caps, &tv, &fast).is_err());
        // A phone held upright was too tall from the start: the same TV
        // takes it again.
        let portrait = VideoInfo {
            width: 864,
            height: 1920,
            ..video.clone()
        };
        assert!(compatible(&tv, &tv, &portrait).is_ok());
        assert!(compatible(&caps, &tv, &portrait).is_err());
        let simple = Capabilities {
            profile: Profile::ConstrainedBaseline,
            ..caps.clone()
        };
        assert!(compatible(&simple, &caps, &video).is_err());
        assert!(compatible(&simple, &simple, &video).is_ok());
        // Receivers with fixed modes.
        let fixed = |fps: &[u32]| Capabilities {
            modes: fps
                .iter()
                .map(|&fps| Mode {
                    width: 1280,
                    height: 720,
                    fps,
                })
                .collect(),
            ..tv.clone()
        };
        let running = VideoInfo {
            fps: Ratio::integer(30),
            ..video
        };
        assert!(compatible(&fixed(&[60, 30]), &fixed(&[30]), &running).is_ok());
        assert!(compatible(&fixed(&[60]), &fixed(&[60, 30]), &running).is_err());
    }

    use crate::airplay::fake_mirror::{Behaviour, FakeMirror};
    use crate::airplay::session::MirrorOptions;
    use crate::cast::fake::FakeCast;
    use crate::session::contract;

    const WISH: Wish = Wish {
        latency_ms: None,
        audio: true,
        explicit_size: false,
        again: false,
    };

    /// Connects `fake` (again) without pairing.
    fn rejoin_to(fake: &Arc<FakeMirror>, window: Duration) -> Rejoin {
        let ctx = Ctx::new(crate::storage::Storage::memory());
        let mut rejoin = Rejoin::system(window, &ctx);
        rejoin.backoff.first = Duration::from_millis(50);
        let fake = fake.clone();
        rejoin.connect = Arc::new(move |target, wish, _| {
            let opts = MirrorOptions {
                feedback_timeout: Duration::from_millis(2500),
                ..wish.into()
            };
            let sink = crate::airplay::sink::connect_with("fake".into(), &opts, |_| {
                let socket = std::net::TcpStream::connect(target.addr)?;
                Ok((
                    crate::net::rtsp::RtspClient::new(socket),
                    target.addr,
                    fake.secret.clone(),
                    true,
                ))
            })?;
            Ok(Box::new(sink))
        });
        rejoin
    }

    fn video_info(width: u32, height: u32) -> VideoInfo {
        VideoInfo {
            codec: VideoCodec::H264,
            width,
            height,
            fps: Ratio::integer(30),
            avcc: crate::util::vectors::load("airplay-mirror/video.txt")
                .into_iter()
                .find(|v| v.name() == "avcC record for codec packet")
                .unwrap()
                .hex("payload"),
        }
    }

    fn keyframe(pts: u64) -> EncodedFrame {
        EncodedFrame {
            track: TrackKind::Video,
            pts,
            keyframe: true,
            data: vec![0, 0, 0, 2, 0x65, 0x88].into(),
        }
    }

    /// Whoever comes back needs what the lost sink had, such as its port.
    #[test]
    fn the_lost_sink_ends_before_there_is_another() {
        struct Lossy(Capabilities, Arc<AtomicBool>);
        impl Sink for Lossy {
            fn name(&self) -> &str {
                "TV"
            }
            fn capabilities(&self) -> &Capabilities {
                &self.0
            }
            fn set_clock(&mut self, _: SessionClock) {}
            fn start(&mut self, _: &VideoInfo, _: Option<&AudioInfo>) -> Result<()> {
                Ok(())
            }
            fn push(&mut self, _: &EncodedFrame) -> Result<SinkStatus> {
                Err(Error::closed("lost"))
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
        impl Drop for Lossy {
            fn drop(&mut self) {
                std::thread::sleep(Duration::from_millis(200));
                self.1.store(true, Ordering::Release);
            }
        }

        let fake = Arc::new(FakeMirror::start(Behaviour::default()));
        let target = Target::airplay(fake.addr, None);
        let mut rejoin = rejoin_to(&fake, Duration::from_secs(30));
        let caps = (rejoin.connect)(&target, &WISH, &rejoin.ctx).unwrap();
        let caps = caps.capabilities().clone();
        let ended = Arc::new(AtomicBool::new(false));
        let first = Box::new(Lossy(caps, ended.clone()));
        rejoin.connect = Arc::new(move |_, _, _| match ended.load(Ordering::Acquire) {
            true => Err(Error::closed("over").with_code("taken")),
            false => panic!("too early"),
        });
        let mut sink = wrap(&target, Ok(first), &rejoin, &WISH).unwrap();
        sink.start(&video_info(320, 180), None).unwrap();
        push_until_finished(&mut sink);
    }

    /// Pushes keyframes until the session is over.
    fn push_until_finished(sink: &mut dyn Sink) {
        let t0 = Instant::now();
        while sink.push(&keyframe(0)).unwrap() != SinkStatus::Finished {
            assert!(t0.elapsed() < Duration::from_secs(20));
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// A phone's picture is taller than the TV asks for. The TV takes it
    /// again after it was away, and the counts go on.
    #[test]
    fn an_oversized_stream_comes_back() {
        let fake = Arc::new(FakeMirror::start(Behaviour {
            nack_after: None,
            ..Behaviour::default()
        }));
        let target = Target::airplay(fake.addr, None);
        let mut rejoin = rejoin_to(&fake, Duration::from_secs(30));
        let first = (rejoin.connect)(&target, &WISH, &rejoin.ctx);
        let again = Arc::new(AtomicBool::new(false));
        let (connect, seen) = (rejoin.connect, again.clone());
        rejoin.connect = Arc::new(move |target, wish, ctx| {
            seen.store(wish.again, Ordering::Release);
            connect(target, wish, ctx)
        });
        let mut sink = wrap(&target, first, &rejoin, &WISH).unwrap();
        sink.start(&video_info(864, 1920), None).unwrap();
        let t0 = Instant::now();
        let mut pts = 0;
        // Pushes keyframes until `session` got one.
        let mut reach = |session| loop {
            assert!(t0.elapsed() < Duration::from_secs(30), "session {session}");
            pts += 3000;
            sink.push(&keyframe(pts)).unwrap();
            if fake.rec().video.iter().any(|p| p.session == session) {
                return sink.video_progress().sent;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        reach(0);
        let before = reach(0);
        fake.vanish();
        assert!(reach(1) >= before);
        assert!(again.load(Ordering::Acquire));
        sink.stop().unwrap();
        let received = fake.rec().video.iter().filter(|p| p.kind == 0).count();
        assert!(sink.video_progress().sent >= received as u64);
    }

    /// Somebody uses the receiver for something else by the time it is back:
    /// it is left alone, and the session is over.
    #[test]
    fn a_receiver_that_was_taken_over_is_left_alone() {
        let fake = Arc::new(FakeMirror::start(Behaviour::default()));
        let target = Target::airplay(fake.addr, None);
        let mut rejoin = rejoin_to(&fake, Duration::from_secs(30));
        let first = (rejoin.connect)(&target, &WISH, &rejoin.ctx);
        let attempts = Arc::new(AtomicU32::new(0));
        let count = attempts.clone();
        rejoin.connect = Arc::new(move |_, wish, _| {
            assert!(wish.again);
            count.fetch_add(1, Ordering::Relaxed);
            Err(Error::closed("another app").with_code("taken"))
        });
        let mut sink = wrap(&target, first, &rejoin, &WISH).unwrap();
        sink.start(&video_info(320, 180), None).unwrap();
        fake.vanish();
        push_until_finished(&mut sink);
        assert_eq!(attempts.load(Ordering::Relaxed), 1);
    }

    /// Shows pictures on `tv`, which can be lost.
    fn cast_to(tv: &FakeCast) -> Box<dyn Sink> {
        let ctx = Ctx::new(crate::storage::Storage::memory());
        let mut rejoin = Rejoin::system(Duration::from_secs(60), &ctx);
        rejoin.look_up = Arc::new(|target| {
            std::thread::sleep(Duration::from_millis(1500));
            target.clone()
        });
        let first = (rejoin.connect)(&tv.target(), &WISH, &ctx);
        let mut sink = wrap(&tv.target(), first, &rejoin, &WISH).unwrap();
        sink.start(&video_info(1920, 1080), None).unwrap();
        Box::new(sink)
    }

    /// Pushes keyframes until `done`, for 20 s at most. The receiver must not
    /// end the session.
    fn push_until(sink: &mut dyn Sink, mut done: impl FnMut(SinkStatus) -> bool) {
        let t0 = Instant::now();
        loop {
            assert!(t0.elapsed() < Duration::from_secs(20));
            std::thread::sleep(Duration::from_millis(20));
            let status = sink.push(&keyframe(t0.elapsed().as_micros() as u64 * 9 / 100));
            let status = status.unwrap();
            assert_ne!(status, SinkStatus::Finished);
            if done(status) {
                return;
            }
        }
    }

    fn launches(tv: &FakeCast) -> usize {
        let log = &tv.state().log;
        log.iter().filter(|l| l.starts_with("LAUNCH")).count()
    }

    /// The old connection still works and ends the app, which takes the TV so
    /// long that the new one finds it there.
    #[test]
    fn a_cast_receiver_that_was_not_heard_comes_back() {
        let tv = FakeCast::default();
        tv.state().stop_time = Duration::from_millis(2500);
        let mut sink = cast_to(&tv);
        tv.state().network.mute = true;
        push_until(&mut *sink, |status| status == SinkStatus::Away);
        tv.state().network.mute = false;
        push_until(&mut *sink, |status| status == SinkStatus::Accepted);
        assert_eq!(launches(&tv), 2);
        tv.state().stop_time = Duration::ZERO;
        sink.stop().unwrap();
        assert_eq!(tv.state().runs(), None);
    }

    /// Else it would start its app after the end, and end that of the next
    /// session.
    #[test]
    fn an_attempt_under_way_ends_with_the_session() {
        let tv = FakeCast::default();
        let mut sink = cast_to(&tv);
        contract::Screen::vanish(&tv);
        std::thread::sleep(Duration::from_millis(100));
        contract::Renderer::come_back(&tv);
        tv.state().launch_time = Duration::from_secs(3);
        push_until(&mut *sink, |_| launches(&tv) == 2);
        sink.stop().unwrap();
        let mut next = cast_to(&tv);
        let t0 = Instant::now();
        push_until(&mut *next, |_| t0.elapsed() > Duration::from_secs(4));
        assert_eq!(launches(&tv), 3);
        next.stop().unwrap();
    }

    #[test]
    fn record_eof_restarts_setup_once() {
        for audio in [true, false] {
            let receiver = Arc::new(FakeMirror::start(Behaviour {
                close_first_record: true,
                ..Behaviour::default()
            }));
            let target = Target::airplay(receiver.addr, None);
            let wish = Wish { audio, ..WISH };
            let rejoin = rejoin_to(&receiver, Duration::ZERO);
            let first = (rejoin.connect)(&target, &wish, &rejoin.ctx);
            let mut sink = wrap(&target, first, &rejoin, &wish).unwrap();
            sink.start(&video_info(320, 180), None).unwrap();
            sink.stop().unwrap();
            assert_eq!(
                receiver
                    .rec()
                    .requests
                    .iter()
                    .filter(|r| r.starts_with("RECORD "))
                    .count(),
                2
            );
        }
    }
}
