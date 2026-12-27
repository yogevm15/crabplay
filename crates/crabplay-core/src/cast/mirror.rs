//! `CastSink`: the screen on a Cast receiver, by its built-in mirroring app.
//!
//! [`connect`] launches the app and agrees on the streams with it, so what it
//! takes is known before the encoder starts. The threads:
//!
//! - `cast-control`: listens to the control connection, and ends the app;
//! - `cast-send`: sends the packets of both streams, evenly;
//! - `cast-receive`: takes in what the receiver says about them;
//! - `cast-sound`: encodes the sound ([`sound`]).
//!
//! [`Sink::push`] only queues.
//!
//! Timing: one clock counts both timestamps, and the receiver is told what
//! they mean. It shows everything the agreed delay after its capture. That
//! delay is ours to choose: it has to be enough to send lost packets again,
//! so a network that turns out to need more gets more the next time.
//!
//! Sources: openscreen (BSD-3-Clause) `cast/streaming/`; Chromium
//! (BSD-3-Clause) `components/mirroring/service/`, `media/cast/`.

use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::json;

use super::channel::is_timeout;
use super::flight::{Frame, Track};
use super::live::LiveSink;
use super::offer::{self, Answer, Stream};
use super::proto::namespace;
use super::rtcp;
use super::rtp::Packetizer;
use super::session::{taken, Session, STEP};
use super::sound::{self, Timeline};
use crate::crypto::ring::random_array;
use crate::ctx::Ctx;
use crate::error::{Error, ErrorKind, Result};
use crate::media::clock::{SessionClock, SinkClock, Tolerance};
use crate::media::h264::AvcConfig;
use crate::media::opus;
use crate::media::ts::annex_b;
use crate::net::target::Target;
use crate::storage::{Memory, Storage};
use crate::types::{
    AudioInfo, Capabilities, EncodedFrame, KeyframeNeed, Profile, Sink, SinkStatus, TrackKind,
    VideoInfo, VideoProgress, Wish, VIDEO_CLOCK_RATE,
};
use crate::util::ratio::Ratio;
use crate::util::thread::join_until;

/// Google's app that shows another device's screen.
const MIRRORING: &str = "0F5096E8";

/// How long the app may take to answer an offer.
const ANSWER: Duration = Duration::from_secs(10);
/// How often the app may close before it answers. On some TVs it does so when
/// it is the first thing to run.
const LAUNCHES: u32 = 3;
/// How long the receiver may say nothing about what it gets.
const SILENCE: Duration = Duration::from_secs(10);

/// The playout delays in ms, from the one for a good network on. Receivers
/// were seen to work with far less, and Chrome uses 200.
const DELAYS: [u32; 3] = [120, 200, 400];
/// The least that is asked for.
const MIN_DELAY: u32 = 20;
/// The key in the [`Memory`] for the delay that a receiver needs.
const DELAY: &str = "cast.delay";

/// Packets go out in bursts: so many at most, so often. That is 24 Mbit/s,
/// more than any stream needs and less than what overruns a Wi-Fi queue.
const BURST: usize = 21;
const BURST_INTERVAL: Duration = Duration::from_millis(10);
/// How long a send may wait for the network's queue.
const SEND_TIMEOUT: Duration = Duration::from_millis(100);
const RECEIVE_TIMEOUT: Duration = Duration::from_millis(100);

/// How long `stop` waits for the threads, that is for the app to end.
const STOP_JOIN: Duration = Duration::from_millis(2500);

/// Connects a receiver that shows a picture that is made here.
pub fn connect(target: &Target, wish: &Wish, ctx: &Ctx) -> Result<Box<dyn Sink>> {
    let mut session = Session::connect(target, ctx)?;
    if wish.again && session.is_taken() {
        let e = Error::closed("the receiver was switched off, or shows something else");
        return Err(e.with_code("taken"));
    }
    let e = match CastSink::connect(&mut session, target, wish, ctx) {
        Ok(mut sink) => {
            let shared = sink.shared.clone();
            let control = move || follow(session, &shared);
            sink.threads.push(spawn("cast-control", control)?);
            return Ok(Box::new(sink));
        }
        Err(e) => e,
    };
    if e.kind() == ErrorKind::Unsupported {
        info!("cast: {}: {e}", target.label());
        session.end_running(MIRRORING)?;
        return Ok(Box::new(LiveSink::connect(session, target, wish.audio)?));
    }
    if let Err(e) = session.stop_app() {
        debug!("cast: {}: {e}", target.label());
    }
    Err(e)
}

/// Runs the app, and agrees with it on the streams to send.
fn agree(session: &mut Session, sound: bool, delay_ms: u32) -> Result<(Answer, Vec<Stream>)> {
    // Someone else's cannot be shared, and one of ours is left over from a
    // session that broke off.
    session.end_running(MIRRORING)?;
    for _ in 0..LAUNCHES {
        session.launch(MIRRORING)?;
        session.wait_app(MIRRORING)?;
        if !session.app_knows(namespace::WEBRTC) {
            break;
        }
        if let Some(agreed) = negotiate(session, sound, delay_ms)? {
            return Ok(agreed);
        }
        if !session.is_idle() {
            return Err(taken());
        }
        debug!("cast: the app closed at once");
    }
    Err(Error::unsupported(
        "the receiver cannot show another screen",
    ))
}

/// Offers streams to the app; `None` if it closes.
fn negotiate(
    session: &mut Session,
    sound: bool,
    delay_ms: u32,
) -> Result<Option<(Answer, Vec<Stream>)>> {
    // One that knows the profile may refuse it, and yet decode it.
    for (number, profile) in [(1, true), (2, false)] {
        let mut streams = Vec::new();
        if sound {
            streams.push(Stream::new(TrackKind::Audio)?);
        }
        streams.push(Stream::new(TrackKind::Video)?);
        let offer = json!({
            "type": "OFFER",
            "seqNum": number,
            "offer": offer::offer(&streams, delay_ms, profile),
        });
        session.tell_app(namespace::WEBRTC, &offer)?;
        let why = match answer(session, number)? {
            None => return Ok(None),
            Some(Err(why)) => why,
            Some(Ok(answer)) => {
                let chosen = |(i, stream)| answer.chosen.contains(&i).then_some(stream);
                let streams = streams.into_iter().enumerate().filter_map(chosen);
                let streams: Vec<Stream> = streams.collect();
                if streams.iter().any(|s| s.kind == TrackKind::Video) {
                    return Ok(Some((answer, streams)));
                }
                "no picture".into()
            }
        };
        debug!("cast: the receiver refuses the offer: {why}");
    }
    Err(Error::unsupported("the receiver does not take the picture"))
}

/// The answer to the offer `number`, or why there is none; `None` if the app
/// closes.
fn answer(session: &mut Session, number: u64) -> Result<Option<Result<Answer, String>>> {
    let until = Instant::now() + ANSWER;
    while Instant::now() < until {
        session.check_stop()?;
        let said = session.receive(STEP)?;
        if !session.has_app() {
            return Ok(None);
        }
        let answers = |said: &super::session::Said| {
            said.namespace == namespace::WEBRTC
                && said.kind() == "ANSWER"
                && said.payload["seqNum"].as_u64() == Some(number)
        };
        if let Some(said) = said.filter(answers) {
            return Ok(Some(Answer::parse(&said.payload)));
        }
    }
    Err(Error::timeout("the receiver does not answer"))
}

/// The playout delay that suits a receiver's network, as far as earlier
/// sessions showed.
struct DelayMemory {
    storage: Storage,
    ids: Vec<String>,
}

impl DelayMemory {
    fn load(&self) -> u32 {
        let memory = Memory::load(&self.storage);
        let known = memory.get(&self.ids, DELAY).and_then(|ms| ms.parse().ok());
        known.filter(|ms| DELAYS.contains(ms)).unwrap_or(DELAYS[0])
    }

    /// Takes in how a session with the delay `ms` went: of `frames`, so many
    /// came `late`.
    fn learn(&self, ms: u32, frames: u64, late: u64) {
        let next = next_delay(ms, frames, late);
        if next == ms || self.ids.is_empty() {
            return;
        }
        debug!("cast: {late} of {frames} pictures were late; {next} ms the next time");
        let value = next.to_string();
        if let Err(e) = Memory::set(&self.storage, &self.ids, DELAY, Some(&value)) {
            debug!("cast: {e}");
        }
    }
}

/// The delay after a session with the delay `ms`. A few late pictures are
/// what every Wi-Fi has. Less is only tried after a long good session, as a
/// bad one that follows is the user's to watch.
fn next_delay(ms: u32, frames: u64, late: u64) -> u32 {
    let Some(i) = DELAYS.iter().position(|&d| d == ms) else {
        return ms;
    };
    let ten_minutes = 10 * 60 * 24;
    if late > 30 && late * 50 > frames {
        DELAYS[(i + 1).min(DELAYS.len() - 1)]
    } else if frames > ten_minutes && late * 500 < frames {
        DELAYS[i.saturating_sub(1)]
    } else {
        ms
    }
}

/// Both streams, and what is known about the network.
struct Link {
    video: Track,
    audio: Option<Track>,
    /// Known with the first picture; nothing is sent before.
    timeline: Option<Timeline>,
    last_picture: u64,
    delay: Duration,
    /// How long a packet and its answer take.
    round_trip: Duration,
    /// When the receiver last said something, or was first sent something.
    heard: Option<Instant>,
    /// It said something about the streams.
    answered: bool,
    /// When the last burst began, and how many packets it still has.
    burst: (Instant, usize),
    closed: bool,
}

impl Link {
    fn new(streams: Vec<Stream>, to: SocketAddr, delay: Duration) -> Result<Link> {
        let (mut video, mut audio) = (None, None);
        for stream in streams {
            let track = match stream.kind {
                TrackKind::Video => &mut video,
                TrackKind::Audio => &mut audio,
            };
            let sequence = u16::from_be_bytes(random_array()?);
            let packetizer = Packetizer::new(stream, to.is_ipv6(), sequence);
            *track = Some(Track::new(packetizer, delay));
        }
        Ok(Link {
            video: video.ok_or_else(|| Error::unsupported("cast: no picture"))?,
            audio,
            timeline: None,
            last_picture: 0,
            delay,
            round_trip: Duration::ZERO,
            heard: None,
            answered: false,
            burst: (Instant::now(), BURST),
            closed: false,
        })
    }

    /// Adds the packets to send now to `batch`: first what the receiver needs
    /// for its clock, then sound, which is little.
    fn collect(&mut self, now: Instant, batch: &mut Vec<Vec<u8>>) {
        let Some(timeline) = self.timeline else {
            return;
        };
        self.heard.get_or_insert(now);
        let rtt = self.round_trip;
        for track in self.audio.iter_mut().chain([&mut self.video]) {
            track.drop_late(now);
            let timestamp = timeline.ticks(now, track.rate()) as u32;
            batch.extend(track.report(now, timestamp, self.answered));
        }
        if now.duration_since(self.burst.0) >= BURST_INTERVAL {
            self.burst = (now, BURST);
        }
        while self.burst.1 > 0 {
            let sound = self.audio.as_mut().and_then(|a| a.next_packet(now, rtt));
            let Some(packet) = sound.or_else(|| self.video.next_packet(now, rtt)) else {
                break;
            };
            batch.push(packet);
            self.burst.1 -= 1;
        }
    }

    /// Takes in a packet from the receiver.
    fn receive(&mut self, packet: &[u8], now: Instant) {
        let rtt = self.round_trip;
        for track in self.audio.iter_mut().chain([&mut self.video]) {
            let Some(said) = track.receive(packet, now, rtt) else {
                continue;
            };
            self.heard = Some(now);
            self.answered = true;
            if let Some((report, since)) = said.report.filter(|(report, _)| *report != 0) {
                let took = ((rtcp::ntp(now) >> 16) as u32)
                    .wrapping_sub(report)
                    .wrapping_sub(since);
                // Clocks are not exact: it may even seem to be negative.
                let took = Duration::from_secs_f64(f64::from((took as i32).max(0)) / 65536.0);
                self.round_trip = smooth(self.round_trip, took.min(self.delay));
            }
        }
    }
}

/// The round trip after one took `new`: it follows quickly when the network
/// gets worse, and slowly when it seems to get better.
fn smooth(old: Duration, new: Duration) -> Duration {
    if old.is_zero() {
        new
    } else if new > old {
        (old + new) / 2
    } else {
        (old * 7 + new) / 8
    }
}

/// What the sink and its threads share.
struct Shared {
    link: Mutex<Link>,
    /// There is something to send.
    cond: Condvar,
    ending: Ending,
}

impl Shared {
    fn link(&self) -> MutexGuard<'_, Link> {
        self.link.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// How a session ends, for the threads of a sink.
#[derive(Default)]
pub struct Ending {
    /// How it ended, unless we ended it.
    how: Mutex<Option<Result<SinkStatus>>>,
    stopping: AtomicBool,
}

impl Ending {
    /// It ended, or cannot go on. What comes first counts.
    pub fn end(&self, how: Result<SinkStatus>) {
        if !self.stopping() {
            let mut ended = self.how.lock().unwrap_or_else(|e| e.into_inner());
            ended.get_or_insert(how);
        }
    }

    /// What the next push returns because of that.
    pub fn take(&self) -> Option<Result<SinkStatus>> {
        self.how.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    /// Has the threads end.
    pub fn stop(&self) {
        self.stopping.store(true, Ordering::Release);
    }

    pub fn stopping(&self) -> bool {
        self.stopping.load(Ordering::Acquire)
    }
}

/// Listens to the control connection until the app is gone, or ends it.
fn follow(mut session: Session, shared: &Shared) {
    while !shared.ending.stopping() {
        if let Err(e) = session.receive(STEP) {
            shared.ending.end(Err(e));
            return;
        }
        if !session.has_app() {
            // On some TVs, the first app after standby closes at once.
            let began = shared.link().answered || !session.is_idle();
            shared.ending.end(match began {
                true => Ok(SinkStatus::Finished),
                false => Err(Error::closed("cast: the app closed at once")),
            });
            return;
        }
    }
    if let Err(e) = session.stop_app() {
        debug!("cast: stop: {e}");
    }
}

fn open_socket(to: SocketAddr) -> std::io::Result<UdpSocket> {
    let any: SocketAddr = match to {
        SocketAddr::V4(_) => ([0; 4], 0).into(),
        SocketAddr::V6(_) => ([0; 16], 0).into(),
    };
    let socket = UdpSocket::bind(any)?;
    // It takes nothing from anybody else then.
    socket.connect(to)?;
    socket.set_write_timeout(Some(SEND_TIMEOUT))?;
    socket.set_read_timeout(Some(RECEIVE_TIMEOUT))?;
    Ok(socket)
}

fn send(shared: &Shared, socket: &UdpSocket) {
    let mut batch = Vec::new();
    loop {
        {
            let mut link = shared.link();
            loop {
                if link.closed {
                    return;
                }
                let now = Instant::now();
                link.collect(now, &mut batch);
                if !batch.is_empty() {
                    break;
                }
                if link.heard.is_some_and(|t| now.duration_since(t) > SILENCE) {
                    let e = Error::timeout("cast: the receiver says nothing about what it gets");
                    shared.ending.end(Err(e));
                }
                let waited = shared.cond.wait_timeout(link, BURST_INTERVAL);
                link = waited.unwrap_or_else(|e| e.into_inner()).0;
            }
        }
        for packet in batch.drain(..) {
            // One that the network does not take is lost, as others are.
            if let Err(e) = socket.send(&packet) {
                trace!("cast: send: {e}");
            }
        }
    }
}

fn receive(shared: &Shared, socket: &UdpSocket) {
    let mut buf = [0; 2048];
    while !shared.ending.stopping() {
        match socket.recv(&mut buf) {
            Ok(n) => {
                shared.link().receive(&buf[..n], Instant::now());
                shared.cond.notify_one();
            }
            Err(e) if is_timeout(&e) => {}
            // Nobody listens there. The app says so if it is gone.
            Err(_) => std::thread::sleep(BURST_INTERVAL),
        }
    }
}

pub fn spawn(name: &str, f: impl FnOnce() + Send + 'static) -> Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name(name.into())
        .spawn(f)
        .map_err(|e| Error::io(format!("spawn {name}"), e))
}

struct CastSink {
    name: String,
    caps: Capabilities,
    delay_ms: u32,
    /// Unless the user chose the delay, or the receiver is lost.
    memory: Option<DelayMemory>,
    shared: Arc<Shared>,
    socket: UdpSocket,
    threads: Vec<JoinHandle<()>>,
    clock: SinkClock,
    /// What [`Sink::start`] got.
    config: Option<AvcConfig>,
    audio: AudioInfo,
    /// To the thread that encodes the sound, once there is a picture.
    sound: Option<sound::Input>,
    stopped: bool,
}

impl CastSink {
    fn connect(session: &mut Session, target: &Target, wish: &Wish, ctx: &Ctx) -> Result<CastSink> {
        let ids = target.receiver.as_ref().map(|r| r.ids());
        let memory = DelayMemory {
            storage: ctx.storage.clone(),
            ids: ids.unwrap_or_default(),
        };
        let delay_ms = wish.latency_ms.unwrap_or_else(|| memory.load());
        let delay_ms = delay_ms.max(MIN_DELAY);
        let (answer, streams) = agree(session, wish.audio, delay_ms)?;
        let modes = answer.modes();
        let largest = modes.first();
        let largest =
            *largest.ok_or_else(|| Error::unsupported("the receiver's picture is too small"))?;
        let mut to = target.addr;
        to.set_port(answer.port.get());
        let socket = open_socket(to).map_err(|e| Error::io("cast: UDP", e))?;
        let link = Link::new(streams, to, Duration::from_millis(delay_ms.into()))?;
        let name = target.label();
        info!(
            "cast: {name}: {}x{}@{}, {delay_ms} ms{}",
            largest.width,
            largest.height,
            answer.max_fps,
            match link.audio {
                Some(_) => "",
                None => ", no sound",
            }
        );
        let caps = Capabilities {
            max_width: largest.width,
            max_height: largest.height,
            max_fps: Ratio::integer(answer.max_fps),
            modes,
            profile: Profile::High,
            audio_rate: link.audio.as_ref().map(|_| opus::SAMPLE_RATE),
            max_bitrate_kbps: Some(answer.max_kbps),
            min_latency_ms: Some(delay_ms),
        };
        Ok(CastSink {
            name,
            caps,
            delay_ms,
            memory: wish.latency_ms.is_none().then_some(memory),
            shared: Arc::new(Shared {
                link: Mutex::new(link),
                cond: Condvar::new(),
                ending: Ending::default(),
            }),
            socket,
            threads: Vec::new(),
            clock: SinkClock::private(Tolerance::DEFAULT),
            config: None,
            audio: AudioInfo {
                sample_rate: opus::SAMPLE_RATE,
                channels: 2,
            },
            sound: None,
            stopped: false,
        })
    }

    fn push_video(&mut self, frame: &EncodedFrame) -> Result<SinkStatus> {
        let config = self.config.as_ref();
        let config = config.ok_or_else(|| Error::protocol("cast: push before start"))?;
        let now = Instant::now();
        let captured = self.clock.instant(frame.pts, VIDEO_CLOCK_RATE, now);
        let mut data = Vec::with_capacity(frame.data.len() + 128);
        let keyframe = annex_b(&frame.data, config, &mut data)?;

        let mut link = self.shared.link();
        let first = link.timeline.is_none();
        if first && !keyframe {
            return Ok(SinkStatus::Dropped);
        }
        let timeline = *link.timeline.get_or_insert(Timeline { first: captured });
        let timestamp = timeline.ticks(captured, VIDEO_CLOCK_RATE);
        let timestamp = timestamp.max(link.last_picture + 1);
        let frame = Frame {
            data,
            keyframe,
            timestamp: timestamp as u32,
            captured,
        };
        if !link.video.push(frame, now) {
            return Ok(SinkStatus::Dropped);
        }
        link.last_picture = timestamp;
        let sound = first && link.audio.is_some();
        drop(link);
        self.shared.cond.notify_one();
        if sound {
            self.start_sound(timeline)?;
        }
        Ok(SinkStatus::Accepted)
    }

    fn start_sound(&mut self, timeline: Timeline) -> Result<()> {
        let shared = self.shared.clone();
        let mut encoder = opus::Encoder::new()?;
        let output = move |timestamp: u64, pcm: &[i16]| {
            let frame = Frame {
                data: encoder.encode(pcm)?,
                keyframe: true,
                timestamp: (timestamp - u64::from(opus::DELAY)) as u32,
                captured: timeline.instant(timestamp, opus::SAMPLE_RATE),
            };
            if let Some(audio) = &mut shared.link().audio {
                audio.push(frame, Instant::now());
            }
            shared.cond.notify_one();
            Ok(())
        };
        // What is left of the delay is for the network.
        let patience = Duration::from_millis(self.delay_ms.into()) * 3 / 4;
        let output = Box::new(output);
        let (input, thread) = sound::start(&self.audio, timeline, opus::FRAME, patience, output)?;
        self.threads.push(thread);
        self.sound = Some(input);
        Ok(())
    }

    fn push_audio(&mut self, frame: &EncodedFrame) -> SinkStatus {
        if self.caps.audio_rate.is_none() {
            return SinkStatus::Dropped;
        }
        let Some(sound) = &self.sound else {
            return SinkStatus::AudioPreroll;
        };
        let captured = self.clock.instant(frame.pts, sound.rate, Instant::now());
        sound.push(captured, frame)
    }
}

impl Sink for CastSink {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &Capabilities {
        &self.caps
    }

    fn set_clock(&mut self, clock: SessionClock) {
        self.clock = SinkClock::shared(clock);
    }

    fn start(&mut self, video: &VideoInfo, audio: Option<&AudioInfo>) -> Result<()> {
        if self.config.is_some() {
            return Err(Error::protocol("cast: sink already started"));
        }
        self.config = Some(AvcConfig::parse(&video.avcc)?);
        if let Some(audio) = audio {
            self.audio.clone_from(audio);
        }
        let socket = self.socket.try_clone();
        let socket = socket.map_err(|e| Error::io("cast: clone UDP", e))?;
        let shared = self.shared.clone();
        let receive = move || receive(&shared, &socket);
        self.threads.push(spawn("cast-receive", receive)?);
        let socket = self.socket.try_clone();
        let socket = socket.map_err(|e| Error::io("cast: clone UDP", e))?;
        let shared = self.shared.clone();
        let send = move || send(&shared, &socket);
        self.threads.push(spawn("cast-send", send)?);
        Ok(())
    }

    fn push(&mut self, frame: &EncodedFrame) -> Result<SinkStatus> {
        if let Some(how) = self.shared.ending.take() {
            if how.is_err() {
                // It may be connected again, and the delay of a session does
                // not change in the middle of it.
                self.memory = None;
            }
            return how;
        }
        match frame.track {
            TrackKind::Video => self.push_video(frame),
            TrackKind::Audio => Ok(self.push_audio(frame)),
        }
    }

    fn keyframe_need(&self) -> KeyframeNeed {
        self.shared.link().video.keyframe_need()
    }

    fn video_progress(&self) -> VideoProgress {
        let link = self.shared.link();
        VideoProgress {
            shown: link.heard,
            ..link.video.progress(Instant::now(), link.round_trip)
        }
    }

    fn stop(&mut self) -> Result<()> {
        if std::mem::replace(&mut self.stopped, true) {
            return Ok(());
        }
        self.sound = None;
        self.shared.ending.stop();
        let (frames, late) = {
            let mut link = self.shared.link();
            link.closed = true;
            debug!("cast: {}: round trip {:?}", self.name, link.round_trip);
            link.video.result()
        };
        self.shared.cond.notify_one();
        let deadline = Instant::now() + STOP_JOIN;
        for thread in self.threads.drain(..) {
            join_until(thread, deadline);
        }
        if let Some(memory) = &self.memory {
            memory.learn(self.delay_ms, frames, late);
        }
        debug!("cast: {}: stopped; {late} of {frames} late", self.name);
        Ok(())
    }
}

impl Drop for CastSink {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cast::fake::FakeCast;
    use crate::cast::fake_mirror::Network;
    use crate::media::clock::MediaClock;
    use crate::session::contract::{self, Arrival, Screen};
    use crate::types::{Mode, VideoCodec, PCM_FRAME};
    use crate::util::vectors;

    #[test]
    fn keeps_the_contract() {
        contract::sink(FakeCast::tv);
    }

    const FRAME: Duration = Duration::from_millis(33);
    /// What a receiver shows when nobody uses it.
    const HOME: &str = "E8C28D3C";
    const STEREO: AudioInfo = AudioInfo {
        sample_rate: 44_100,
        channels: 2,
    };

    fn wish() -> Wish {
        Wish {
            latency_ms: None,
            audio: true,
            explicit_size: false,
            again: false,
        }
    }

    fn picture(n: u32, keyframe: bool) -> EncodedFrame {
        const BYTES: u32 = 5000;
        let mut data = BYTES.to_be_bytes().to_vec();
        data.push(if keyframe { 0x65 } else { 0x41 });
        data.resize(BYTES as usize + 4, 0xa5);
        EncodedFrame {
            track: TrackKind::Video,
            pts: u64::from(n) * 33 * 90,
            keyframe,
            data: data.into(),
        }
    }

    /// A session that sends a picture every 33 ms.
    struct Show {
        sink: Box<dyn Sink>,
        epoch: Instant,
        pictures: u32,
        accepted: u32,
        keyframes: u32,
    }

    impl Show {
        fn start(sink: Box<dyn Sink>) -> Show {
            let mut sink = sink;
            let epoch = Instant::now();
            sink.set_clock(SessionClock::new(Arc::new(MediaClock::fixed(epoch))));
            let video = VideoInfo {
                codec: VideoCodec::H264,
                width: 1920,
                height: 1080,
                fps: Ratio::integer(30),
                avcc: vectors::load("airplay-mirror/video.txt")
                    .iter()
                    .find(|v| v.name() == "avcC record for codec packet")
                    .unwrap()
                    .hex("payload"),
            };
            sink.start(&video, Some(&STEREO)).unwrap();
            Show {
                sink,
                epoch,
                pictures: 0,
                accepted: 0,
                keyframes: 0,
            }
        }

        fn on(tv: &FakeCast) -> Show {
            Show::start(tv.connect(&wish()).unwrap())
        }

        /// The next `count` pictures. The source makes a key frame when one is
        /// wanted.
        fn play(&mut self, count: u32) -> Result<SinkStatus> {
            let mut status = SinkStatus::Accepted;
            for _ in 0..count {
                let due = self.epoch + FRAME * self.pictures;
                std::thread::sleep(due.saturating_duration_since(Instant::now()));
                let keyframe = self.sink.keyframe_need() != KeyframeNeed::None;
                status = self.sink.push(&picture(self.pictures, keyframe))?;
                let accepted = status == SinkStatus::Accepted;
                self.pictures += 1;
                self.accepted += u32::from(accepted);
                self.keyframes += u32::from(accepted && keyframe);
            }
            Ok(status)
        }

        /// 8 ms of a tone that was captured `at` after the beginning.
        fn sound(&mut self, at: Duration) -> SinkStatus {
            let samples = (0..PCM_FRAME * 2).map(|i| if i / 32 % 2 == 0 { 9000i16 } else { -9000 });
            let frame = EncodedFrame {
                track: TrackKind::Audio,
                pts: at.as_micros() as u64 * 441 / 10_000,
                keyframe: true,
                data: samples.flat_map(i16::to_le_bytes).collect(),
            };
            self.sink.push(&frame).unwrap()
        }
    }

    /// Waits until `f` gives something.
    fn wait<T>(mut f: impl FnMut() -> Option<T>) -> T {
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(found) = f() {
                return found;
            }
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn in_time(pictures: &[Arrival]) -> usize {
        pictures.iter().filter(|p| p.at <= p.due).count()
    }

    /// One packet out of twenty is a bad Wi-Fi.
    #[test]
    fn a_network_that_loses_packets_shows_every_picture() {
        let tv = FakeCast::default();
        tv.state().network.loses = 20;
        let mut show = Show::on(&tv);
        show.play(150).unwrap();
        assert_eq!((show.accepted, show.keyframes), (150, 1));
        let mut pictures = Vec::new();
        wait(|| {
            pictures.extend(tv.pictures());
            (pictures.len() == 150).then_some(())
        });
        assert!(in_time(&pictures) > 140, "{}", in_time(&pictures));
        let repeated = tv.state().shown.repeated;
        assert!(repeated < 30, "{repeated} packets were sent for nothing");
        show.sink.stop().unwrap();
    }

    #[test]
    fn after_a_break_it_goes_on_with_a_key_frame() {
        let tv = FakeCast::default();
        let mut show = Show::on(&tv);
        show.play(30).unwrap();
        tv.state().network.down = true;
        show.play(60).unwrap();
        tv.pictures();
        tv.state().network.down = false;
        let before = show.accepted;
        show.play(60).unwrap();
        let pictures = tv.pictures();
        assert!(pictures.len() > 50, "{}", pictures.len());
        assert!(in_time(&pictures) > 45, "{pictures:?}");
        assert!(show.accepted - before > 55);
        // A picture every 33 ms from then on, and few key frames.
        assert!(tv.state().shown.keyframes < 8);
        show.sink.stop().unwrap();
    }

    #[test]
    fn a_receiver_can_ask_for_a_key_frame() {
        let tv = FakeCast::default();
        let mut show = Show::on(&tv);
        show.play(40).unwrap();
        assert_eq!(show.keyframes, 1);
        tv.state().shown.picture_lost = true;
        show.play(20).unwrap();
        assert_eq!(show.keyframes, 2);
        assert!(!tv.state().shown.picture_lost);
        assert_eq!(show.accepted, 60);
        show.sink.stop().unwrap();
    }

    /// Of the same moment.
    #[test]
    fn sound_is_played_with_its_picture() {
        let tv = FakeCast::default();
        let mut show = Show::on(&tv);
        assert_eq!(show.sound(Duration::ZERO), SinkStatus::AudioPreroll);
        show.play(30).unwrap();
        // None came so far, so there was silence.
        assert_eq!(tv.sound(), Duration::ZERO);
        let captured = FRAME * 29;
        for i in 0..5 {
            show.sound(captured + Duration::from_millis(8) * i);
        }
        let onset = wait(|| tv.state().shown.onset);
        let expected = show.epoch + captured + Duration::from_millis(DELAYS[0].into());
        let off = onset.max(expected) - onset.min(expected);
        assert!(off < Duration::from_millis(20), "{off:?}");
        show.play(5).unwrap();
        assert!(tv.sound() <= Duration::from_millis(60));
        show.sink.stop().unwrap();
    }

    #[test]
    fn a_receiver_that_says_nothing_is_lost() {
        let tv = FakeCast::default();
        tv.state().network.mute = true;
        let mut show = Show::on(&tv);
        let e = show.play(400).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Timeout);
        let frames = show.pictures;
        assert!((290..=320).contains(&frames), "{frames}");
        show.sink.stop().unwrap();
        assert_eq!(tv.state().runs(), None);
    }

    /// It is connected again in the middle of the session, whose delay does not
    /// grow with time.
    #[test]
    fn a_lost_receiver_keeps_its_delay() {
        let ctx = Ctx::new(Storage::memory());
        let tv = FakeCast::default();
        let connect = || Show::start(connect(&tv.target(), &wish(), &ctx).unwrap());
        let mut show = connect();
        show.play(5).unwrap();
        tv.state().network.rate = 20_000;
        show.play(150).unwrap();
        tv.state().network.mute = true;
        assert_eq!(show.play(400).unwrap_err().kind(), ErrorKind::Timeout);
        show.sink.stop().unwrap();
        tv.state().network = Network::default();
        let mut show = connect();
        assert_eq!(show.sink.capabilities().min_latency_ms, Some(DELAYS[0]));

        // The next session gets another one.
        show.play(5).unwrap();
        tv.state().network.rate = 20_000;
        show.play(150).unwrap();
        show.sink.stop().unwrap();
        let sink = connect().sink;
        assert_eq!(sink.capabilities().min_latency_ms, Some(DELAYS[1]));
    }

    fn largest(sink: &dyn Sink) -> Mode {
        sink.capabilities().modes[0]
    }

    #[test]
    fn it_sends_what_the_receiver_takes() {
        let tv = FakeCast::default();
        tv.state().refuses_profile = true;
        tv.state().refuses_sound = true;
        let sink = tv.connect(&wish()).unwrap();
        assert_eq!(tv.state().log, ["LAUNCH 0F5096E8", "OFFER", "OFFER"]);
        let caps = sink.capabilities();
        assert_eq!(caps.max_fps, Ratio::integer(30));
        assert_eq!(caps.audio_rate, None);
        assert_eq!(caps.min_latency_ms, Some(DELAYS[0]));
        assert_eq!(largest(&*sink).height, 1080);
        drop(sink);
        assert_eq!(tv.state().runs(), None);

        let size = json!({"width": 1280, "height": 720, "frameRate": 60});
        tv.state().limits = Some(json!({"video": {"maxDimensions": size}}));
        let fast = Wish {
            latency_ms: Some(5),
            ..wish()
        };
        let sink = tv.connect(&fast).unwrap();
        assert_eq!(largest(&*sink).height, 720);
        assert_eq!(sink.capabilities().max_fps, Ratio::integer(60));
        assert_eq!(sink.capabilities().min_latency_ms, Some(20));
    }

    #[test]
    fn it_takes_the_place_of_another_sender() {
        let tv = FakeCast::default();
        tv.state().run(MIRRORING);
        let before = tv.state().session();
        let mut show = Show::on(&tv);
        assert_eq!(tv.state().log, ["STOP", "LAUNCH 0F5096E8", "OFFER"]);
        assert_ne!(tv.state().session(), before);
        show.play(5).unwrap();
        // And the other way round.
        tv.state().run(MIRRORING);
        assert_eq!(
            wait(|| show.play(1).ok().filter(|s| *s != SinkStatus::Accepted)),
            SinkStatus::Finished
        );
        show.sink.stop().unwrap();
        assert_eq!(tv.state().runs(), Some(MIRRORING));
    }

    /// While it agrees with ours on the picture.
    #[test]
    fn somebody_may_start_something_else_at_the_same_time() {
        let tv = FakeCast::default();
        tv.state().taken_by = Some("SOMETHING-ELSE");
        let e = tv.connect(&wish()).err().unwrap();
        assert_eq!(e.code(), Some("taken"));
        assert_eq!(tv.state().runs(), Some("SOMETHING-ELSE"));
        assert_eq!(tv.state().log, ["LAUNCH 0F5096E8"]);
    }

    #[test]
    fn a_receiver_that_was_taken_stays_so() {
        let again = Wish {
            again: true,
            ..wish()
        };
        let tv = FakeCast::default();
        let code = |tv: &FakeCast| {
            tv.connect(&again)
                .err()
                .map(|e| e.code().map(str::to_owned))
        };
        let taken = Some(Some("taken".to_owned()));
        tv.state().standby = true;
        assert_eq!(code(&tv), taken);
        tv.state().standby = false;
        for app in [MIRRORING, "SOMETHING-ELSE"] {
            tv.state().run(app);
            assert_eq!(code(&tv), taken);
        }
        assert_eq!(tv.state().log, [""; 0]);

        // What is left of a session that broke off is no one else's.
        tv.state().end();
        let lost = tv.connect(&wish()).unwrap();
        assert!(tv.connect(&again).is_ok());
        drop(lost);
        tv.state().run(HOME);
        assert!(tv.connect(&again).is_ok());
    }

    #[test]
    fn an_app_that_closes_at_once_is_launched_again() {
        // Then the player for files shows the screen.
        for (closes, app) in [(2, MIRRORING), (3, "CC1AD845")] {
            let tv = FakeCast::default();
            tv.state().closes = closes;
            let sink = tv.connect(&wish()).unwrap();
            assert_eq!(tv.state().runs(), Some(app));
            drop(sink);
            assert_eq!(tv.state().runs(), None);
        }
    }

    #[test]
    fn a_receiver_that_does_not_take_the_picture_plays_a_film_of_it() {
        let tv = FakeCast::default();
        tv.state().refuses_picture = true;
        let sink = tv.connect(&wish()).unwrap();
        assert_eq!(tv.state().runs(), Some("CC1AD845"));
        assert_eq!(sink.capabilities().min_latency_ms, Some(1000));
        // But it is not asked again when its viewer said no.
        drop(sink);
        tv.state().log.clear();
        tv.state().launch_says = Some(json!({
            "type": "LAUNCH_ERROR",
            "reason": "CANCELLED",
            "extendedError": "USER_NOT_ALLOWED",
        }));
        let e = tv.connect(&wish()).err().unwrap();
        assert_eq!(e.code(), Some("refused"));
        assert_eq!(tv.state().log, ["LAUNCH 0F5096E8"]);
    }

    #[test]
    fn a_bad_network_gets_a_longer_delay() {
        for (ms, frames, late, next) in [
            (120, 5000, 60, 120),
            (120, 1000, 60, 200),
            (120, 100, 20, 120),
            (200, 1000, 500, 400),
            (400, 1000, 500, 400),
            (400, 20_000, 10, 200),
            (200, 1000, 0, 200),
            (120, 20_000, 0, 120),
            (75, 1000, 900, 75),
        ] {
            assert_eq!(next_delay(ms, frames, late), next, "{ms} {frames} {late}");
        }
        let memory = DelayMemory {
            storage: Storage::memory(),
            ids: vec!["cast:1".into(), "airplay:2".into()],
        };
        assert_eq!(memory.load(), 120);
        memory.learn(120, 1000, 60);
        assert_eq!(memory.load(), 200);
        Memory::set(&memory.storage, &memory.ids, DELAY, Some("-3")).unwrap();
        assert_eq!(memory.load(), 120);
    }

    /// A film as the command line sends it, through every layer. The tone has
    /// no gap or step in it, and ffmpeg finds nothing wrong with the video.
    #[cfg(feature = "ffmpeg")]
    #[test]
    fn a_film_arrives_whole() {
        use crate::media::ffmpeg::{command, tests::real_ffmpeg};
        use crate::media::oracle;
        use crate::net::target::Wanted;
        use crate::opts::InputSpec;
        let Some((bin, _)) = real_ffmpeg() else {
            return;
        };
        let dir = crate::storage::tests::temp_dir("cast-mirror");
        let film = dir.join("film.mkv");
        let made = command(&bin)
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=640x360:r=25",
            ])
            .args(["-f", "lavfi", "-i", "sine=440:r=44100", "-t", "4"])
            .args(["-c:v", "libx264", "-preset", "ultrafast", "-c:a", "flac"])
            .arg(&film)
            .status();
        assert!(made.unwrap().success());
        let tv = FakeCast::default();
        tv.state().no_player = true;
        tv.state().shown.recorded = Some(Default::default());
        let mut opts = crate::Options::new().play_options(InputSpec::Path(film.into()));
        opts.to = vec![Wanted::Device(Box::new(tv.receiver()))];
        let ctx = Ctx::new(Storage::memory());
        crate::session::play(opts, crate::session::Frames::none(), &ctx).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();

        let log = std::mem::take(&mut tv.state().log);
        assert_eq!(log, ["LAUNCH CC1AD845", "LAUNCH 0F5096E8", "OFFER", "STOP"]);
        let shown = std::mem::take(&mut tv.state().shown);
        assert!(shown.pictures.len() >= 98, "{}", shown.pictures.len());
        let (video, sound) = shown.recorded.unwrap();
        let show = "-show_entries frame=width,height,pict_type -of csv=p=0";
        let frames = oracle::read_back("ffprobe", &video, show);
        let frames = String::from_utf8(frames).unwrap();
        let whole = frames.lines().filter(|l| l.starts_with("640,360,"));
        assert_eq!(whole.count(), shown.pictures.len());

        let left: Vec<f64> = sound.iter().step_by(2).map(|s| f64::from(*s)).collect();
        assert!(left.len() > 48_000 * 38 / 10, "{}", left.len());
        // Each sample of a tone follows from the two before it.
        let turn = 2.0 * (std::f64::consts::TAU * 440.0 / 48_000.0).cos();
        let off = |w: &[f64]| (w[2] - turn * w[1] + w[0]).abs();
        let steps = left[4800..48_000 * 37 / 10].windows(3).map(off);
        let worst = steps.fold(0.0, f64::max);
        assert!(worst < 100.0, "{worst}");
    }

    /// Whatever there is to send, it does not come at once.
    #[test]
    fn packets_go_out_evenly() {
        let stream = Stream::new(TrackKind::Video).unwrap();
        let to = ([127, 0, 0, 1], 1).into();
        let mut link = Link::new(vec![stream], to, Duration::from_millis(120)).unwrap();
        let start = Instant::now();
        link.timeline = Some(Timeline { first: start });
        let frame = Frame {
            data: vec![0; 100_000],
            keyframe: true,
            timestamp: 0,
            captured: start,
        };
        assert!(link.video.push(frame, start));
        let mut sent = Vec::new();
        for ms in (0..60).step_by(5) {
            let mut batch = Vec::new();
            link.collect(start + Duration::from_millis(ms), &mut batch);
            sent.push(batch.len());
        }
        // Before the first one is a report. In the end come the next one and
        // a reminder.
        assert_eq!(sent, [22, 0, 21, 0, 21, 0, 6, 0, 0, 0, 1, 1]);
    }
}
