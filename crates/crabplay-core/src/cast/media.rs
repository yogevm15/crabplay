//! Files on a Cast receiver: its Default Media Receiver, a web page with a
//! video player, plays them from a URL.
//!
//! It plays most files as they are. The others are converted while it plays
//! them. What it can play it does not say, and it depends on the receiver, so
//! a file that only some play is tried first.
//!
//! Sources: <https://developers.google.com/cast/docs/media> (formats),
//! `/media/messages` and `/media/streaming_protocols` there.

use std::time::{Duration, Instant};

use serde_json::{json, Value};

#[cfg(feature = "ffmpeg")]
use super::hls::{self, Hls};
use super::proto::namespace;
use super::session::{taken, Said, Session, STEP};
use crate::ctx::Ctx;
use crate::error::{Error, Result};
use crate::media::item::{AudioTrack, Contents, Item, Refused, VideoTrack};
use crate::net::http::Headers;
use crate::net::serve::{MediaServer, Resource};
use crate::net::target::Target;
use crate::storage::Memory;
use crate::types::{PlayState, Playback, Player, BROKE_OFF};

/// Google's app that plays any URL.
pub const DEFAULT_MEDIA_RECEIVER: &str = "CC1AD845";

/// How long a file may take to play before it counts as refused, or the
/// receiver as cut off from this computer if it did not ask for the file.
const PLAYS_WITHIN: Duration = Duration::from_secs(15);
/// The same for the last form of the file that there is: a slow computer
/// needs its time to convert it.
const LAST_PLAYS_WITHIN: Duration = Duration::from_secs(60);
/// How long the receiver may take to answer a command.
const ANSWER: Duration = Duration::from_secs(5);
/// How often to ask for the position. The receiver tells everything else.
const ASK_AGAIN: Duration = Duration::from_secs(5);
/// Waits for more data that are shorter are not worth mentioning.
const STALLED: Duration = Duration::from_secs(5);
/// How close to its end a file is over that nobody says anything about.
const NEAR_END: Duration = Duration::from_secs(5);
/// How long a film goes on without us, at the least: what receivers have in their
/// memory. One that breaks off a little later is only loaded once too often, but
/// one that was over would lose its end.
const ALONE: Duration = Duration::from_secs(30);
/// How often the player may close before anything played. On some TVs it does
/// so when it is the first thing to run.
const LAUNCHES: u32 = 3;

/// The bit in `supportedMediaCommands` for seeking.
const SEEK: u64 = 2;

/// The key in the [`Memory`] for the files that the receiver did not play.
const REFUSED: &str = "cast.refused";

/// Connects a receiver that plays files by itself.
pub fn connect_player(target: &Target, ctx: &Ctx) -> Result<Box<dyn Player>> {
    Ok(Box::new(CastPlayer {
        session: Session::connect(target, ctx)?,
        target: target.clone(),
        name: target.label(),
        ctx: ctx.clone(),
        media: None,
        before: None,
        asked: Instant::now(),
        #[cfg(feature = "ffmpeg")]
        hls: None,
    }))
}

struct CastPlayer {
    target: Target,
    name: String,
    ctx: Ctx,
    session: Session,
    /// What plays there, for us once it is loaded.
    media: Option<Media>,
    /// The number of what played there before.
    before: Option<i64>,
    /// When it was last asked how it stands.
    asked: Instant,
    /// The file under conversion.
    #[cfg(feature = "ffmpeg")]
    hls: Option<Hls>,
}

/// How a file plays, as the receiver said last.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Media {
    /// Its number: every file that is loaded gets another one.
    pub session: i64,
    pub state: PlayState,
    /// The receiver could not play it to its end.
    pub broke_off: bool,
    /// Waiting for data, since then.
    waits: Option<Instant>,
    position: Duration,
    /// When it was there.
    at: Instant,
    duration: Option<Duration>,
    seekable: bool,
    /// How long it may go on without us.
    alone: Duration,
}

impl Media {
    pub fn new(session: i64) -> Media {
        Media {
            session,
            state: PlayState::Buffering,
            broke_off: false,
            waits: None,
            position: Duration::ZERO,
            at: Instant::now(),
            duration: None,
            seekable: false,
            alone: ALONE,
        }
    }

    /// Takes in what a `MEDIA_STATUS` says about it.
    pub fn update(&mut self, status: &Value) {
        // Once it is over, it may be at 0.
        let before = self.playback();
        let seconds = |v: &Value| Duration::try_from_secs_f64(v.as_f64()?).ok();
        self.position = seconds(&status["currentTime"]).unwrap_or(self.position);
        self.at = Instant::now();
        // It is only there when it is news.
        self.duration = seconds(&status["media"]["duration"]).or(self.duration);
        if let Some(commands) = status["supportedMediaCommands"].as_u64() {
            self.seekable = commands & SEEK != 0;
        }
        let waited = self.waits.take();
        let reason = status["idleReason"].as_str();
        self.state = match (status["playerState"].as_str(), reason) {
            (Some("PLAYING"), _) => PlayState::Playing,
            (Some("PAUSED"), _) => PlayState::Paused,
            (Some("IDLE"), Some("FINISHED")) => PlayState::Ended,
            (Some("IDLE"), Some("CANCELLED" | "INTERRUPTED")) => PlayState::Taken,
            (Some("IDLE"), Some("ERROR")) => {
                self.broke_off = true;
                self.state
            }
            (Some("IDLE"), _) if self.state != PlayState::Buffering => {
                return self.is_over(before);
            }
            _ => {
                self.waits = waited.or(Some(self.at));
                self.state
            }
        };
    }

    /// It is over, but nobody says why: it played to its end, or the receiver
    /// gave up while nobody was listening. It was at `before`.
    fn is_over(&mut self, before: Playback) {
        let end = before.duration.unwrap_or_default();
        match before.position + NEAR_END < end {
            true => self.broke_off = true,
            false => self.state = PlayState::Ended,
        }
    }

    pub fn playback(&self) -> Playback {
        let moves = self.state == PlayState::Playing && self.waits.is_none();
        let since = if moves {
            self.at.elapsed().min(self.alone)
        } else {
            Duration::ZERO
        };
        let end = self.duration.unwrap_or(Duration::MAX);
        let stalled = self.waits.is_some_and(|since| since.elapsed() > STALLED);
        Playback {
            state: if stalled {
                PlayState::Buffering
            } else {
                self.state
            },
            position: self.position.saturating_add(since).min(end),
            duration: self.duration,
            seekable: self.seekable,
        }
    }
}

/// How the receiver gets a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Form {
    AsItIs,
    /// As HLS, with the video as it is or encoded again.
    #[cfg(feature = "ffmpeg")]
    Hls {
        copy_video: bool,
    },
}

/// How well receivers play a track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Plays {
    All,
    Some,
    None,
}

/// The H.264 of the first Chromecast, or what only later ones play.
fn plays_video(v: &VideoTrack) -> Plays {
    let common = matches!(
        &*v.profile,
        "Constrained Baseline" | "Baseline" | "Main" | "High"
    );
    let small = v.width.max(v.height) <= 1920 && v.width.min(v.height) <= 1080;
    match &*v.codec {
        "h264" if common && v.level <= 41 && small => Plays::All,
        "h264" if common => Plays::Some,
        "h264" => Plays::None,
        "vp8" => Plays::All,
        "hevc" | "vp9" | "av1" => Plays::Some,
        _ => Plays::None,
    }
}

fn plays_audio(a: &AudioTrack) -> bool {
    let known = matches!(&*a.codec, "aac" | "mp3" | "opus" | "vorbis" | "flac");
    // More channels than two many receivers only pass on, or stay silent.
    (known || a.codec.starts_with("pcm_s")) && a.channels <= 2 && a.sample_rate <= 96_000
}

/// The type of a file that receivers play as it is, and how many do.
fn plays(contents: &Contents) -> Plays {
    let video = contents.video.as_ref().map_or(Plays::All, plays_video);
    let known = match &*contents.mime {
        // Of uncompressed sound, only WAV files.
        "video/mp4" | "audio/mp4" | "video/webm" | "audio/webm" => {
            let pcm = |a: &AudioTrack| a.codec.starts_with("pcm_");
            !contents.audio.as_ref().is_some_and(pcm)
        }
        "audio/mpeg" | "audio/aac" | "audio/flac" | "audio/ogg" | "audio/wav" => true,
        _ => false,
    };
    match known && contents.audio.as_ref().is_none_or(plays_audio) {
        true => video,
        false => Plays::None,
    }
}

/// The forms of a file to try, the best first. `refused`: this receiver is
/// known not to play such files.
fn forms(contents: &Contents, convertible: bool, refused: bool) -> Vec<Form> {
    let mut forms = Vec::new();
    if plays(contents) != Plays::None && !(refused && convertible) {
        forms.push(Form::AsItIs);
    }
    #[cfg(feature = "ffmpeg")]
    if convertible {
        // Keyframes can only be found quickly in these.
        let indexed = matches!(&*contents.mime, "video/x-matroska" | "video/mp4");
        let video = contents.video.as_ref();
        // The copy would not say that it has to be turned.
        let copies = |v: &VideoTrack| v.codec == "h264" && !v.rotated;
        let h264 = video.is_some_and(|v| copies(v) && plays_video(v) != Plays::None);
        if forms.is_empty() && indexed && h264 && !refused {
            forms.push(Form::Hls { copy_video: true });
        }
        forms.push(Form::Hls { copy_video: false });
    }
    forms
}

/// What came of a file that the receiver was given.
enum Outcome {
    Plays,
    /// It does not play it, for that reason.
    Refused(String),
    TooSlow,
    /// Its player is gone.
    Closed,
    /// Somebody else has it play something.
    Taken,
}

impl CastPlayer {
    fn ids(&self) -> Vec<String> {
        let receiver = self.target.receiver.as_ref();
        receiver.map(|r| r.ids()).unwrap_or_default()
    }

    /// The files that this receiver did not play.
    fn refused(&self) -> Refused {
        let memory = Memory::load(&self.ctx.storage);
        Refused::parse(memory.get(&self.ids(), REFUSED).unwrap_or_default())
    }

    /// From now on, it gets such files converted at once.
    fn remember_refused(&self, contents: &Contents) {
        let mut all = self.refused();
        all.add(contents);
        let value = all.to_string();
        if let Err(e) = Memory::set(&self.ctx.storage, &self.ids(), REFUSED, Some(&value)) {
            debug!("{}: {e}", self.name);
        }
    }

    /// Serves `item` in this form; returns what tells the receiver to play it.
    fn offer(
        &mut self,
        item: &Item,
        form: Form,
        server: &MediaServer,
        at: Duration,
    ) -> Result<Value> {
        let contents = &item.contents;
        let mut media = match form {
            Form::AsItIs => {
                let mut headers = Headers::new();
                headers.set("Content-Type", &*contents.mime);
                let body = item.file.clone();
                let url = server.add(Resource { body, headers }, contents.extension())?;
                json!({"contentId": url, "contentType": contents.mime})
            }
            #[cfg(feature = "ffmpeg")]
            Form::Hls { copy_video } => {
                let converter = item.converter.as_ref();
                let converter = converter.ok_or_else(|| Error::unsupported("no converter"))?;
                let hls = Hls::new(converter, contents, copy_video, &self.ctx.stop)?;
                let hls = self.hls.insert(hls);
                let mut media = json!({
                    "contentId": hls.serve(server, at)?,
                    "contentType": hls::PLAYLIST,
                    // Else it takes the segments for MPEG-TS.
                    "hlsSegmentFormat": "fmp4",
                });
                if contents.video.is_some() {
                    media["hlsVideoSegmentFormat"] = "fmp4".into();
                }
                media
            }
        };
        // Music looks different from a video.
        let kind = if contents.video.is_some() { 0 } else { 3 };
        media["metadata"] = json!({"metadataType": kind, "title": item.title});
        media["streamType"] = "BUFFERED".into();
        if let Some(duration) = contents.duration {
            media["duration"] = duration.as_secs_f64().into();
        }
        let load = json!({
            "type": "LOAD",
            "media": media,
            "autoplay": true,
            "currentTime": at.as_secs_f64(),
        });
        Ok(load)
    }

    /// Has the receiver `load` a file, and waits until it plays. `last`: there
    /// is no other form of it.
    fn start(&mut self, load: Value, server: &MediaServer, last: bool) -> Result<Outcome> {
        self.before = self.media.take().map(|m| m.session).or(self.before);
        let load = self.session.send_app(namespace::MEDIA, load)?;
        // If it never asked for the file, that says nothing about the file.
        let refused = |why| match server.asked() {
            true => Ok(Outcome::Refused(why)),
            false => Err(server.shelf().blocked()),
        };
        let since = Instant::now();
        while self.session.has_app() {
            self.session.check_stop()?;
            let waited = since.elapsed();
            if waited > PLAYS_WITHIN && !server.asked() {
                return Err(server.shelf().blocked());
            }
            if waited > PLAYS_WITHIN && !last {
                return Ok(Outcome::TooSlow);
            }
            if waited > LAST_PLAYS_WITHIN {
                return Err(Error::timeout("the receiver does not begin to play"));
            }
            let Some(said) = self.session.receive(STEP)? else {
                continue;
            };
            if said.is(namespace::MEDIA, load) {
                if said.kind() == "LOAD_CANCELLED" {
                    // Another sender loaded something after us.
                    self.media.insert(Media::new(0)).state = PlayState::Taken;
                    return Ok(Outcome::Taken);
                }
                if said.kind() != "MEDIA_STATUS" {
                    let code = &said.payload["detailedErrorCode"];
                    return refused(format!("{} {code}", said.kind()));
                }
                // The answer is about our file, whatever came before.
                let ours = said.payload["status"][0]["mediaSessionId"].as_i64();
                self.media = self.media.filter(|m| Some(m.session) == ours);
                self.before = None;
            }
            self.take_in(&said);
            if self.media.is_some_and(|m| m.broke_off) {
                return refused(said.payload.to_string());
            }
            let state = self.media.map(|m| m.state);
            if matches!(state, Some(PlayState::Playing | PlayState::Paused)) {
                return Ok(Outcome::Plays);
            }
        }
        Ok(match self.session.is_idle() {
            true => Outcome::Closed,
            false => Outcome::Taken,
        })
    }

    /// Takes in what the player says.
    fn take_in(&mut self, said: &Said) {
        if said.namespace != namespace::MEDIA || said.kind() != "MEDIA_STATUS" {
            return;
        }
        let status = &said.payload["status"][0];
        let Some(session) = status["mediaSessionId"].as_i64() else {
            // Nothing is loaded any more.
            if let Some(media) = &mut self.media {
                media.is_over(media.playback());
            }
            return;
        };
        match &mut self.media {
            Some(media) if media.session == session => media.update(status),
            Some(media) => {
                if status["playerState"] != "IDLE" {
                    media.state = PlayState::Taken;
                }
            }
            None if self.before == Some(session) => {}
            None => self.media.insert(Media::new(session)).update(status),
        }
    }

    /// Sends a request to the player; whether it answered. If not, that is no
    /// loss: the connection tells when the receiver is gone.
    fn ask(&mut self, request: Value) -> Result<bool> {
        let request = self.session.send_app(namespace::MEDIA, request)?;
        let until = Instant::now() + ANSWER;
        while Instant::now() < until && self.session.has_app() {
            self.session.check_stop()?;
            let Some(said) = self.session.receive(STEP)? else {
                continue;
            };
            let answer = said.is(namespace::MEDIA, request);
            if answer && said.kind() != "MEDIA_STATUS" {
                return Err(Error::protocol(format!("cast: {}", said.kind())));
            }
            self.take_in(&said);
            if answer {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// [`ask`](Self::ask) about the file that plays.
    fn command(&mut self, mut request: Value) -> Result<()> {
        if let Some(media) = &self.media {
            request["mediaSessionId"] = media.session.into();
            self.ask(request)?;
        }
        Ok(())
    }
}

impl Player for CastPlayer {
    fn name(&self) -> &str {
        &self.name
    }

    fn load(&mut self, item: &Item, server: &MediaServer, at: Duration) -> Result<()> {
        let contents = &item.contents;
        #[cfg(feature = "ffmpeg")]
        let convertible = item.converter.is_some() && contents.duration.is_some();
        #[cfg(not(feature = "ffmpeg"))]
        let convertible = false;
        let known = self.refused().has(contents);
        let forms = forms(contents, convertible, known);
        let mut refused_as_it_is = false;
        let mut launches = 0;
        let mut i = 0;
        while let Some(&form) = forms.get(i) {
            let last = i + 1 == forms.len();
            let launch = !self.session.has_app();
            let joins = launch && !self.session.launch(DEFAULT_MEDIA_RECEIVER)?;
            // The file is made ready while the player starts.
            let load = self.offer(item, form, server, at);
            if launch {
                launches += 1;
                self.session.wait_app(DEFAULT_MEDIA_RECEIVER)?;
            }
            if joins {
                // To know what plays there now, which is not ours.
                if let Err(e) = self.ask(json!({"type": "GET_STATUS"})) {
                    debug!("{}: {e}", self.name);
                }
            }
            let outcome = match load {
                Err(e) if last => return Err(e),
                Err(e) => {
                    info!("{}: {form:?}: {e}", self.name);
                    i += 1;
                    continue;
                }
                Ok(load) => self.start(load, server, last)?,
            };
            match outcome {
                Outcome::Plays => {
                    if let Some(media) = &mut self.media {
                        media.duration = media.duration.or(contents.duration);
                        if contents.video.is_none() {
                            // It has the whole song.
                            media.alone = Duration::MAX;
                        }
                    }
                    // What all receivers play was not refused for its kind.
                    if refused_as_it_is && plays(contents) == Plays::Some {
                        self.remember_refused(contents);
                    }
                    return Ok(());
                }
                Outcome::Refused(why) => {
                    info!("{} does not play {form:?}: {why}", self.name);
                    refused_as_it_is |= form == Form::AsItIs;
                    i += 1;
                }
                Outcome::TooSlow => {
                    info!("{} takes too long with {form:?}", self.name);
                    i += 1;
                }
                Outcome::Closed if launches < LAUNCHES => {}
                Outcome::Closed => {
                    return Err(Error::closed("the receiver's player closes at once"))
                }
                Outcome::Taken => return Err(taken()),
            }
        }
        Err(Error::unsupported("the receiver does not play this file"))
    }

    fn set_playing(&mut self, on: bool) -> Result<()> {
        self.command(json!({"type": if on { "PLAY" } else { "PAUSE" }}))
    }

    fn seek(&mut self, to: Duration) -> Result<()> {
        let paused = self.media.is_some_and(|m| m.state == PlayState::Paused);
        self.command(json!({
            "type": "SEEK",
            "currentTime": to.as_secs_f64(),
            "resumeState": if paused { "PLAYBACK_PAUSE" } else { "PLAYBACK_START" },
        }))
    }

    fn status(&mut self, wait: Duration) -> Result<Playback> {
        if self.asked.elapsed() > ASK_AGAIN && self.session.has_app() {
            self.asked = Instant::now();
            let request = json!({"type": "GET_STATUS"});
            self.session.send_app(namespace::MEDIA, request)?;
        }
        if let Some(said) = self.session.receive(wait)? {
            self.take_in(&said);
        }
        let runs = self.session.has_app();
        let media = self.media.as_mut();
        let media = media.ok_or_else(|| Error::usage("no file is loaded"))?;
        if !runs && media.state != PlayState::Ended {
            media.state = PlayState::Taken;
        }
        if media.broke_off && media.state != PlayState::Taken {
            let e = Error::protocol("the receiver cannot play the file any further");
            return Err(e.with_code(BROKE_OFF));
        }
        Ok(media.playback())
    }

    fn reconnect(&mut self) -> Result<()> {
        let mut session = Session::connect(&self.target, &self.ctx)?;
        session.resume(&self.session)?;
        self.session = session;
        if self.session.has_app() && !self.ask(json!({"type": "GET_STATUS"}))? {
            return Err(Error::timeout("the receiver's player does not answer"));
        }
        Ok(())
    }

    fn stop(&mut self) -> Result<()> {
        #[cfg(feature = "ffmpeg")]
        {
            self.hls = None;
        }
        match self.media {
            Some(media) if media.state == PlayState::Taken => Ok(()),
            _ => self.session.stop_app(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cast::fake::FakeCast;
    use crate::events::{EndReason, Event, Events, ReceiverState};
    use crate::media::item::AudioTrack;
    use crate::net::target::Wanted;
    use crate::opts::FileOptions;
    use crate::session::{
        contract::{self, film, Renderer, LENGTH},
        play_item, Remote,
    };
    use crate::storage::Storage;
    use std::sync::{mpsc, Arc, Mutex};

    #[test]
    fn keeps_the_contract() {
        contract::player(FakeCast::default);
    }

    fn contents(mime: &str, video: Option<(&str, &str, u32)>, audio: &str) -> Contents {
        let mut contents = film().contents;
        contents.mime = mime.into();
        contents.video = video.map(|(codec, profile, level)| VideoTrack {
            codec: codec.into(),
            profile: profile.into(),
            level,
            ..contents.video.clone().unwrap()
        });
        contents.audio = Some(AudioTrack {
            codec: audio.into(),
            ..contents.audio.clone().unwrap()
        });
        contents
    }

    #[test]
    fn a_file_is_only_converted_when_it_has_to_be() {
        let (mp4, mkv) = ("video/mp4", "video/x-matroska");
        let h264 = Some(("h264", "High", 40));
        let later = Some(("hevc", "Main 10", 153));
        for (mime, video, audio, expected) in [
            (mp4, h264, "aac", Plays::All),
            (mp4, Some(("h264", "High", 52)), "aac", Plays::Some),
            (mp4, later, "aac", Plays::Some),
            ("video/webm", Some(("vp8", "", 0)), "vorbis", Plays::All),
            (mp4, Some(("h264", "High 10", 40)), "aac", Plays::None),
            (mp4, Some(("mpeg4", "Simple", 1)), "mp3", Plays::None),
            (mp4, h264, "ac3", Plays::None),
            (mp4, h264, "pcm_s16le", Plays::None),
            (mkv, h264, "aac", Plays::None),
            ("video/mp2t", h264, "aac", Plays::None),
            ("audio/mp4", None, "aac", Plays::All),
            ("audio/mp4", None, "alac", Plays::None),
            ("audio/wav", None, "pcm_s24le", Plays::All),
            ("audio/flac", None, "flac", Plays::All),
            ("", None, "wmav2", Plays::None),
        ] {
            let contents = contents(mime, video, audio);
            assert_eq!(plays(&contents), expected, "{contents:?}");
        }
        let mut surround = contents(mp4, h264, "aac");
        surround.audio.as_mut().unwrap().channels = 6;
        assert_eq!(plays(&surround), Plays::None);
        let mut uhd = contents(mp4, h264, "aac");
        uhd.video.as_mut().unwrap().width = 3840;
        assert_eq!(plays(&uhd), Plays::Some);
    }

    #[cfg(feature = "ffmpeg")]
    #[test]
    fn the_least_conversion_comes_first() {
        use Form::*;
        let (copied, encoded) = (Hls { copy_video: true }, Hls { copy_video: false });
        let (mp4, mkv) = ("video/mp4", "video/x-matroska");
        let h264 = Some(("h264", "High", 40));
        let later = Some(("hevc", "Main 10", 153));
        for (mime, video, audio, refused, expected) in [
            (mp4, h264, "aac", false, vec![AsItIs, encoded]),
            (mp4, later, "aac", false, vec![AsItIs, encoded]),
            (mp4, later, "aac", true, vec![encoded]),
            (mp4, h264, "ac3", false, vec![copied, encoded]),
            (mkv, h264, "aac", false, vec![copied, encoded]),
            (mkv, later, "aac", false, vec![encoded]),
            ("video/mp2t", h264, "aac", false, vec![encoded]),
            ("audio/mpeg", None, "mp3", false, vec![AsItIs, encoded]),
            ("", None, "wmav2", false, vec![encoded]),
        ] {
            let contents = contents(mime, video, audio);
            assert_eq!(forms(&contents, true, refused), expected, "{contents:?}");
        }
        let mut upright = contents(mp4, h264, "ac3");
        upright.video.as_mut().unwrap().rotated = true;
        assert_eq!(forms(&upright, true, false), [encoded]);
        // Without a converter there is no choice.
        let contents = contents(mp4, later, "aac");
        assert_eq!(forms(&contents, false, true), [AsItIs]);
        assert_eq!(forms(&film_in_mkv().contents, false, false), []);
    }

    #[cfg(feature = "ffmpeg")]
    fn film_in_mkv() -> Item {
        let mut film = film();
        film.contents.mime = "video/x-matroska".into();
        film
    }

    fn ctx() -> Ctx {
        Ctx::new(Storage::memory())
    }

    /// A player on `tv`, a server for it, and where its events go.
    fn connect(tv: &FakeCast) -> (Box<dyn Player>, MediaServer, mpsc::Receiver<Event>) {
        let (sent, events) = mpsc::channel();
        let sent = Mutex::new(sent);
        let mut ctx = ctx();
        ctx.events = Events::to(move |e| sent.lock().unwrap().send(e).unwrap());
        let player = tv.connect(&ctx).unwrap();
        (player, MediaServer::start(&tv.target()).unwrap(), events)
    }

    /// Waits until the player says `state`.
    fn wait(player: &mut dyn Player, state: PlayState) -> Playback {
        let until = Instant::now() + Duration::from_secs(15);
        loop {
            let now = player.status(STEP).unwrap();
            if now.state == state {
                return now;
            }
            assert!(Instant::now() < until, "{now:?}");
        }
    }

    #[test]
    fn a_receiver_may_ask_its_viewer_first() {
        let tv = FakeCast::new(&[&rustls::version::TLS12]);
        tv.state().launch_time = Duration::from_secs(1);
        tv.state().launch_says = Some(json!({
            "type": "LAUNCH_STATUS",
            "status": "USER_PENDING_AUTHORIZATION",
        }));
        let (mut player, server, events) = connect(&tv);
        player.load(&film(), &server, Duration::ZERO).unwrap();
        let asks = |e: &Event| matches!(e, Event::Receiver(r) if r.state == ReceiverState::Asks);
        assert!(events.try_iter().any(|e| asks(&e)));
        let media = tv.state().loaded.remove(0);
        assert_eq!(media["metadata"]["title"], "A film");
        assert_eq!(media["contentType"], "video/mp4");
        assert_eq!(media["duration"], LENGTH.as_secs_f64());
        player.stop().unwrap();
        assert_eq!(tv.state().runs(), None);
    }

    #[test]
    fn its_viewer_may_say_no() {
        for (extended, code) in [("USER_NOT_ALLOWED", Some("refused")), ("", None)] {
            let tv = FakeCast::default();
            tv.state().launch_says = Some(json!({
                "type": "LAUNCH_ERROR",
                "reason": "CANCELLED",
                "extendedError": extended,
            }));
            let (mut player, server, _) = connect(&tv);
            let e = player.load(&film(), &server, Duration::ZERO).unwrap_err();
            assert_eq!(e.code(), code, "{e}");
        }
    }

    #[test]
    fn a_stop_while_it_launches_leaves_nothing_behind() {
        let tv = FakeCast::default();
        tv.state().launch_time = Duration::from_millis(700);
        let ctx = ctx();
        let mut player = tv.connect(&ctx).unwrap();
        let server = MediaServer::start(&tv.target()).unwrap();
        let user = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            ctx.stop.request();
        });
        let e = player.load(&film(), &server, Duration::ZERO).unwrap_err();
        assert_eq!(e.code(), Some("stopped"));
        user.join().unwrap();
        player.stop().unwrap();
        assert_eq!(tv.state().log, ["LAUNCH CC1AD845", "STOP"]);
    }

    /// The film is on a disk that sleeps, or a pipe that nobody writes to.
    #[cfg(all(unix, feature = "ffmpeg"))]
    #[test]
    fn a_stop_ends_the_search_for_keyframes() {
        use crate::media::remux::Converter;
        use crate::types::Encoder;
        let Some((bin, _)) = crate::media::ffmpeg::tests::real_ffmpeg() else {
            return;
        };
        let dir = crate::storage::tests::temp_dir("cast-slow");
        let pipe = dir.join("film.mkv");
        let made = std::process::Command::new("mkfifo").arg(&pipe).status();
        assert!(made.unwrap().success());
        let mut film = film_in_mkv();
        film.converter = Some(Converter::new(bin, Encoder::X264, pipe));

        let tv = FakeCast::default();
        let ctx = ctx();
        let mut player = tv.connect(&ctx).unwrap();
        let server = MediaServer::start(&tv.target()).unwrap();
        let user = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(1));
            ctx.stop.request();
            Instant::now()
        });
        let e = player.load(&film, &server, Duration::ZERO).unwrap_err();
        assert_eq!(e.code(), Some("stopped"));
        let took = user.join().unwrap().elapsed();
        assert!(took < Duration::from_millis(500), "{took:?}");
        player.stop().unwrap();
        assert_eq!(tv.state().log, ["LAUNCH CC1AD845", "STOP"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// On some TVs, the first app after standby closes at once.
    #[test]
    fn an_app_that_closes_at_once_is_launched_again() {
        for (closes, works) in [(2, true), (3, false)] {
            let tv = FakeCast::default();
            tv.state().closes = closes;
            let (mut player, server, _) = connect(&tv);
            let result = player.load(&film(), &server, Duration::ZERO);
            assert_eq!(result.is_ok(), works, "{result:?}");
            // Nobody else has it, so another protocol may do better.
            assert_eq!(result.err().and_then(|e| e.code().map(str::to_owned)), None);
        }
    }

    /// What somebody else starts meanwhile goes on.
    #[test]
    fn it_does_not_take_over_what_began_later() {
        for app in ["SOMETHING-ELSE", DEFAULT_MEDIA_RECEIVER] {
            let tv = FakeCast::default();
            tv.state().taken_by = Some(app);
            let (mut player, server, _) = connect(&tv);
            let e = player.load(&film(), &server, Duration::ZERO).unwrap_err();
            assert_eq!(e.code(), Some("taken"));
            player.stop().unwrap();
            assert_eq!(tv.state().runs(), Some(app));
            assert_eq!(tv.state().log, ["LAUNCH CC1AD845", "LOAD 0.0"]);
        }
    }

    /// A speaker, say, whose player somebody uses already.
    #[test]
    fn it_takes_over_from_another_sender() {
        let tv = FakeCast::default();
        tv.state().run(DEFAULT_MEDIA_RECEIVER);
        tv.state().play_other();
        let (mut player, server, _) = connect(&tv);
        player.load(&film(), &server, Duration::ZERO).unwrap();
        assert_eq!(tv.state().log, ["LOAD 0.0"]);
        let now = wait(&mut *player, PlayState::Playing);
        assert!(now.position < LENGTH, "{now:?}");
        player.stop().unwrap();
        assert_eq!(tv.state().runs(), None);
    }

    #[test]
    fn it_notices_what_becomes_of_the_app() {
        let tv = FakeCast::default();
        let (mut player, server, _) = connect(&tv);
        player.load(&film(), &server, Duration::ZERO).unwrap();
        // This says nothing about apps, so it has to ask.
        let volume = json!({"volume": {"level": 0.7}});
        let status = json!({"type": "RECEIVER_STATUS", "requestId": 0, "status": volume});
        tv.state().announces.push(status);
        // No JSON, and nothing it knows.
        tv.state().announces.push(json!(["?"]));
        std::thread::sleep(Duration::from_millis(300));
        for _ in 0..5 {
            assert_eq!(player.status(STEP).unwrap().state, PlayState::Playing);
        }

        tv.state().run("SOMETHING-ELSE");
        wait(&mut *player, PlayState::Taken);
        player.stop().unwrap();
        assert_eq!(tv.state().runs(), Some("SOMETHING-ELSE"));
    }

    /// A session as an app starts it, through every layer.
    fn play(tv: &FakeCast, item: &Item, ctx: &Ctx, opts: &FileOptions) -> Result<()> {
        let to = Wanted::Device(Box::new(tv.receiver()));
        play_item(item, &[to], opts, ctx)
    }

    fn options() -> FileOptions {
        FileOptions {
            protocol: None,
            reconnect: Duration::from_secs(20),
            start_at: Duration::ZERO,
            looped: false,
            remote: Remote::new(),
        }
    }

    #[test]
    fn a_session_with_a_break() {
        let tv = Arc::new(FakeCast::default());
        let states = Arc::<Mutex<Vec<ReceiverState>>>::default();
        let mut ctx = ctx();
        let (seen, receiver) = (states.clone(), tv.clone());
        ctx.events = Events::to(move |e| {
            if let Event::Receiver(r) = e {
                seen.lock().unwrap().push(r.state);
                match r.state {
                    ReceiverState::Connected => receiver.vanish(),
                    ReceiverState::Lost => receiver.come_back(),
                    ReceiverState::Reconnected => receiver.finish(),
                    _ => {}
                }
            }
        });
        play(&tv, &film(), &ctx, &options()).unwrap();
        use ReceiverState::*;
        assert_eq!(
            *states.lock().unwrap(),
            [Connected, Lost, Reconnected, Stopped]
        );
        assert_eq!(tv.state().log, ["LAUNCH CC1AD845", "LOAD 0.0", "STOP"]);
    }

    /// Its data ran out while the network was away, so it has nothing loaded any
    /// more when it is back. Or it says that it cannot go on.
    #[test]
    fn a_film_that_breaks_off_goes_on_where_it_was() {
        // How long the film goes on, whether the network is away, and whether
        // the film is loaded once more.
        for (left, vanishes, again) in [(40, true, true), (40, false, true), (3, true, false)] {
            let tv = Arc::new(FakeCast::default());
            let mut ctx = ctx();
            let receiver = tv.clone();
            let mut broken = false;
            let events = Mutex::new(move |e: Event| match e {
                Event::Playback(_) if broken && again => receiver.finish(),
                Event::Receiver(r) if r.state == ReceiverState::Connected => {
                    broken = true;
                    receiver.state().break_off(!vanishes);
                    if vanishes {
                        receiver.vanish();
                    }
                }
                Event::Receiver(r) if r.state == ReceiverState::Lost => receiver.come_back(),
                Event::End(end) => assert_eq!(end.reason, EndReason::Eof),
                _ => {}
            });
            ctx.events = Events::to(move |e| events.lock().unwrap()(e));
            let mut opts = options();
            opts.start_at = LENGTH - Duration::from_secs(left);
            play(&tv, &film(), &ctx, &opts).unwrap();
            let log = std::mem::take(&mut tv.state().log);
            assert_eq!(log.len(), if again { 4 } else { 3 }, "{log:?}");
            let loads = log.iter().filter_map(|l| l.strip_prefix("LOAD "));
            for at in loads.map(|at| at.parse::<f64>().unwrap()) {
                let begin = opts.start_at.as_secs_f64();
                assert!((begin..begin + 15.0).contains(&at), "{log:?}");
            }
        }
    }

    /// Its receiver has forgotten the film after a long time without a network.
    #[test]
    fn a_film_does_not_end_while_nobody_listens() {
        for (left, away, over) in [(240, 270, false), (240, 100, false), (20, 270, true)] {
            let secs = Duration::from_secs;
            let mut film = Media::new(1);
            let status = json!({
                "playerState": "PLAYING",
                "currentTime": 3600 - left,
                "media": {"duration": 3600},
            });
            film.update(&status);
            film.at = Instant::now().checked_sub(secs(away)).unwrap();
            let song = Media {
                alone: Duration::MAX,
                ..film
            };
            for (mut media, over) in [(film, over), (song, away >= left)] {
                media.is_over(media.playback());
                let ended = media.state == PlayState::Ended;
                assert_eq!((ended, media.broke_off), (over, !over), "{left} {away}");
            }
        }
    }

    /// The file starts over just when somebody starts something else.
    #[test]
    fn a_looped_file_gives_way() {
        let tv = Arc::new(FakeCast::default());
        let mut ctx = ctx();
        let receiver = tv.clone();
        ctx.events = Events::to(move |e| match e {
            Event::Playback(now) if now.state == PlayState::Playing => {
                receiver.state().taken_by = Some("SOMETHING-ELSE");
                receiver.finish();
            }
            Event::Receiver(r) => assert_ne!(r.state, ReceiverState::Lost),
            _ => {}
        });
        let mut opts = options();
        opts.looped = true;
        play(&tv, &film(), &ctx, &opts).unwrap();
        assert_eq!(tv.state().runs(), Some("SOMETHING-ELSE"));
        assert_eq!(tv.state().log, ["LAUNCH CC1AD845", "LOAD 0.0", "LOAD 0.0"]);
    }

    /// A film with a codec that not every receiver plays.
    #[cfg(feature = "ffmpeg")]
    #[test]
    fn what_a_receiver_refused_is_converted_at_once_the_next_time() {
        use crate::error::ErrorKind;
        use crate::media::ffmpeg::{self, tests::real_ffmpeg};
        use crate::media::remux::Converter;
        use crate::types::Encoder;

        let Some((bin, _)) = real_ffmpeg() else {
            return;
        };
        let dir = crate::storage::tests::temp_dir("cast-refused");
        let path = dir.join("film.mkv");
        let made = ffmpeg::command(&bin)
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=320x180:d=12",
            ])
            .args(["-c:v", "libx264", "-preset", "ultrafast"])
            .arg(&path)
            .status();
        assert!(made.unwrap().success());
        let mut item = film();
        item.contents.video = Some(VideoTrack {
            codec: "hevc".into(),
            ..item.contents.video.unwrap()
        });
        item.contents.duration = Some(Duration::from_secs(12));
        item.converter = Some(Converter::new(bin, Encoder::X264, path));

        let tv = FakeCast::default();
        tv.refuse();
        let ctx = ctx();
        let types = |item| {
            let mut player = tv.connect(&ctx).unwrap();
            let server = MediaServer::start(&tv.target()).unwrap();
            player.load(item, &server, Duration::from_secs(7)).unwrap();
            assert!(wait(&mut *player, PlayState::Playing).position.as_secs() >= 7);
            player.stop().unwrap();
            let loaded = std::mem::take(&mut tv.state().loaded);
            let types = loaded.iter().map(|m| m["contentType"].as_str().unwrap());
            types.map(str::to_owned).collect::<Vec<_>>()
        };
        assert_eq!(types(&item), ["video/mp4", hls::PLAYLIST]);
        assert_eq!(types(&item), [hls::PLAYLIST]);
        // It was the file or the network if it was one that they all play.
        let mut common = item.clone();
        common.contents.video.as_mut().unwrap().codec = "h264".into();
        for _ in 0..2 {
            assert_eq!(types(&common), ["video/mp4", hls::PLAYLIST]);
        }
        std::fs::remove_dir_all(&dir).unwrap();

        // Nothing is left to try.
        tv.state().refuses.push(hls::PLAYLIST);
        let mut player = tv.connect(&ctx).unwrap();
        let server = MediaServer::start(&tv.target()).unwrap();
        let e = player.load(&item, &server, Duration::ZERO).unwrap_err();
        assert_eq!((e.kind(), e.code()), (ErrorKind::Unsupported, None));
    }

    /// A tool, not a test: has the fake receiver play `FILE` for `SECS`, and
    /// prints what it was told to load. Desktop Chrome plays HLS and files
    /// with the same code as a receiver, so it can take the receiver's place.
    #[test]
    #[ignore = "needs FILE"]
    fn play_a_file_for_a_browser() {
        use crate::opts::InputSpec;
        let var = |name| std::env::var(name).ok();
        let secs = var("SECS").map_or(60, |s| s.parse().unwrap());
        let tv = FakeCast::default();
        tv.state().refuses = match var("REFUSE") {
            Some(_) => vec!["video/mp4", "video/webm"],
            None => Vec::new(),
        };
        let file = var("FILE").expect("FILE").into();
        let input = match var("MUSIC") {
            Some(_) => InputSpec::Audio(file),
            None => InputSpec::Path(file),
        };
        let mut opts = crate::Options::new().play_options(input);
        opts.to = vec![Wanted::Device(Box::new(tv.receiver()))];
        let ctx = ctx();
        let stop = ctx.stop.clone();
        let session = std::thread::spawn(move || {
            crate::session::play(opts, crate::session::Frames::none(), &ctx)
        });
        let until = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < until && !session.is_finished() {
            for media in tv.state().loaded.drain(..) {
                println!("{media}");
            }
            std::thread::sleep(STEP);
        }
        stop.request();
        session.join().unwrap().unwrap();
    }
}
