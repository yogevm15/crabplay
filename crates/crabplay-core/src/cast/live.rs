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
/// Further behind than this it plays faster, until it is that close.
const TOO_FAR: f64 = 1.0;
const CLOSE: f64 = 0.4;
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

/// What the network does not take for this long is left out, up to the next
/// key frame.
const MAX_BEHIND: Duration = Duration::from_secs(1);
/// What is kept for a player that connects again, if it is not too much.
const MAX_KEPT: usize = 16 << 20;
/// The longest that it has to wait for a key frame to begin with.
const KEYFRAMES: Duration = Duration::from_secs(1);
/// When sound that is missing becomes silence.
const PATIENCE: Duration = Duration::from_millis(250);

/// How long `stop` waits for the threads, that is for the player to end.
const STOP_JOIN: Duration = Duration::from_millis(2500);

/// A piece of the file.
struct Part {
    data: Arc<[u8]>,
    picture: bool,
    keyframe: bool,
    made: Instant,
}

/// The file, as far as it is still of use.
struct Kept {
    parts: VecDeque<Part>,
    bytes: usize,
    /// The number of the first part.
    first: u64,
    /// The connection that came last. Players open one to look, and then
    /// another one to play.
    reader: u32,
    /// The part that it reads next, once it reads.
    next: Option<u64>,
    /// It ends here.
    closed: bool,
    progress: VideoProgress,
    /// The timestamp of the last picture.
    newest: u64,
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

    /// Forgets the parts before `number`.
    fn forget(&mut self, number: u64) {
        while self.first < number {
            let Some(part) = self.parts.pop_front() else {
                return;
            };
            // Until the player reads, nobody misses anything.
            let missed = self.next.is_some_and(|next| self.first >= next);
            self.progress.dropped += u64::from(part.picture && missed);
            self.bytes -= part.data.len();
            self.first += 1;
        }
    }

    /// Has the player go on with the last key frame if what it reads next has
    /// waited too long.
    fn skip_late(&mut self) {
        let Some(next) = self.next else { return };
        let late = |p: &Part| p.made.elapsed() > MAX_BEHIND;
        if self.part(next).is_some_and(late) {
            if let Some(keyframe) = self.keyframe().filter(|&keyframe| keyframe > next) {
                debug!("cast: the receiver is too slow; skipping to a key frame");
                self.forget(keyframe);
                self.next = Some(keyframe);
            }
        }
    }

    /// The part for the player to read next.
    fn read(&mut self) -> Option<Arc<[u8]>> {
        self.skip_late();
        let next = self.next?;
        let part = self.part(next)?;
        let (data, picture) = (part.data.clone(), part.picture);
        self.next = Some(next + 1);
        self.progress.sent += u64::from(picture);
        self.progress.bytes_sent += data.len() as u64;
        Some(data)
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
            kept: Mutex::new(Kept {
                parts: VecDeque::new(),
                bytes: 0,
                first: 0,
                reader: 0,
                next: None,
                closed: false,
                progress: VideoProgress::default(),
                newest: 0,
            }),
            more: Condvar::new(),
        }
    }

    fn kept(&self) -> MutexGuard<'_, Kept> {
        self.kept.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn add(&self, mut kept: MutexGuard<'_, Kept>, data: Vec<u8>, picture: bool, keyframe: bool) {
        kept.bytes += data.len();
        kept.parts.push_back(Part {
            data: data.into(),
            picture,
            keyframe,
            made: Instant::now(),
        });
        kept.skip_late();
        // Whoever comes later begins with the last key frame.
        let last = kept.keyframe().unwrap_or(kept.first);
        let used = kept.next.map_or(last, |next| next.min(last));
        kept.forget(used);
        if kept.bytes > MAX_KEPT {
            // Without a key frame, no more is taken until there is one.
            let all = kept.first + kept.parts.len() as u64;
            kept.forget(all);
            kept.next = kept.next.map(|_| all);
        }
        drop(kept);
        self.more.notify_all();
    }

    /// The number of the next fragment.
    fn sequence(kept: &Kept) -> u32 {
        (kept.first + kept.parts.len() as u64) as u32 + 1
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
            data: self.muxer.init().into(),
            position: 0,
            began: false,
        }))
    }
}

/// One connection of the player.
struct Reader {
    number: u32,
    film: Arc<Film>,
    data: Arc<[u8]>,
    position: usize,
    began: bool,
}

impl Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.position == self.data.len() {
            let mut kept = self.film.kept();
            loop {
                if kept.closed || kept.reader != self.number {
                    return Ok(0);
                }
                if !self.began {
                    kept.next = kept.keyframe();
                    self.began = kept.next.is_some();
                }
                if let Some(data) = self.began.then(|| kept.read()).flatten() {
                    (self.data, self.position) = (data, 0);
                    break;
                }
                let more = self.film.more.wait_timeout(kept, STEP);
                kept = more.unwrap_or_else(|e| e.into_inner()).0;
            }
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
        if let Err(e) = media.update(status) {
            debug!("cast: {}: {e}", self.name);
            return self.load_again();
        }
        if media.state == PlayState::Playing {
            self.loaded = Instant::now();
            self.plays.get_or_insert(self.loaded);
            let mut kept = self.film.kept();
            let newest = ticks_to_duration(kept.newest, VIDEO_CLOCK_RATE);
            let behind = newest.saturating_sub(media.playback().position);
            kept.progress.shown = self.loaded.checked_sub(behind);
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
        let newest = self.film.kept().newest as f64 / f64::from(VIDEO_CLOCK_RATE);
        let behind = newest - media.playback().position.as_secs_f64();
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
        let pictures = Pictures {
            frames: &[Picture {
                pts,
                keyframe: frame.keyframe,
                data: &frame.data,
            }],
            end: pts + running.frame,
        };
        let sequence = Film::sequence(&kept);
        let data = running.film.muxer.fragment(sequence, Some(pictures), None);
        running.film.add(kept, data, true, frame.keyframe);
        if let (true, Some(audio)) = (first, &self.audio) {
            let film = running.film.clone();
            let mut encoder = aac::Encoder::new(sound::RATE)?;
            let output = Box::new(move |pts: u64, pcm: &[i16]| {
                if let Some((pts, frame)) = encoder.encode(pts, pcm)? {
                    let frames = &[&frame[aac::ADTS_HEADER..]][..];
                    let kept = film.kept();
                    let sequence = Film::sequence(&kept);
                    let sound = SoundFrames { pts, frames };
                    let data = film.muxer.fragment(sequence, None, Some(sound));
                    film.add(kept, data, false, false);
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
            .next
            .and_then(|next| Some(kept.part(next)?.made.elapsed()));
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
            (0.3, true, 1.0),
            (-1.0, false, 1.0),
        ] {
            assert_eq!(speed(behind, fast), expected, "{behind} {fast}");
        }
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
