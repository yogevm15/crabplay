//! The screen on a renderer: a [`Sink`] behind which it plays a stream that is
//! made while it plays ([`live`](super::live)).
//!
//! A thread of its own gives the renderer the URL, tries one form after the
//! other until it plays, and then follows it: whether it still plays, whether
//! somebody took it over, and how far it is behind
//! ([`governor`](super::governor)). None of that keeps [`Sink::push`] waiting.

use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::control::{Look, Transport};
use super::device::{Device, Offered, LOST};
use super::formats::{live_forms, Didl, LiveForm};
use super::governor::{self, Action, Governor, Known};
use super::live::{Kind, Stream, HUNG, SAMPLE_RATE, SOUND_FRAME, STUCK};
use super::player::headers;
#[cfg(feature = "ffmpeg")]
use super::{ac3, formats::LiveSound};
use crate::ctx::Ctx;
use crate::error::{Error, ErrorKind, Result};
use crate::events::{Behind, Event, Events};
use crate::media::aac;
use crate::media::clock::{SessionClock, SinkClock, Tolerance};
use crate::media::pcm::Pcm;
use crate::net::serve::{self, Body, MediaServer, Resource, Shelf};
use crate::net::target::Target;
use crate::types::{
    AudioInfo, Capabilities, EncodedFrame, KeyframeNeed, Profile, Sink, SinkStatus, TrackKind,
    VideoInfo, VideoProgress, Wish, VIDEO_CLOCK_RATE,
};
use crate::util::ratio::Ratio;
use crate::util::stop::Stop;
use crate::util::thread::join_until;
use crate::util::time::{rescale, ticks_to_duration};

/// What practically every TV with DLNA decodes. The picture is late anyway:
/// that it does not falter on a weak Wi-Fi is worth more than 60 frames.
const WIDTH: u32 = 1920;
const HEIGHT: u32 = 1080;
const FPS: u32 = 30;
const MAX_KBPS: u32 = 6000;
/// The delay is up to the renderer. This is what the session may take to hand
/// a frame over.
const LATENCY_MS: u32 = 200;

/// How long before its time it gets a film. Some renderers begin with what they
/// have just got, and stop for many seconds when that is played. It is also more
/// than TCP takes to go on after a second without a network.
const AHEAD: Duration = Duration::from_secs(5);

/// The keys in the [`Memory`](crate::storage::Memory) for the form that a
/// renderer took, with sound and without, and for what the governor knows.
const FORM: &str = "dlna.live";
const MUTE_FORM: &str = "dlna.live.mute";
const DELAY: &str = "dlna.delay";
const MUTE_DELAY: &str = "dlna.delay.mute";
/// With a film, a renderer has more in its memory for the same delay.
const FILM_DELAY: &str = "dlna.delay.film";
const MUTE_FILM_DELAY: &str = "dlna.delay.film.mute";

/// How long it may play without a connection.
const ALONE: Duration = Duration::from_secs(4);
/// One that stops within this time after it began does not like the form.
const EARLY: Duration = Duration::from_secs(10);
/// How much it has to read to count as playing without a clock.
const FLOWS: Duration = Duration::from_secs(5);
/// How long `stop` waits for the thread, which says goodbye.
const STOP: Duration = Duration::from_millis(2700);

/// Sound that comes later than this after the picture is made up for with
/// silence: some renderers wait for it, with the picture, too.
const SILENCE_AFTER: u64 = VIDEO_CLOCK_RATE as u64 * 3 / 10;
/// How much silence is made up at once.
const MAX_SILENCE: u64 = VIDEO_CLOCK_RATE as u64;
/// What is less than this part of a second is no gap in the sound.
const JITTER: u64 = 50;
/// Our clock begins that long before the session: sound may be older.
const BEFORE: u64 = 10;

/// Connects the renderer that discovery found.
pub fn connect(target: &Target, wish: &Wish, ctx: &Ctx) -> Result<Box<dyn Sink>> {
    let device = Device::connect(target, &ctx.stop, &ctx.storage)?;
    if wish.again && plays_something_else(&device.control.look()?) {
        let e = Error::closed(format!("{} plays something else now", device.name));
        return Err(e.with_code("taken"));
    }
    Ok(Box::new(ScreenSink {
        name: device.name.clone(),
        caps: Capabilities {
            max_width: WIDTH,
            max_height: HEIGHT,
            max_fps: Ratio::integer(FPS),
            modes: Vec::new(),
            profile: Profile::High,
            audio_rate: Some(SAMPLE_RATE),
            max_bitrate_kbps: Some(MAX_KBPS),
            min_latency_ms: Some(LATENCY_MS),
        },
        target: target.clone(),
        events: ctx.events.clone(),
        device: Some(device),
        clock: None,
        show: None,
    }))
}

/// Whether the renderer is there.
#[cfg(all(target_os = "linux", feature = "portal"))]
pub fn check(target: &Target, ctx: &Ctx) -> Result<()> {
    Device::connect(target, &ctx.stop, &ctx.storage).map(drop)
}

/// Whether the renderer is busy with something that does not come from us.
fn plays_something_else(look: &Look) -> bool {
    let ours = look.url.is_empty() || serve::is_ours(&look.url);
    look.transport != Transport::Stopped && !ours
}

struct ScreenSink {
    name: String,
    caps: Capabilities,
    target: Target,
    events: Events,
    /// Until `start`.
    device: Option<Device>,
    clock: Option<SessionClock>,
    /// Since `start`.
    show: Option<Show>,
}

/// A stream that is on offer.
struct Show {
    clock: SinkClock,
    /// When our clock began.
    epoch: Instant,
    stream: Arc<Stream>,
    sound: Sound,
    /// When the last picture is shown.
    last: u64,
    end: Arc<Mutex<Option<Result<()>>>>,
    stop: Stop,
    director: Option<JoinHandle<()>>,
    _server: MediaServer,
}

impl Show {
    /// `at` on our clock.
    fn ticks(&self, at: Instant) -> u64 {
        let since = at.saturating_duration_since(self.epoch);
        rescale(since.as_micros() as u64, 1_000_000, VIDEO_CLOCK_RATE)
    }

    fn push_video(&mut self, frame: &EncodedFrame) -> SinkStatus {
        let captured = self
            .clock
            .instant(frame.pts, VIDEO_CLOCK_RATE, Instant::now());
        let pts = self.ticks(captured).max(self.last + 1);
        self.last = pts;
        let keyframe = frame.keyframe;
        let used = self.stream.push(
            captured,
            Kind::Picture { keyframe },
            pts,
            frame.data.clone(),
        );
        self.sound.fill(captured, pts, &self.stream);
        match used {
            true => SinkStatus::Accepted,
            false => SinkStatus::Dropped,
        }
    }

    fn push_audio(&mut self, frame: &EncodedFrame) -> Result<SinkStatus> {
        let Some(input) = &mut self.sound.input else {
            return Ok(SinkStatus::Dropped);
        };
        let captured = self.clock.instant(frame.pts, input.rate, Instant::now());
        for (at, data) in input.encode(frame, captured)? {
            let pts = self.ticks(at);
            self.sound.push(at, pts, data.into(), &self.stream);
        }
        // Nobody listens before that.
        Ok(match self.stream.is_heard() {
            true => SinkStatus::Accepted,
            false => SinkStatus::AudioPreroll,
        })
    }
}

/// The sound of the stream, without gaps.
struct Sound {
    /// `None`: there is only silence.
    input: Option<SoundInput>,
    /// A frame of it.
    silence: Arc<[u8]>,
    /// Where the last frame ended.
    end: Option<u64>,
}

struct SoundInput {
    /// The session's sample rate and channels.
    rate: u32,
    channels: u8,
    pcm: Pcm,
    encoder: aac::Encoder,
    /// The timestamp that the next frame should have.
    next: u64,
    /// How many samples there were before it.
    count: u64,
}

impl SoundInput {
    /// Encodes `frame`, whose sound was captured from `captured` on. Returns
    /// the frames of AAC that are done, with the time of each.
    ///
    /// The encoder's clock counts samples. Capture times jitter by a few of
    /// them, and to begin a new frame for each such jump would leave holes.
    fn encode(
        &mut self,
        frame: &EncodedFrame,
        captured: Instant,
    ) -> Result<Vec<(Instant, Vec<u8>)>> {
        if frame.pts.abs_diff(self.next) > u64::from(self.rate) / JITTER {
            self.count += u64::from(self.rate);
        }
        let begin = self.count;
        let samples = frame.data.len() / (2 * usize::from(self.channels));
        self.count += samples as u64;
        self.next = frame.pts + samples as u64;

        // What is done may have begun before `frame`.
        let zero = ticks_to_duration(begin, self.rate);
        let time = |pts| captured + ticks_to_duration(pts, SAMPLE_RATE) - zero;
        let mut frames = Vec::new();
        let mut result = Ok(());
        self.pcm.push(begin, &frame.data, |pts, pcm| {
            match self.encoder.encode(pts, pcm) {
                Ok(encoded) => frames.extend(encoded.map(|(pts, data)| (time(pts), data))),
                Err(e) => result = Err(e),
            }
        });
        result.map(|()| frames)
    }
}

impl Sound {
    fn new(audio: Option<&AudioInfo>) -> Result<Sound> {
        let input = |audio: &AudioInfo| -> Result<SoundInput> {
            Ok(SoundInput {
                rate: audio.sample_rate,
                channels: audio.channels,
                next: 0,
                count: audio.sample_rate.into(),
                pcm: Pcm::new(audio, SAMPLE_RATE, aac::FRAME as u32),
                encoder: aac::Encoder::new(SAMPLE_RATE)?,
            })
        };
        Ok(Sound {
            input: audio.map(input).transpose()?,
            silence: silence()?.into(),
            end: None,
        })
    }

    /// Adds a frame that was captured at `at`, which is `pts`, unless there is
    /// silence already.
    fn push(&mut self, at: Instant, pts: u64, data: Arc<[u8]>, stream: &Stream) {
        if self.end.is_none_or(|end| pts + SOUND_FRAME / 2 >= end) {
            self.end = Some(pts + SOUND_FRAME);
            stream.push(at, Kind::Sound, pts, data);
        }
    }

    /// Makes up for sound that should have come with a picture that was captured
    /// at `at`, which is `now`.
    fn fill(&mut self, at: Instant, now: u64, stream: &Stream) {
        let until = now.saturating_sub(SILENCE_AFTER);
        let least = until.saturating_sub(MAX_SILENCE);
        let mut end = self.end.unwrap_or(until).max(least);
        while end + SOUND_FRAME <= until {
            let before = ticks_to_duration(now - end, VIDEO_CLOCK_RATE);
            let at = at.checked_sub(before).unwrap_or(at);
            stream.push(at, Kind::Sound, end, self.silence.clone());
            end += SOUND_FRAME;
        }
        self.end = Some(end);
    }
}

/// A frame of silence, which fits between any others.
pub fn silence() -> Result<Vec<u8>> {
    let mut encoder = aac::Encoder::new(SAMPLE_RATE)?;
    let mut last = None;
    for n in 1..4 {
        let pts = n * aac::FRAME as u64;
        last = encoder.encode(pts, &[0; 2 * aac::FRAME])?;
    }
    let (_, frame) = last.ok_or_else(|| Error::unsupported("AAC: no silence"))?;
    Ok(frame)
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Sink for ScreenSink {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &Capabilities {
        &self.caps
    }

    fn set_clock(&mut self, clock: SessionClock) {
        self.clock = Some(clock);
    }

    fn ahead(&self) -> Duration {
        AHEAD
    }

    fn start(&mut self, video: &VideoInfo, audio: Option<&AudioInfo>) -> Result<()> {
        let started = || Error::usage("the stream was started already");
        let mut device = self.device.take().ok_or_else(started)?;
        // Not the session's: `stop` decides when it is over.
        let stop = Stop::new();
        device.control = device.control.with_stop(stop.clone());
        let server = MediaServer::start(&self.target)?;
        let stream = Arc::new(Stream::new());
        let end = Arc::default();
        let director = Director {
            device,
            shelf: server.shelf(),
            stream: stream.clone(),
            video: video.clone(),
            loud: audio.is_some(),
            begun: false,
            events: self.events.clone(),
            end: Arc::clone(&end),
        };
        let thread = std::thread::Builder::new()
            .name("dlna-screen".into())
            .spawn(move || director.run())
            .map_err(|e| Error::io("follow the renderer", e))?;
        let now = Instant::now();
        let clock = self.clock.clone();
        self.show = Some(Show {
            clock: clock.map_or_else(|| SinkClock::private(Tolerance::DEFAULT), SinkClock::shared),
            epoch: now.checked_sub(Duration::from_secs(BEFORE)).unwrap_or(now),
            stream,
            sound: Sound::new(audio)?,
            last: 0,
            end,
            stop,
            director: Some(thread),
            _server: server,
        });
        Ok(())
    }

    fn push(&mut self, frame: &EncodedFrame) -> Result<SinkStatus> {
        let not_started = || Error::usage("the stream was not started");
        let show = self.show.as_mut().ok_or_else(not_started)?;
        let mut end = lock(&show.end);
        if let Some(Err(e)) = end.take_if(|end| end.is_err()) {
            return Err(e);
        } else if end.is_some() {
            return Ok(SinkStatus::Finished);
        }
        drop(end);
        match frame.track {
            TrackKind::Video => Ok(show.push_video(frame)),
            TrackKind::Audio => show.push_audio(frame),
        }
    }

    fn keyframe_need(&self) -> KeyframeNeed {
        match &self.show {
            // Others may have got every frame.
            Some(show) if show.stream.wants_keyframe() => KeyframeNeed::Wanted,
            _ => KeyframeNeed::None,
        }
    }

    fn video_progress(&self) -> VideoProgress {
        let show = self.show.as_ref();
        show.map(|show| show.stream.progress()).unwrap_or_default()
    }

    fn stop(&mut self) -> Result<()> {
        let Some(show) = &mut self.show else {
            return Ok(());
        };
        show.stop.request();
        if let Some(director) = show.director.take() {
            join_until(director, Instant::now() + STOP);
        }
        show.stream.close();
        Ok(())
    }
}

impl Drop for ScreenSink {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

/// Has the renderer play the stream.
struct Director {
    device: Device,
    shelf: Shelf,
    stream: Arc<Stream>,
    video: VideoInfo,
    /// The session has sound.
    loud: bool,
    /// The renderer has played.
    begun: bool,
    events: Events,
    /// How it ended: with `Ok` if somebody ended it there.
    end: Arc<Mutex<Option<Result<()>>>>,
}

/// Only ffmpeg makes AC-3.
fn makes_ac3() -> bool {
    #[cfg(feature = "ffmpeg")]
    return ac3::is_available();
    #[cfg(not(feature = "ffmpeg"))]
    false
}

/// Why a renderer no longer plays the stream.
enum Over {
    /// Somebody stopped it there, or started something else.
    Left,
    /// It cannot play this form after all.
    Refused(Error),
}

impl Director {
    fn run(mut self) {
        let result = self.direct();
        // Before the session knows: it may connect again at once, and that is
        // not to be stopped.
        if result.is_err() {
            if let Err(e) = self.device.stop(&self.shelf, self.begun) {
                debug!("{}: stop: {e}", self.device.name);
            }
        }
        *lock(&self.end) = Some(result);
    }

    /// Tries the forms until the renderer plays one, and follows it until
    /// somebody ends that there.
    fn direct(&mut self) -> Result<()> {
        let key = if self.loud { FORM } else { MUTE_FORM };
        let mut forms = live_forms(&self.device.formats, self.loud, makes_ac3());
        if let Some(known) = self.device.recall(key) {
            forms.sort_by_key(|form| form.id() != known);
        }
        let mut first = None;
        for form in forms {
            let over = match self.play(form) {
                Ok(()) => {
                    if first.is_some() {
                        self.device.remember(key, &form.id());
                    }
                    self.follow(form)?
                }
                Err(e) if e.kind() == ErrorKind::Unsupported && e.code().is_none() => {
                    Over::Refused(e)
                }
                Err(e) => return Err(e),
            };
            match over {
                Over::Left => return Ok(()),
                Over::Refused(e) => {
                    info!("{e} ({form:?})");
                    first.get_or_insert(e);
                }
            }
        }
        Err(first.unwrap_or_else(|| self.device.refused("nothing suits it")))
    }

    /// Has the renderer play the stream in this form, from now on.
    fn play(&mut self, form: LiveForm) -> Result<()> {
        let what = form.describe(&self.device.formats);
        let mut headers = headers(&what, None);
        headers
            .set("Cache-Control", "no-store")
            .set("realTimeInfo.dlna.org", "DLNA.ORG_TLAG=*");
        let fetched = Arc::default();
        let stream = self.stream.offer(form, &self.video, Arc::clone(&fetched))?;
        let body: Arc<dyn Body> = match form.sound {
            #[cfg(feature = "ffmpeg")]
            Some(LiveSound::Ac3) => Arc::new(ac3::WithAc3::new(stream)?),
            _ => Arc::new(stream),
        };
        let resource = Resource { body, headers };
        let url = self.shelf.add(resource, what.extension)?;
        debug!("{}: offers {what:?} at {url}", self.device.name);
        let didl = Didl {
            title: "CrabPlay",
            url: &url,
            video: true,
            mime: what.mime,
            features: &what.features,
            duration: None,
            size: None,
        };
        let offered = Offered::now(self.shelf.clone(), fetched);
        self.device.play(&didl, &self.shelf)?;
        self.device.confirm(&offered, None, || {
            self.stream.length().is_some_and(|l| l > FLOWS) && !self.stream.is_stuck()
        })?;
        self.begun = true;
        self.stream.release();
        Ok(())
    }

    /// Offers the stream anew, which the renderer has played before.
    fn play_again(&mut self, form: LiveForm) -> Result<()> {
        // What it took before it takes again, if anything.
        self.play(form).map_err(|e| match e.kind() {
            ErrorKind::Unsupported => Error::closed(e.to_string()),
            _ => e,
        })
    }

    /// Watches the renderer play the stream in this form.
    fn follow(&mut self, form: LiveForm) -> Result<Over> {
        let film = self.stream.is_ahead();
        let key = match (film, self.loud) {
            (false, true) => DELAY,
            (false, false) => MUTE_DELAY,
            (true, true) => FILM_DELAY,
            (true, false) => MUTE_FILM_DELAY,
        };
        let mut known = Known::read(&self.device.recall(key).unwrap_or_default());
        if film {
            // Nobody sees how late it is, but everybody what is left out.
            known.trims = Some(false);
        }
        let begun = Instant::now();
        let mut governor = Governor::new(known, begun);
        let mut last_answer = begun;
        // How many times in a row it was at something else.
        let mut away = 0;
        let mut paused = false;
        let mut cut_off: Option<Instant> = None;
        let mut behind: Option<Duration> = None;
        // It was just seen to play: the clock counted on a moment ago, and is
        // not as right again until it does the next time.
        let mut fresh = true;
        loop {
            // The sooner it is clear that it stands still, the better.
            let hung = self.stream.longest_wait() >= HUNG;
            let pause = governor::POLL / if hung { 2 } else { 1 };
            if !std::mem::take(&mut fresh) {
                self.device.control.wait(pause)?;
            }
            let look = match self.device.control.look() {
                Err(e) if last_answer.elapsed() < LOST => {
                    debug!("{}: {e}", self.device.name);
                    continue;
                }
                look => look?,
            };
            let now = Instant::now();
            last_answer = now;
            let was_stuck = self.stream.longest_wait() >= STUCK;

            let ours = look.url.is_empty() || self.shelf.has(&look.url);
            let stopped = look.transport == Transport::Stopped;
            // It may only be between two states.
            away = if stopped || !ours { away + 1 } else { 0 };
            if away == 1 {
                continue;
            } else if away > 1 && (!ours || !look.failed && !was_stuck) {
                return Ok(Over::Left);
            }
            if look.transport == Transport::Paused {
                paused = true;
                self.stream.set_paused(true);
                continue;
            }
            if self.stream.waits() > LOST {
                // It may reach this computer at another address now, which
                // takes a new connection.
                let what = format!("{} does not get the picture any more", self.device.name);
                return Err(Error::closed(what));
            }
            let length = self.stream.length();
            cut_off = match length {
                None => cut_off.or(Some(now)),
                Some(_) => None,
            };
            if let Some(length) = length {
                // Without a clock, there is no telling how far behind it is.
                let clock = look.position.unwrap_or(length);
                let shown = now.checked_sub(length.saturating_sub(clock));
                self.stream.set_shown(shown);
            }
            let gave_up = stopped || cut_off.is_some_and(|since| now - since > ALONE);
            // If it was not the network, it may be the form.
            let early = now - begun < EARLY;
            if gave_up && !was_stuck && (early || !governor.may_reload(now)) {
                return Ok(Over::Refused(self.device.refused("it stops")));
            }
            let action = match (look.position, length) {
                // What it has in its memory is from before the pause.
                _ if gave_up || paused => Action::Reload,
                // Some clocks stand still then, although the film goes on.
                _ if film && self.stream.rests() => {
                    governor.look_away(now);
                    Action::Nothing
                }
                (Some(clock), Some(length)) if !self.stream.is_stuck() => {
                    governor.update(now, clock, length, hung)
                }
                _ => Action::Nothing,
            };
            match action {
                Action::Nothing => {}
                Action::Trim(time) => {
                    debug!("{}: leaves out {time:?}", self.device.name);
                    self.stream.trim(time);
                }
                Action::Reload => {
                    info!("{} is offered the stream anew", self.device.name);
                    debug!("{look:?} of {length:?}");
                    self.play_again(form)?;
                    self.stream.set_paused(false);
                    (away, paused, cut_off, fresh) = (0, false, None, true);
                    last_answer = Instant::now();
                    governor.reloaded(last_answer);
                }
            }

            if let Some(delay) = governor.delay() {
                self.stream.set_patience(delay);
                if behind.is_none_or(|b| b.abs_diff(delay) >= Duration::from_secs(1)) {
                    debug!("{}: is {delay:?} behind", self.device.name);
                    behind = Some(delay);
                    self.events.emit(Event::Behind(Behind {
                        name: self.device.name.clone(),
                        by: delay,
                    }));
                }
            }
            if governor.known().differs(&known) {
                known = governor.known();
                self.device.remember(key, &known.to_string());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::fake::{FakeRenderer, Habits, Memory, Trouble};
    use super::super::live::HEAD;
    use super::super::player::tests::target;
    use super::*;
    use crate::media::clock::MediaClock;
    use crate::net::http::Headers;
    use crate::session::contract::{self, Arrival, Screen};
    use crate::storage::Storage;

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    impl Screen for FakeRenderer {
        fn connect(&self, wish: &Wish) -> Result<Box<dyn Sink>> {
            connect(&target(self), wish, &Ctx::new(Storage::memory()))
        }

        fn slow_down(&self, rate: usize) {
            FakeRenderer::slow_down(self, rate);
        }

        fn vanish(&self) {
            self.set_trouble(Trouble::Gone);
        }

        fn leave(&self) {
            // A user takes a moment for that.
            self.leave_at(secs(2));
        }

        fn pictures(&self) -> Vec<Arrival> {
            self.seen().0
        }

        fn sound(&self) -> Duration {
            self.seen().1
        }
    }

    #[test]
    fn keeps_the_contract() {
        contract::sink(|| FakeRenderer::tv(Duration::from_millis(60)));
    }

    /// A session whose source goes on by itself.
    struct Session {
        fake: Arc<FakeRenderer>,
        begun: Instant,
        /// How far the renderer was said to be behind, and when.
        behind: Arc<Mutex<Vec<(Instant, Duration)>>>,
        stop: Stop,
        source: JoinHandle<Result<SinkStatus>>,
    }

    impl Session {
        fn start(habits: Habits, storage: &Storage) -> Session {
            let fake = Arc::new(FakeRenderer::start(habits));
            let mut ctx = Ctx::new(storage.clone());
            let behind = Arc::<Mutex<Vec<_>>>::default();
            let said = behind.clone();
            ctx.events = Events::to(move |e| match e {
                Event::Behind(b) => lock(&said).push((Instant::now(), b.by)),
                e => panic!("{e:?}"),
            });
            let begun = Instant::now();
            let mut sink = connect(&target(&fake), &wish(false), &ctx).unwrap();
            let stop = Stop::new();
            let stopped = stop.clone();
            let source = std::thread::spawn(move || {
                sink.start(&contract::video(), None)?;
                let begun = Instant::now();
                let mut status = Ok(SinkStatus::Accepted);
                for n in 0.. {
                    status = sink.push(&contract::picture(n, n % 15 == 0, 20_000));
                    let over = matches!(status, Err(_) | Ok(SinkStatus::Finished));
                    if over || stopped.requested() {
                        break;
                    }
                    let due = begun + Duration::from_secs(1) * n / contract::FPS;
                    std::thread::sleep(due.saturating_duration_since(Instant::now()));
                }
                sink.stop()?;
                status
            });
            Session {
                fake,
                begun,
                behind,
                stop,
                source,
            }
        }

        /// Waits until the renderer has got `count` commands to load.
        fn wait_for_loads(&self, count: usize) {
            let until = Instant::now() + secs(20);
            let mut loads = 0;
            while loads < count {
                let log = self.fake.log();
                loads += log.iter().filter(|a| *a == "SetAVTransportURI").count();
                assert!(Instant::now() < until, "only {loads}");
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        fn end(self) -> Result<SinkStatus> {
            self.stop.request();
            self.outcome()
        }

        /// Waits until it ends by itself.
        fn outcome(self) -> Result<SinkStatus> {
            self.source.join().unwrap()
        }
    }

    /// The first form that it plays is tried first the next time.
    #[test]
    fn one_form_after_the_other() {
        let storage = Storage::memory();
        let habits = || Habits {
            // It says that it takes them all.
            plays: |o| o.length.is_some(),
            ..Habits::default()
        };
        let session = Session::start(habits(), &storage);
        session.wait_for_loads(4);
        std::thread::sleep(secs(2));
        assert!(session.fake.is_playing());
        assert_eq!(session.fake.offered().length, Some(107_374_182_400));
        session.end().unwrap();

        let session = Session::start(habits(), &storage);
        session.wait_for_loads(1);
        std::thread::sleep(secs(1));
        assert_eq!(session.fake.offered().length, Some(107_374_182_400));
        session.end().unwrap();

        let refuses = Habits {
            refuses: |_| Some(714),
            ..Habits::default()
        };
        let e = Session::start(refuses, &storage).outcome().unwrap_err();
        assert_eq!((e.kind(), e.code()), (ErrorKind::Unsupported, None));
    }

    #[test]
    fn a_firewall_in_the_way() {
        let fake = FakeRenderer::tv(Duration::ZERO);
        fake.set_trouble(Trouble::Blocked);
        let mut sink = Screen::connect(&fake, &wish(false)).unwrap();
        sink.start(&contract::video(), None).unwrap();
        let until = Instant::now() + secs(15);
        let e = loop {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(50));
            if let Err(e) = sink.push(&contract::picture(0, true, 100)) {
                break e;
            }
        };
        assert_eq!(e.code(), Some("blocked"), "{e:?}");
    }

    fn wish(again: bool) -> Wish {
        Wish {
            latency_ms: None,
            audio: false,
            explicit_size: false,
            again,
        }
    }

    #[test]
    fn what_others_play_is_left_alone() {
        let fake = FakeRenderer::tv(Duration::ZERO);
        // Something of ours, from before the connection was lost: this computer
        // had another address then.
        let offered = MediaServer::start(&target(&fake)).unwrap();
        let resource = Resource {
            body: contract::film().file,
            headers: Headers::new(),
        };
        let url = offered.add(resource, "ts").unwrap();
        fake.take(Some(&url.replace("127.0.0.1", "10.0.0.7")));
        Screen::connect(&fake, &wish(true)).unwrap();
        fake.take(Some("http://127.0.0.1:9/other.mp4"));
        let e = Screen::connect(&fake, &wish(true)).err().unwrap();
        assert_eq!(e.code(), Some("taken"));
        // The user wants it now.
        Screen::connect(&fake, &wish(false)).unwrap();
    }

    /// The apps wait for it: it means that there is something to see.
    #[test]
    fn says_soon_how_far_it_is_behind() {
        let habits = Habits {
            live: Some(Memory {
                start: secs(2),
                again: secs(2),
                ..Memory::default()
            }),
            ..Habits::default()
        };
        let session = Session::start(habits, &Storage::memory());
        std::thread::sleep(secs(12));
        let (begun, behind) = (session.begun, lock(&session.behind).clone());
        session.end().unwrap();
        // Once, although it is known better by now.
        let [(at, by)] = behind[..] else {
            panic!("{behind:?}");
        };
        assert!(at - begun < Duration::from_millis(4500), "{:?}", at - begun);
        let wrong = by.abs_diff(secs(2) + HEAD);
        assert!(wrong < Duration::from_millis(500), "{by:?}");
    }

    /// The renderer answers, but nothing gets to it: the session has to
    /// connect again, and nothing of this may be in the way then.
    #[test]
    fn a_dead_connection_is_a_loss() {
        let habits = Habits {
            live: Some(Memory::default()),
            ..Habits::default()
        };
        let session = Session::start(habits, &Storage::memory());
        session.wait_for_loads(1);
        std::thread::sleep(secs(4));
        let fake = session.fake.clone();
        assert!(fake.is_playing());
        fake.slow_down(1);
        let since = Instant::now();
        let e = session.outcome().unwrap_err();
        fake.slow_down(0);
        assert_eq!(e.kind(), ErrorKind::Closed, "{e:?}");
        assert!(since.elapsed() < secs(12), "{:?}", since.elapsed());
        assert_eq!(fake.log().last().unwrap(), "Stop");
    }

    /// The clock of one like Kodi stands still once it has got everything.
    #[test]
    fn a_film_is_played_to_its_end() {
        let habits = Habits {
            live: Some(Memory {
                stands: true,
                ..Memory::default()
            }),
            ..Habits::default()
        };
        let fake = FakeRenderer::start(habits);
        let mut sink = Screen::connect(&fake, &wish(false)).unwrap();
        let begun = Instant::now();
        let clock = Arc::new(MediaClock::fixed(begun));
        sink.set_clock(SessionClock::new(clock));
        sink.start(&contract::video(), None).unwrap();
        for n in 0..8 * contract::FPS {
            let due = begun + Duration::from_secs(1) * n / contract::FPS;
            let from = due.checked_sub(sink.ahead()).unwrap_or(begun);
            std::thread::sleep(from.saturating_duration_since(Instant::now()));
            sink.push(&contract::picture(n, n % 15 == 0, 1000)).unwrap();
        }
        std::thread::sleep(secs(8).saturating_sub(begun.elapsed()));
        let loads = |a: &&String| *a == "SetAVTransportURI";
        assert_eq!(fake.log().iter().filter(loads).count(), 1);
        sink.stop().unwrap();
    }

    /// One like Kodi: what it has just got is enough to begin with, but not
    /// for its output, and then it waits for a long time.
    #[test]
    fn a_screen_does_not_run_dry() {
        let habits = Habits {
            live: Some(Memory {
                start: Duration::from_millis(300),
                again: secs(8),
                output: Duration::from_millis(500),
                stands: false,
            }),
            ..Habits::default()
        };
        let session = Session::start(habits, &Storage::memory());
        std::thread::sleep(secs(8));
        let position = session.fake.position();
        assert!(position > secs(6), "{position:?}");
        let loads = |a: &&String| *a == "SetAVTransportURI";
        assert_eq!(session.fake.log().iter().filter(loads).count(), 1);
        session.end().unwrap();
    }

    /// One like Kodi: after a hole in the network it would wait for a long
    /// time.
    #[test]
    fn catches_up_after_a_hole() {
        let habits = Habits {
            live: Some(Memory {
                start: Duration::from_millis(500),
                again: secs(20),
                ..Memory::default()
            }),
            ..Habits::default()
        };
        let session = Session::start(habits, &Storage::memory());
        session.wait_for_loads(1);
        std::thread::sleep(secs(4));
        assert!(session.fake.is_playing());
        session.fake.slow_down(100);
        std::thread::sleep(Duration::from_millis(1500));
        session.fake.slow_down(0);
        session.wait_for_loads(1);
        std::thread::sleep(secs(3));
        assert!(session.fake.is_playing());
        let position = session.fake.position();
        assert!(position < secs(4), "{position:?}");
        let fake = session.fake.clone();
        session.end().unwrap();
        assert!(!fake.is_playing());
    }
}
