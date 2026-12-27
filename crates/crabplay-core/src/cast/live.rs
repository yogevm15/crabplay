//! `LiveSink`: the screen on a receiver without the mirroring app. Its player
//! for files, which every receiver has, plays an MP4 file that never ends: a
//! fragment for each picture and each frame of sound, as they are made.
//!
//! A player that knows nothing of a screen first collects some seconds. Then
//! it plays a little faster until it is less than a second behind.
//!
//! Sources: <https://developers.google.com/cast/docs/media/messages>. That it
//! works, and how far behind it is, was measured by horizon (MIT),
//! `crates/horizon-chromecast`.

use std::collections::VecDeque;
use std::io::{self, Read};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::json;

use super::media::{Media, DEFAULT_MEDIA_RECEIVER};
use super::mirror::{spawn, Ending};
use super::offer;
use super::proto::namespace;
use super::session::{Said, Session, STEP};
use super::sound::{self, Timeline};
use crate::error::{Error, Result};
use crate::media::aac;
use crate::media::clock::{SessionClock, SinkClock, Tolerance};
use crate::media::fmp4::{Muxer, Picture, Pictures, SoundFrames, SoundInfo};
use crate::net::http::Headers;
use crate::net::serve::{Body, MediaServer, Resource};
use crate::net::target::Target;
use crate::types::{
    AudioInfo, Capabilities, EncodedFrame, KeyframeNeed, PlayState, Profile, Sink, SinkStatus,
    TrackKind, VideoInfo, VideoProgress, VIDEO_CLOCK_RATE,
};
use crate::util::ratio::Ratio;
use crate::util::thread::join_until;
use crate::util::time::ticks_to_duration;

/// About how far behind the picture is.
const DELAY: Duration = Duration::from_secs(1);
/// Further behind than this it plays faster, until it is that close. Closer, it
/// runs out of sound, and each time that it does, Chrome waits for more of it.
const TOO_FAR: f64 = 1.0;
const CLOSE: f64 = 0.7;
const FAST: f64 = 1.5;
/// How often to look at that, and while it plays faster.
const LOOK: Duration = Duration::from_secs(2);
const LOOK_WHEN_FAST: Duration = Duration::from_millis(500);

/// How long the player may take to begin, and to go on once it waits.
const PLAYS_WITHIN: Duration = Duration::from_secs(15);
/// How often it gets the picture anew when it does not go on.
const LOADS: u32 = 4;
/// Once it played this long, all is well again.
const ALL_WELL: Duration = Duration::from_secs(60);

/// What the network does not take for this long is left out, up to the last
/// key frame.
const MAX_BEHIND: Duration = Duration::from_secs(1);
/// What is kept for a player that connects again, if it is not too much.
const MAX_KEPT: usize = 16 << 20;
/// The longest that it has to wait for a key frame to begin with.
const KEYFRAMES: Duration = Duration::from_secs(1);
/// How long a frame of sound is, in samples and in ticks of the video.
const SOUND: u64 = aac::FRAME as u64;
const SOUND_TICKS: u64 = SOUND * VIDEO_CLOCK_RATE as u64 / sound::RATE as u64;
/// When sound that is missing becomes silence.
const PATIENCE: Duration = Duration::from_millis(250);

/// How long `stop` waits for the threads, that is for the player to end.
const STOP_JOIN: Duration = Duration::from_millis(2500);

/// A picture, or a frame of sound.
#[derive(Clone)]
struct Part {
    data: Arc<[u8]>,
    picture: bool,
    keyframe: bool,
    /// When it begins and is over, in ticks of the video or in samples.
    pts: u64,
    end: u64,
    made: Instant,
}

/// How far the player has read, and what it does not get.
///
/// What comes too late is cut out of the film, picture and sound alike, and
/// what follows moves up: the player goes on at once, as far behind as before.
/// A hole in the sound would be worse than the delay. Chrome plays what comes
/// after it too early, and from then on waits for more again and again.
#[derive(Clone, Copy, Default)]
struct Place {
    /// The number of the part that comes next.
    next: u64,
    /// How much was cut out, in frames of sound.
    cut: u64,
    /// Earlier pictures than this are left out.
    from: u64,
    /// Where the pictures and the sound end that were read, in the time of the
    /// player.
    seen: u64,
    heard: u64,
}

impl Place {
    /// What was cut out, as `part` counts time.
    fn cut_from(&self, part: &Part) -> u64 {
        self.cut * if part.picture { SOUND_TICKS } else { SOUND }
    }

    /// Whether the player gets `part`.
    fn takes(&self, part: &Part) -> bool {
        match part.picture {
            true => part.pts >= self.from,
            false => part.pts >= self.heard + self.cut_from(part),
        }
    }
}

/// The film, as far as it is still of use.
#[derive(Default)]
struct Kept {
    parts: VecDeque<Part>,
    bytes: usize,
    /// The number of the first part.
    first: u64,
    /// The connection that came last. Players open one to look, and then
    /// another one to play.
    reader: u32,
    /// Where it is, once it reads.
    place: Option<Place>,
    /// It ends here.
    closed: bool,
    progress: VideoProgress,
    /// The timestamp of the last picture.
    newest: u64,
    /// The one that the next sound has, if there was any.
    next_sound: Option<u64>,
}

impl Kept {
    /// The number of the last key frame.
    fn keyframe(&self) -> Option<u64> {
        let i = self.parts.iter().rposition(|p| p.keyframe)?;
        Some(self.first + i as u64)
    }

    fn part(&self, number: u64) -> Option<&Part> {
        let i = usize::try_from(number.checked_sub(self.first)?).ok()?;
        self.parts.get(i)
    }

    /// The number of the next part to come.
    fn end(&self) -> u64 {
        self.first + self.parts.len() as u64
    }

    /// Forgets the parts before `number`.
    fn forget(&mut self, number: u64) {
        while self.first < number {
            let Some(part) = self.parts.pop_front() else {
                return;
            };
            // Until the player reads, nobody misses anything.
            let missed = self.place.is_some_and(|place| self.first >= place.next);
            self.progress.dropped += u64::from(part.picture && missed);
            self.bytes -= part.data.len();
            self.first += 1;
        }
    }

    /// Forgets everything. The player has to load the film again, which goes
    /// on with the next key frame.
    fn start_over(&mut self) {
        self.forget(self.end());
        if self.place.take().is_some() {
            self.reader += 1;
        }
    }

    /// Has the player go on with the last key frame if what it reads next has
    /// waited too long.
    fn skip_late(&mut self) {
        let Some(mut place) = self.place else { return };
        let late = |p: &Part| p.made.elapsed() > MAX_BEHIND;
        if self.part(place.next).is_some_and(late) {
            let keyframe = self.keyframe().filter(|&keyframe| keyframe > place.next);
            if let Some(from) = keyframe.and_then(|k| Some(self.part(k)?.pts)) {
                let end = place.seen.max(place.heard * SOUND_TICKS / SOUND);
                let missed = from.saturating_sub(place.cut * SOUND_TICKS + end) / SOUND_TICKS;
                if missed > 0 {
                    debug!("cast: the receiver is too slow; {missed} frames of sound are cut out");
                }
                place.cut += missed;
                place.from = from;
            }
        }
        while let Some(part) = self.part(place.next).filter(|p| !place.takes(p)) {
            self.progress.dropped += u64::from(part.picture);
            place.next += 1;
        }
        self.place = Some(place);
    }

    /// The part for the player to read next, in its own time.
    fn read(&mut self) -> Option<Part> {
        self.skip_late();
        let mut place = self.place?;
        let mut part = self.part(place.next)?.clone();
        place.next += 1;
        let cut = place.cut_from(&part);
        (part.pts, part.end) = (part.pts - cut, part.end - cut);
        match part.picture {
            true => place.seen = part.end,
            false => place.heard = part.end,
        }
        self.place = Some(place);
        self.progress.sent += u64::from(part.picture);
        self.progress.bytes_sent += part.data.len() as u64;
        Some(part)
    }

    /// How far behind the last picture the player is at `position`.
    fn behind(&self, position: Duration) -> f64 {
        let cut = self.place.map_or(0, |place| place.cut * SOUND_TICKS);
        let newest = ticks_to_duration(self.newest.saturating_sub(cut), VIDEO_CLOCK_RATE);
        newest.as_secs_f64() - position.as_secs_f64()
    }
}

/// The file that never ends.
struct Film {
    muxer: Muxer,
    kept: Mutex<Kept>,
    /// There is more of it.
    more: Condvar,
}

impl Film {
    fn new(muxer: Muxer) -> Film {
        Film {
            muxer,
            kept: Mutex::default(),
            more: Condvar::new(),
        }
    }

    fn kept(&self) -> MutexGuard<'_, Kept> {
        self.kept.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn add(&self, mut kept: MutexGuard<'_, Kept>, part: Part) {
        kept.bytes += part.data.len();
        kept.parts.push_back(part);
        kept.skip_late();
        // Whoever comes later begins with the last key frame.
        let last = kept.keyframe().unwrap_or(kept.first);
        let used = kept.place.map_or(last, |place| place.next.min(last));
        kept.forget(used);
        if kept.bytes > MAX_KEPT {
            kept.start_over();
        }
        drop(kept);
        self.more.notify_all();
    }

    fn add_sound(&self, pts: u64, data: &[u8]) {
        let mut kept = self.kept();
        // The computer slept, or was too busy: there is no sound for a while.
        if kept.next_sound.is_some_and(|next| next != pts) {
            kept.start_over();
        }
        kept.next_sound = Some(pts + SOUND);
        let part = Part {
            data: data.into(),
            picture: false,
            keyframe: false,
            pts,
            end: pts + SOUND,
            made: Instant::now(),
        };
        self.add(kept, part);
    }

    /// `part` as a fragment of the file.
    fn fragment(&self, sequence: u32, part: &Part) -> Vec<u8> {
        let &Part {
            pts, end, keyframe, ..
        } = part;
        let data = &*part.data;
        match part.picture {
            true => {
                let frames = &[Picture {
                    pts,
                    keyframe,
                    data,
                }];
                self.muxer
                    .fragment(sequence, Some(Pictures { frames, end }), None)
            }
            false => {
                let frames = &[data];
                self.muxer
                    .fragment(sequence, None, Some(SoundFrames { pts, frames }))
            }
        }
    }

    fn close(&self) {
        self.kept().closed = true;
        self.more.notify_all();
    }
}

impl Body for Arc<Film> {
    fn size(&self) -> Option<u64> {
        None
    }

    fn open(&self, _: u64) -> Result<Box<dyn Read + Send>> {
        let mut kept = self.kept();
        kept.reader += 1;
        Ok(Box::new(Reader {
            number: kept.reader,
            film: self.clone(),
            data: self.muxer.init(),
            position: 0,
            fragments: 0,
        }))
    }
}

/// One connection of the player.
struct Reader {
    number: u32,
    film: Arc<Film>,
    data: Vec<u8>,
    position: usize,
    /// How many it got.
    fragments: u32,
}

impl Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.position == self.data.len() {
            let mut kept = self.film.kept();
            let part = loop {
                if kept.closed || kept.reader != self.number {
                    return Ok(0);
                }
                if self.fragments == 0 {
                    kept.place = kept.keyframe().map(|next| Place {
                        next,
                        ..Place::default()
                    });
                }
                if let Some(part) = kept.read() {
                    break part;
                }
                let more = self.film.more.wait_timeout(kept, STEP);
                kept = more.unwrap_or_else(|e| e.into_inner()).0;
            };
            drop(kept);
            self.fragments = self.fragments.wrapping_add(1);
            (self.data, self.position) = (self.film.fragment(self.fragments, &part), 0);
        }
        let n = buf.len().min(self.data.len() - self.position);
        buf[..n].copy_from_slice(&self.data[self.position..self.position + n]);
        self.position += n;
        Ok(n)
    }
}

/// How fast to play when it is `behind` seconds behind.
fn speed(behind: f64, fast: bool) -> f64 {
    let limit = if fast { CLOSE } else { TOO_FAR };
    if behind > limit {
        FAST
    } else {
        1.0
    }
}

/// The thread that has the receiver's player play the file.
struct Control {
    name: String,
    session: Session,
    server: MediaServer,
    film: Arc<Film>,
    ending: Arc<Ending>,
    /// The number of the request to load it, how often, and when.
    request: u64,
    loads: u32,
    loaded: Instant,
    media: Option<Media>,
    /// Since when it plays.
    plays: Option<Instant>,
    looked: Instant,
    fast: bool,
}

impl Control {
    fn run(mut self) {
        let how = self.follow();
        self.ending.end(how);
        if let Err(e) = self.session.stop_app() {
            debug!("cast: stop: {e}");
        }
    }

    /// Until somebody ends it.
    fn follow(&mut self) -> Result<SinkStatus> {
        self.load()?;
        while !self.ending.stopping() {
            let said = self.session.receive(STEP)?;
            if !self.session.has_app() {
                return Ok(SinkStatus::Finished);
            }
            if let Some(said) = said.filter(|s| s.namespace == namespace::MEDIA) {
                self.take_in(&said)?;
            }
            let state = self.media.as_ref().map(|m| m.playback().state);
            match state {
                Some(PlayState::Taken) => return Ok(SinkStatus::Finished),
                Some(PlayState::Playing) => self.keep_up()?,
                // Its end is one that the player only believes in.
                Some(PlayState::Ended) => self.load_again()?,
                // Somebody paused it there, and may go on.
                Some(PlayState::Paused) => self.loaded = Instant::now(),
                Some(PlayState::Buffering) | None => {
                    if self.loaded.elapsed() > PLAYS_WITHIN {
                        self.load_again()?;
                    }
                }
            }
        }
        Ok(SinkStatus::Finished)
    }

    /// From the last key frame on.
    fn load(&mut self) -> Result<()> {
        let mut headers = Headers::new();
        headers.set("Content-Type", "video/mp4");
        headers.set("Cache-Control", "no-store");
        // It ends with the connection.
        headers.set("Connection", "close");
        let body = Arc::new(self.film.clone());
        let url = self.server.add(Resource { body, headers }, "mp4")?;
        let load = json!({
            "type": "LOAD",
            "media": {
                "contentId": url,
                "contentType": "video/mp4",
                "streamType": "LIVE",
                "metadata": {"metadataType": 0, "title": "CrabPlay"},
            },
            "autoplay": true,
        });
        self.request = self.session.send_app(namespace::MEDIA, load)?;
        self.loads += 1;
        self.loaded = Instant::now();
        (self.media, self.plays, self.fast) = (None, None, false);
        Ok(())
    }

    fn load_again(&mut self) -> Result<()> {
        if !self.server.asked() {
            return Err(self.server.shelf().blocked());
        }
        if self.plays.is_some_and(|t| t.elapsed() > ALL_WELL) {
            self.loads = 0;
        }
        if self.loads >= LOADS {
            return Err(Error::unsupported("the receiver does not show the screen"));
        }
        debug!("cast: {}: loading the picture again", self.name);
        self.load()
    }

    fn take_in(&mut self, said: &Said) -> Result<()> {
        if said.is(namespace::MEDIA, self.request) && said.kind() != "MEDIA_STATUS" {
            debug!("cast: {}: {}", self.name, said.payload);
            return self.load_again();
        }
        if said.kind() != "MEDIA_STATUS" {
            return Ok(());
        }
        let status = &said.payload["status"][0];
        let Some(session) = status["mediaSessionId"].as_i64() else {
            return Ok(());
        };
        if said.is(namespace::MEDIA, self.request) {
            // From now on it is known which one is ours.
            self.media = Some(Media::new(session));
        }
        let Some(media) = &mut self.media else {
            return Ok(());
        };
        if media.session != session {
            if status["playerState"] != "IDLE" {
                media.state = PlayState::Taken;
            }
            return Ok(());
        }
        media.update(status);
        if media.broke_off {
            return self.load_again();
        }
        if media.state == PlayState::Playing {
            self.loaded = Instant::now();
            self.plays.get_or_insert(self.loaded);
            let mut kept = self.film.kept();
            let behind = kept.behind(media.playback().position).max(0.0);
            kept.progress.shown = self.loaded.checked_sub(Duration::from_secs_f64(behind));
        }
        if let Some(rate) = status["playbackRate"].as_f64() {
            self.fast = rate > 1.0;
        }
        Ok(())
    }

    /// Has it play faster while it is far behind.
    fn keep_up(&mut self) -> Result<()> {
        let interval = if self.fast { LOOK_WHEN_FAST } else { LOOK };
        let Some(media) = self
            .media
            .as_ref()
            .filter(|_| self.looked.elapsed() > interval)
        else {
            return Ok(());
        };
        self.looked = Instant::now();
        let number = media.session;
        let behind = self.film.kept().behind(media.playback().position);
        let rate = speed(behind, self.fast);
        trace!("cast: {}: {behind:.2} s behind", self.name);
        // Where it is by now shows in the answer to either.
        let request = if (rate > 1.0) == self.fast {
            json!({"type": "GET_STATUS"})
        } else {
            debug!("cast: {}: {behind:.2} s behind; speed {rate}", self.name);
            json!({"type": "SET_PLAYBACK_RATE", "playbackRate": rate, "mediaSessionId": number})
        };
        self.session.send_app(namespace::MEDIA, request).map(drop)
    }
}

/// What [`Sink::start`] made.
struct Running {
    film: Arc<Film>,
    /// How long a picture is shown, in ticks.
    frame: u64,
    threads: Vec<JoinHandle<()>>,
    timeline: Option<Timeline>,
    sound: Option<sound::Input>,
}

pub struct LiveSink {
    name: String,
    caps: Capabilities,
    /// Until it starts.
    ready: Option<(Session, MediaServer)>,
    running: Option<Running>,
    audio: Option<AudioInfo>,
    clock: SinkClock,
    ending: Arc<Ending>,
}

impl LiveSink {
    /// Launches the player on the receiver at `target`.
    pub fn connect(mut session: Session, target: &Target, sound: bool) -> Result<LiveSink> {
        let server = MediaServer::start(target)?;
        session.launch(DEFAULT_MEDIA_RECEIVER)?;
        if let Err(e) = session.wait_app(DEFAULT_MEDIA_RECEIVER) {
            if let Err(e) = session.stop_app() {
                debug!("cast: {}: {e}", target.label());
            }
            return Err(e);
        }
        let name = target.label();
        info!("cast: {name}: with the player for files, about a second behind");
        Ok(LiveSink {
            name,
            caps: Capabilities {
                max_width: 1920,
                max_height: 1080,
                max_fps: Ratio::integer(offer::FPS),
                modes: offer::modes((1920, 1080), offer::FPS),
                profile: Profile::High,
                audio_rate: sound.then_some(sound::RATE),
                max_bitrate_kbps: Some(offer::MAX_KBPS),
                min_latency_ms: Some(DELAY.as_millis() as u32),
            },
            ready: Some((session, server)),
            running: None,
            audio: None,
            clock: SinkClock::private(Tolerance::DEFAULT),
            ending: Arc::default(),
        })
    }

    fn push_video(&mut self, frame: &EncodedFrame) -> Result<SinkStatus> {
        let running = self.running.as_mut();
        let running = running.ok_or_else(|| Error::protocol("cast: push before start"))?;
        let now = Instant::now();
        let captured = self.clock.instant(frame.pts, VIDEO_CLOCK_RATE, now);
        let mut kept = running.film.kept();
        if kept.keyframe().is_none() && !frame.keyframe {
            return Ok(SinkStatus::Dropped);
        }
        let first = running.timeline.is_none();
        let begins = Timeline { first: captured };
        let timeline = *running.timeline.get_or_insert(begins);
        let pts = timeline.ticks(captured, VIDEO_CLOCK_RATE);
        let pts = pts.max(kept.newest + 1);
        kept.newest = pts;
        let part = Part {
            data: frame.data.clone(),
            picture: true,
            keyframe: frame.keyframe,
            pts,
            end: pts + running.frame,
            made: now,
        };
        running.film.add(kept, part);
        if let (true, Some(audio)) = (first, &self.audio) {
            let film = running.film.clone();
            let mut encoder = aac::Encoder::new(sound::RATE)?;
            let output = Box::new(move |pts: u64, pcm: &[i16]| {
                if let Some((pts, frame)) = encoder.encode(pts, pcm)? {
                    film.add_sound(pts, &frame[aac::ADTS_HEADER..]);
                }
                Ok(())
            });
            let (input, thread) = sound::start(audio, timeline, aac::FRAME, PATIENCE, output)?;
            running.sound = Some(input);
            running.threads.push(thread);
        }
        Ok(SinkStatus::Accepted)
    }

    fn push_audio(&mut self, frame: &EncodedFrame) -> SinkStatus {
        if self.audio.is_none() {
            return SinkStatus::Dropped;
        }
        let Some(sound) = self.running.as_ref().and_then(|r| r.sound.as_ref()) else {
            return SinkStatus::AudioPreroll;
        };
        let captured = self.clock.instant(frame.pts, sound.rate, Instant::now());
        sound.push(captured, frame)
    }
}

impl Sink for LiveSink {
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
        let ready = self.ready.take();
        let (session, server) = ready.ok_or_else(|| Error::protocol("cast: already started"))?;
        self.audio = audio.filter(|_| self.caps.audio_rate.is_some()).cloned();
        let sound = self.audio.as_ref().map(|_| SoundInfo {
            sample_rate: sound::RATE,
            channels: 2,
            // AAC-LC, 48 kHz, stereo.
            config: vec![0x11, 0x90],
        });
        let film = Arc::new(Film::new(Muxer::new(Some(video.clone()), sound, 0)));
        let control = Control {
            name: self.name.clone(),
            session,
            server,
            film: film.clone(),
            ending: self.ending.clone(),
            request: 0,
            loads: 0,
            loaded: Instant::now(),
            media: None,
            plays: None,
            looked: Instant::now(),
            fast: false,
        };
        let thread = spawn("cast-control", move || control.run())?;
        let (num, den) = (u64::from(video.fps.num.max(1)), u64::from(video.fps.den));
        self.running = Some(Running {
            film,
            frame: u64::from(VIDEO_CLOCK_RATE) * den / num,
            threads: vec![thread],
            timeline: None,
            sound: None,
        });
        Ok(())
    }

    fn push(&mut self, frame: &EncodedFrame) -> Result<SinkStatus> {
        if let Some(how) = self.ending.take() {
            return how;
        }
        match frame.track {
            TrackKind::Video => self.push_video(frame),
            TrackKind::Audio => Ok(self.push_audio(frame)),
        }
    }

    fn keyframe_need(&self) -> KeyframeNeed {
        let Some(running) = &self.running else {
            return KeyframeNeed::Required;
        };
        let kept = running.film.kept();
        match kept.keyframe().and_then(|number| kept.part(number)) {
            None => KeyframeNeed::Required,
            Some(keyframe) if keyframe.made.elapsed() > KEYFRAMES => KeyframeNeed::Wanted,
            Some(_) => KeyframeNeed::None,
        }
    }

    fn video_progress(&self) -> VideoProgress {
        let Some(running) = &self.running else {
            return VideoProgress::default();
        };
        let kept = running.film.kept();
        let waits = kept
            .place
            .and_then(|place| Some(kept.part(place.next)?.made.elapsed()));
        VideoProgress {
            backlog: waits.unwrap_or_default(),
            ..kept.progress
        }
    }

    fn stop(&mut self) -> Result<()> {
        self.ending.stop();
        if let Some((mut session, _)) = self.ready.take() {
            return session.stop_app();
        }
        if let Some(running) = &mut self.running {
            running.sound = None;
            running.film.close();
            let deadline = Instant::now() + STOP_JOIN;
            for thread in running.threads.drain(..) {
                join_until(thread, deadline);
            }
        }
        Ok(())
    }
}

impl Drop for LiveSink {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cast::fake::FakeCast;
    use crate::session::contract;

    /// A receiver that lacks the mirroring app.
    fn tv() -> FakeCast {
        let tv = FakeCast::default();
        tv.state().no_mirroring = true;
        tv
    }

    #[test]
    fn keeps_the_contract() {
        contract::sink(tv);
    }

    #[test]
    fn it_plays_faster_until_it_is_close() {
        for (behind, fast, expected) in [
            (2.0, false, FAST),
            (0.9, false, 1.0),
            (0.9, true, FAST),
            (0.6, true, 1.0),
            (-1.0, false, 1.0),
        ] {
            assert_eq!(speed(behind, fast), expected, "{behind} {fast}");
        }
    }

    /// The player reads for two seconds, then nothing for five, and then all
    /// that there is.
    #[test]
    fn what_comes_too_late_is_cut_out() {
        const PICTURE: u64 = 3000;
        // Sound comes later than its picture.
        const LAG: u64 = 20_000;
        for sound in [true, false] {
            let film = Film::new(Muxer::new(None, None, 0));
            let now = Instant::now();
            // What was read: when it was captured, and when it is shown or
            // heard, all in ticks of the video.
            let (mut seen, mut heard) = (Vec::new(), Vec::new());
            let mut read = || {
                while let Some(part) = film.kept().read() {
                    let captured = u64::from_be_bytes(part.data[..].try_into().unwrap());
                    match part.picture {
                        true => seen.push((captured, part.pts)),
                        false => heard.push((captured, part.pts * SOUND_TICKS / SOUND)),
                    }
                }
            };
            for at in 0..7 * 90_000 {
                let made = now - ticks_to_duration(7 * 90_000 - at, VIDEO_CLOCK_RATE);
                let add = |picture, pts: u64, end| {
                    let captured = match picture {
                        true => pts,
                        false => pts * SOUND_TICKS / SOUND,
                    };
                    let part = Part {
                        data: captured.to_be_bytes().into(),
                        picture,
                        keyframe: picture && pts.is_multiple_of(90_000),
                        pts,
                        end,
                        made,
                    };
                    film.add(film.kept(), part);
                };
                if at.is_multiple_of(PICTURE) {
                    add(true, at, at + PICTURE);
                }
                let sounds = at
                    .checked_sub(LAG)
                    .filter(|t| sound && t.is_multiple_of(SOUND_TICKS));
                if let Some(n) = sounds.map(|t| t / SOUND_TICKS) {
                    add(false, n * SOUND, (n + 1) * SOUND);
                }
                if at == 0 {
                    film.kept().place = Some(Place::default());
                }
                // A place takes the parts as late as they are now.
                if at <= 2 * 90_000 && at.is_multiple_of(PICTURE) {
                    read();
                }
            }
            read();
            // There is no hole in the sound, and none that shows in the
            // picture: it goes on with the last key frame.
            assert!(heard.windows(2).all(|w| w[1].1 - w[0].1 == SOUND_TICKS));
            let steps = || seen.windows(2).map(|w| w[1].1 - w[0].1);
            assert!(steps().all(|d| (1..PICTURE + SOUND_TICKS).contains(&d)));
            let after = seen.iter().position(|(at, _)| *at == 6 * 90_000).unwrap();
            assert!(seen[after - 1].0 <= 2 * 90_000);
            // They still belong together, only earlier.
            let cut = 6 * 90_000 - seen[after].1;
            assert!(cut > 7 * 90_000 / 2, "{cut}");
            let moved = |&(captured, shown): &(u64, u64)| captured - shown == cut;
            assert!(seen[after..].iter().all(moved));
            assert_eq!(heard.is_empty(), !sound);
            assert!(heard.iter().rev().take(30).all(moved));
            assert_eq!(film.kept().progress.dropped, 4 * 30 - 1);
        }
    }

    /// The player loads the film again rather than wait for sound that there
    /// never was, as after the computer slept.
    #[test]
    fn a_hole_in_the_sound_ends_the_film() {
        let film = Arc::new(Film::new(Muxer::new(None, None, 0)));
        let keyframe = |pts| Part {
            data: [7].into(),
            picture: true,
            keyframe: true,
            pts,
            end: pts + 1,
            made: Instant::now(),
        };
        film.add(film.kept(), keyframe(0));
        let (mut buf, mut reader) = ([0; 4096], film.open(0).unwrap());
        assert!(reader.read(&mut buf).unwrap() > 0);
        assert!(reader.read(&mut buf).unwrap() > 0);
        film.add_sound(0, &[1]);
        film.add_sound(SOUND, &[1]);
        assert!(reader.read(&mut buf).unwrap() > 0);
        film.add_sound(SOUND * 100, &[1]);
        assert_eq!(reader.read(&mut buf).unwrap(), 0);
        // From the next key frame on.
        assert_eq!(film.kept().keyframe(), None);
        film.add(film.kept(), keyframe(200_000));
        film.add_sound(SOUND * 101, &[1]);
        let mut reader = film.open(0).unwrap();
        for _ in 0..3 {
            assert!(reader.read(&mut buf).unwrap() > 0);
        }
    }

    /// The fake receiver takes no sound with a hole in it.
    #[test]
    fn a_slow_network_makes_no_hole() {
        use crate::session::contract::{picture, video, Screen, FPS};
        use crate::types::PCM_FRAME;
        let tv = tv();
        let wish = crate::types::Wish {
            latency_ms: None,
            audio: true,
            explicit_size: false,
            again: false,
        };
        let mut sink = tv.connect(&wish).unwrap();
        let stereo = AudioInfo {
            sample_rate: 48_000,
            channels: 2,
        };
        sink.start(&video(), Some(&stereo)).unwrap();
        let start = Instant::now();
        let mut sounds = 0;
        for n in 0..FPS * 9 {
            let due = start + Duration::from_secs(1) * n / FPS;
            std::thread::sleep(due.saturating_duration_since(Instant::now()));
            if n == FPS * 2 {
                tv.slow_down(20_000);
            } else if n == FPS * 6 {
                tv.slow_down(0);
                tv.pictures();
            }
            let keyframe = sink.keyframe_need() != KeyframeNeed::None;
            sink.push(&picture(n, keyframe, 10_000)).unwrap();
            while sounds * u64::from(PCM_FRAME) <= u64::from(n) * 48_000 / u64::from(FPS) {
                let frame = EncodedFrame {
                    track: TrackKind::Audio,
                    pts: sounds * u64::from(PCM_FRAME),
                    keyframe: true,
                    data: vec![1; PCM_FRAME as usize * 4].into(),
                };
                sink.push(&frame).unwrap();
                sounds += 1;
            }
        }
        assert!(sink.video_progress().dropped > 30);
        assert!(tv.pictures().len() > 60, "it does not come back");
        sink.stop().unwrap();
    }

    /// As the command line sends it, through every layer.
    #[cfg(feature = "ffmpeg")]
    #[test]
    fn a_film_plays_as_it_is_made() {
        use crate::ctx::Ctx;
        use crate::media::ffmpeg::{command, tests::real_ffmpeg};
        use crate::media::oracle;
        use crate::net::target::Wanted;
        use crate::opts::InputSpec;
        use crate::storage::Storage;
        let Some((bin, _)) = real_ffmpeg() else {
            return;
        };
        let dir = crate::storage::tests::temp_dir("cast-live");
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
            .args(["-f", "lavfi", "-i", "sine=440:r=44100", "-t", "6"])
            .args(["-c:v", "libx264", "-preset", "ultrafast", "-c:a", "flac"])
            .arg(&film)
            .status();
        assert!(made.unwrap().success());
        let tv = tv();
        // It takes the picture, but no file.
        tv.state().refuses = vec!["application/x-mpegurl"];
        tv.state().shown.recorded = Some(Default::default());
        let mut opts = crate::Options::new().play_options(InputSpec::Path(film.into()));
        opts.to = vec![Wanted::Device(Box::new(tv.receiver()))];
        let ctx = Ctx::new(Storage::memory());
        let result = crate::session::play(opts, crate::session::Frames::none(), &ctx);
        std::fs::remove_dir_all(&dir).unwrap();
        result.unwrap();

        let log = tv.state().log.join(", ");
        assert!(log.contains("LAUNCH 0F5096E8, LAUNCH CC1AD845"), "{log}");
        assert!(
            log.contains("SET_PLAYBACK_RATE 1.5, SET_PLAYBACK_RATE 1"),
            "{log}"
        );
        let shown = std::mem::take(&mut tv.state().shown);
        let (file, _) = shown.recorded.unwrap();
        let packets = oracle::packets(&file);
        let times = |stream| packets.iter().filter(move |p| p.0 == stream).map(|p| p.1);
        let (pictures, sounds): (Vec<u64>, Vec<u64>) = (times(0).collect(), times(1).collect());
        assert!(pictures.len() > 140, "{}", pictures.len());
        assert!(sounds.windows(2).all(|w| w[1] - w[0] == 1024));
        assert!(sounds.len() > 46 * 55 / 10, "{}", sounds.len());
        // ffmpeg decodes all of it.
        oracle::read_back("ffmpeg", &file, "-f null -");
    }
}
