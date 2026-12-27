//! Plays files on a renderer: as they are if it takes them so, else converted
//! in the first of several forms that it does.
//!
//! Renderers say yes to nearly everything and then show nothing, so what
//! counts is that they fetch the file and that their clock runs. They are
//! asked how it stands once a second: the position is never announced, and
//! that they could call us would need a way through the firewall.

use std::io::{self, Read};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::control::{is_now_impossible, Control, Look, Transport, PAUSE};
use super::description;
use super::formats::{self, Description, Didl, Formats, Offer};
use super::http::{Url, AGENT};
use super::soap::Failure;
use crate::ctx::Ctx;
use crate::error::{Error, ErrorKind, Result};
use crate::media::item::Item;
use crate::net::http::Headers;
use crate::net::receiver::Service;
use crate::net::serve::{Body, MediaServer, Resource, Shelf};
use crate::net::target::{Target, UNREACHABLE};
use crate::storage::{Memory, Storage};
use crate::types::{PlayState, Playback, Player};

/// How often it is asked how it stands.
const POLL: Duration = Duration::from_secs(1);
/// How long questions may go unanswered before the renderer counts as lost.
const LOST: Duration = Duration::from_secs(5);
/// How long it may take to begin with a form of a file, and how long if it
/// reads and says that it still loads: some fill their memory first.
const BEGIN: Duration = Duration::from_secs(12);
const BEGIN_SLOWLY: Duration = Duration::from_secs(30);
/// How soon it has to ask for the file.
const FETCH: Duration = Duration::from_secs(8);
/// How long it may say that it stopped before that is an answer.
const GIVES_UP: Duration = Duration::from_secs(3);
/// A wait that a viewer notices.
const NOTICEABLE: Duration = Duration::from_secs(2);
/// How close to the end it stops when a file is over.
const NEAR_END: Duration = Duration::from_secs(5);
/// Seeking to the very end ends the playback on some.
const LAST: Duration = Duration::from_secs(2);
/// How long its clock may show the old position after seeking, or after it got
/// another file.
const SEEKS: Duration = Duration::from_secs(3);
/// How far its clock may be off meanwhile.
const SLACK: Duration = Duration::from_secs(3);
/// What a clock that counts whole seconds may be behind.
const CLOCK: Duration = Duration::from_secs(1);
/// How long our own clock goes on without an answer.
const ALONE: Duration = Duration::from_millis(1500);
/// How long the goodbye may take: the session waits for it.
const GOODBYE: Duration = Duration::from_millis(2500);

/// The key in the [`Memory`] for the form in which a renderer took a converted
/// file.
const FORM: &str = "dlna.form";

/// Connects the renderer that discovery found.
pub fn connect_player(target: &Target, ctx: &Ctx) -> Result<Box<dyn Player>> {
    let name = target.label();
    let gone = || Error::not_found(format!("{name} is not there any more"));
    let known = target.receiver.as_ref().and_then(|r| r.dlna.as_ref());
    let known = known.ok_or_else(gone)?;
    let url = Url::parse(&known.location).ok_or_else(gone)?;
    // The port changes with every start: something else may use it now.
    let renderer = description::fetch(&url, &ctx.stop)?
        .into_iter()
        .find(|r| r.udn == known.udn)
        .ok_or_else(|| gone().with_code(UNREACHABLE))?;
    let control = Control::new(&renderer, ctx.stop.clone());
    Ok(Box::new(DlnaPlayer {
        name,
        id: format!("{}:{}", target.protocol.as_str(), known.id()),
        formats: control.formats(),
        control,
        storage: ctx.storage.clone(),
        shown: None,
    }))
}

struct DlnaPlayer {
    name: String,
    /// What it is remembered by.
    id: String,
    formats: Formats,
    control: Control,
    storage: Storage,
    shown: Option<Shown>,
}

/// The file that the renderer was offered last.
struct Shown {
    item: Item,
    shelf: Shelf,
    offer: Offer,
    /// When it was offered.
    since: Instant,
    /// How many bytes of it the renderer took.
    fetched: Arc<AtomicU64>,
    follower: Follower,
    /// Where a converted file goes on that has to be loaded again for it: it
    /// was moved while it was paused, or the renderer cannot pause it.
    resume_at: Option<Duration>,
    /// It said that it cannot seek.
    no_seek: bool,
    next_look: Instant,
    last_answer: Instant,
}

impl Shown {
    /// Whether the renderer took any of it.
    fn fetched(&self) -> bool {
        self.fetched.load(Ordering::Relaxed) > 0
    }

    fn playback(&self) -> Playback {
        let (state, position) = match self.resume_at {
            Some(at) if self.follower.state != PlayState::Taken => (PlayState::Paused, at),
            _ => (self.follower.state, self.follower.position()),
        };
        Playback {
            state,
            position,
            duration: self.follower.duration,
            seekable: !self.no_seek,
        }
    }
}

impl DlnaPlayer {
    fn shown(&mut self) -> Result<&mut Shown> {
        let nothing = || Error::usage("nothing is loaded");
        self.shown.as_mut().ok_or_else(nothing)
    }

    /// The forms to offer `item` in. The one that was taken last comes before
    /// the other converted ones.
    fn offers(&self, item: &Item) -> Vec<Offer> {
        let mut offers = formats::offers(item, &self.formats);
        let ids = [self.id.clone()];
        if let Some(form) = Memory::load(&self.storage).get(&ids, FORM) {
            offers.sort_by_key(|o| *o != Offer::File && o.id() != form);
        }
        offers
    }

    fn remember(&self, offer: Offer) {
        let ids = [self.id.clone()];
        if let Err(e) = Memory::set(&self.storage, &ids, FORM, Some(&offer.id())) {
            debug!("{}: {e}", self.name);
        }
    }

    fn refused(&self, why: impl std::fmt::Display) -> Error {
        Error::unsupported(format!("{} does not play this file: {why}", self.name))
    }

    /// Gives the renderer `item` as `offer` says, from `at` on, and has it
    /// play. The file as it is begins at its beginning.
    fn begin(&mut self, item: &Item, shelf: &Shelf, offer: Offer, at: Duration) -> Result<()> {
        let (body, start) = body(item, offer, at)?;
        let fetched = Arc::<AtomicU64>::default();
        let duration = item.contents.duration;
        let what = offer.describe(&item.contents, &self.formats);
        let resource = Resource {
            headers: headers(&what, duration.map(|d| d.saturating_sub(start))),
            body: Arc::new(Counted {
                body,
                fetched: fetched.clone(),
            }),
        };
        let size = resource.body.size();
        let url = shelf.add(resource, what.extension)?;
        debug!("{}: offers {offer:?} as {what:?} at {url}", self.name);
        let now = Instant::now();
        self.shown = Some(Shown {
            item: item.clone(),
            shelf: shelf.clone(),
            offer,
            since: now,
            fetched,
            follower: Follower::new(start, duration, now),
            resume_at: None,
            no_seek: false,
            next_look: now,
            last_answer: now,
        });

        let didl = |features| Didl {
            title: &item.title,
            url: &url,
            video: item.contents.video.is_some(),
            mime: what.mime,
            features,
            duration: duration.filter(|_| offer == Offer::File),
            size,
        };
        let result = self.set_url(
            &url,
            [
                &didl(&what.features).to_string(),
                &didl("*").to_string(),
                "",
            ],
        );
        let result = result.and_then(|()| self.control.play());
        // It read the first bytes, or tried to.
        let blocked = !shelf.asked();
        result.map_err(|failure| match failure {
            Failure::Fault(716) if blocked => self.blocked(),
            Failure::Broken(e) if e.code() == Some(UNREACHABLE) => e,
            Failure::Broken(e) if e.kind() == ErrorKind::Timeout && blocked => self.blocked(),
            Failure::Broken(e) if e.kind() == ErrorKind::Timeout => self.refused(e),
            Failure::Broken(e) => e,
            fault => self.refused(fault),
        })
    }

    /// Has it play the converted file from `at` on.
    fn begin_again(&mut self, at: Duration) -> Result<()> {
        let shown = self.shown()?;
        let (item, shelf, offer) = (shown.item.clone(), shown.shelf.clone(), shown.offer);
        self.begin(&item, &shelf, offer, at)
    }

    /// Gives the renderer `url`, with the first of `metadata` that it does not
    /// stumble over.
    fn set_url(&self, url: &str, metadata: [&str; 3]) -> Result<(), Failure> {
        let mut result = self.control.load(url, metadata[0]);
        if result.as_ref().is_err_and(is_now_impossible) {
            // It is stuck in what it did before.
            self.control.free()?;
            result = self.control.load(url, metadata[0]);
        }
        for metadata in &metadata[1..] {
            match result {
                // The format is the problem, or the way to this computer.
                Ok(()) | Err(Failure::Broken(_) | Failure::Fault(704 | 714 | 715 | 716)) => break,
                Err(e) => debug!("{}: {e}", self.name),
            }
            result = self.control.load(url, metadata);
        }
        result
    }

    /// The error of a renderer that cannot fetch the file.
    fn blocked(&self) -> Error {
        let what = format!(
            "{} cannot reach this computer: allow CrabPlay in the firewall",
            self.name
        );
        Error::unsupported(what).with_code("blocked")
    }

    /// Waits until the renderer really plays what it got.
    fn confirm(&mut self) -> Result<()> {
        let begun = Instant::now();
        let mut last_position = None;
        let mut stopped: Option<Instant> = None;
        let mut played: Option<Instant> = None;
        loop {
            let look = match self.control.look() {
                // It has a lot to do now.
                Err(e) if e.kind() == ErrorKind::Timeout && begun.elapsed() < BEGIN => {
                    debug!("{}: {e}", self.name);
                    self.control.rest()?;
                    continue;
                }
                look => look?,
            };
            let shown = self.shown()?;
            let (asked, fetched) = (shown.shelf.asked(), shown.fetched());
            let now = Instant::now();
            stopped = match look.transport {
                Transport::Stopped => stopped.or(Some(now)),
                _ => None,
            };
            if look.transport == Transport::Playing {
                played = played.or(Some(now));
            }
            let shows = match look.transport {
                // Its clock runs, or it has none. That of the file before may
                // run on for a moment.
                Transport::Playing => match look.position {
                    Some(position) => {
                        last_position.is_some_and(|last| position > last)
                            && position < now - shown.since + SLACK
                    }
                    None => played.is_some_and(|since| now - since > POLL),
                },
                Transport::Paused => true,
                // A clip of a second is over by now.
                Transport::Stopped => played
                    .zip(shown.follower.left())
                    .is_some_and(|(since, left)| now - since + POLL > left),
                Transport::Busy => false,
            };
            if fetched && shows {
                shown.last_answer = now;
                return Ok(());
            }
            last_position = look.position;
            let waited = begun.elapsed();
            let limit = match look.transport {
                Transport::Busy if fetched => BEGIN_SLOWLY,
                _ => BEGIN,
            };
            if !asked && waited > FETCH {
                return Err(self.blocked());
            } else if !fetched && waited > FETCH {
                return Err(self.refused("it did not fetch it"));
            } else if look.failed && waited > POLL
                || fetched && stopped.is_some_and(|since| now - since > GIVES_UP)
            {
                return Err(self.refused("it stopped at once"));
            } else if waited > limit {
                return Err(self.refused("nothing happened"));
            }
            self.control.rest()?;
        }
    }

    /// Pauses a converted file. Many cannot pause what has no length, and Kodi
    /// says that it did: those have to stop, and get it again later.
    fn pause_converted(&mut self) -> Result<()> {
        let at = self.shown()?.playback().position;
        if let Err(Failure::Broken(e)) = self.control.pause() {
            return Err(e);
        }
        let since = Instant::now();
        while self.control.look()?.transport != Transport::Paused {
            if since.elapsed() > NOTICEABLE / 2 {
                self.control.free()?;
                self.shown()?.resume_at = Some(at);
                break;
            }
            self.control.rest()?;
        }
        Ok(())
    }

    /// Moves a file that plays as it is.
    fn seek_within(&mut self, to: Duration) -> Result<()> {
        let paused = self.shown()?.follower.state == PlayState::Paused;
        let result = self.control.seek(to);
        let shown = self.shown()?;
        if let Err(Failure::Fault(710)) = result {
            shown.no_seek = true;
        }
        result?;
        shown.follower.moved(to, Instant::now());
        if paused && self.control.look()?.transport != Transport::Paused {
            // Some play on.
            self.control.pause()?;
        }
        Ok(())
    }
}

impl Player for DlnaPlayer {
    fn name(&self) -> &str {
        &self.name
    }

    fn load(&mut self, item: &Item, server: &MediaServer, at: Duration) -> Result<()> {
        let shelf = server.shelf();
        let mut first = None;
        // Whether the first converted form was refused.
        let mut picky = false;
        for offer in self.offers(item) {
            let begun = self.begin(item, &shelf, offer, at);
            match begun.and_then(|()| self.confirm()) {
                Ok(()) => {
                    if picky {
                        self.remember(offer);
                    }
                    if offer == Offer::File && !at.is_zero() {
                        self.seek_within(at)?;
                    }
                    return Ok(());
                }
                Err(e) if e.kind() == ErrorKind::Unsupported && e.code().is_none() => {
                    info!("{e} ({offer:?})");
                    picky |= offer != Offer::File;
                    first.get_or_insert(e);
                }
                Err(e) => return Err(e),
            }
        }
        Err(first.unwrap_or_else(|| self.refused("it is in no format that TVs know")))
    }

    fn set_playing(&mut self, on: bool) -> Result<()> {
        let shown = self.shown()?;
        shown.next_look = Instant::now() + PAUSE;
        match (on, shown.resume_at) {
            (true, Some(at)) => self.begin_again(at),
            (true, None) => Ok(self.control.play()?),
            (false, Some(_)) => Ok(()),
            (false, None) if shown.offer == Offer::File => Ok(self.control.pause()?),
            (false, None) => self.pause_converted(),
        }
    }

    fn seek(&mut self, to: Duration) -> Result<()> {
        let shown = self.shown()?;
        shown.next_look = Instant::now() + PAUSE;
        let end = shown.follower.duration.map(|d| d.saturating_sub(LAST));
        let to = end.map_or(to, |end| to.min(end));
        if shown.offer == Offer::File {
            return self.seek_within(to);
        }
        if shown.playback().state == PlayState::Paused {
            // To load it now would show it playing.
            shown.resume_at = Some(to);
            return Ok(());
        }
        self.begin_again(to)
    }

    fn status(&mut self, wait: Duration) -> Result<Playback> {
        let called = Instant::now();
        let shown = self.shown()?;
        if called < shown.next_look {
            std::thread::sleep(wait);
            return Ok(shown.playback());
        }
        shown.next_look = called + POLL;
        let before = shown.playback();
        let look = self.control.look();
        let shown = self.shown()?;
        match look {
            Ok(look) => {
                let now = Instant::now();
                shown.last_answer = now;
                let ours = look.url.is_empty() || shown.shelf.has(&look.url);
                if look.transport == Transport::Playing && ours {
                    // Somebody had it play on over there.
                    shown.resume_at = None;
                }
                if shown.resume_at.is_none() || !ours {
                    let fetched = shown.fetched();
                    shown.follower.follow(&look, ours, fetched, now);
                }
                if look.failed && shown.follower.state == PlayState::Taken {
                    let what = format!("{} had a problem with the file", self.name);
                    return Err(Error::protocol(what));
                }
            }
            // One lost answer is no news.
            Err(e) if shown.last_answer.elapsed() < LOST => debug!("{}: {e}", self.name),
            Err(e) => return Err(e),
        }
        let now = self.shown()?.playback();
        if now.state == before.state {
            std::thread::sleep(wait.saturating_sub(called.elapsed()));
        }
        Ok(now)
    }

    fn reconnect(&mut self) -> Result<()> {
        self.control.look()?;
        let shown = self.shown()?;
        shown.last_answer = Instant::now();
        Ok(())
    }

    fn stop(&mut self) -> Result<()> {
        let Some(shown) = self.shown.take() else {
            return Ok(());
        };
        let until = Instant::now() + GOODBYE;
        // The session has been stopped already.
        let control = self.control.unstoppable();
        let leave = control.look_within(GOODBYE / 4).is_ok_and(|look| {
            let others = !look.url.is_empty() && !shown.shelf.has(&look.url);
            // One that has not begun to play may do so any moment.
            others || look.transport == Transport::Stopped && shown.follower.begun
        });
        if leave || shown.follower.state == PlayState::Taken {
            return Ok(());
        }
        Ok(control.stop(until.saturating_duration_since(Instant::now()))?)
    }
}

/// `item` in the form of `offer`, for a playback from `at` on, and where in
/// the file that begins.
#[cfg_attr(not(feature = "ffmpeg"), expect(unused_variables))]
fn body(item: &Item, offer: Offer, at: Duration) -> Result<(Arc<dyn Body>, Duration)> {
    match offer {
        Offer::File => Ok((item.file.clone(), Duration::ZERO)),
        #[cfg(feature = "ffmpeg")]
        Offer::Converted(container, _) => {
            let converter = item.converter.as_ref();
            let converter = converter.ok_or_else(|| Error::usage("nothing converts the file"))?;
            converter.body(&formats::recipe(&item.contents, container, at))
        }
    }
}

/// What the renderer is told with every part of the file.
fn headers(what: &Description, duration: Option<Duration>) -> Headers {
    let mut headers = Headers::new();
    headers
        .set("Content-Type", what.mime)
        .set("Server", AGENT)
        .set("transferMode.dlna.org", "Streaming");
    if what.features != "*" {
        headers.set("contentFeatures.dlna.org", &*what.features);
    }
    if let Some(duration) = duration {
        // How long it is, for Samsung TVs: a converted file does not say.
        let millis = format!("SEC_Duration={}", duration.as_millis());
        headers.set("MediaInfo.sec", millis);
    }
    for (name, value) in what.length {
        headers.set(*name, *value);
    }
    headers
}

/// Counts what is read of a body.
struct Counted {
    body: Arc<dyn Body>,
    fetched: Arc<AtomicU64>,
}

impl Body for Counted {
    fn size(&self) -> Option<u64> {
        self.body.size()
    }

    fn open(&self, from: u64) -> Result<Box<dyn Read + Send>> {
        Ok(Box::new(CountedReader {
            reader: self.body.open(from)?,
            fetched: self.fetched.clone(),
        }))
    }
}

struct CountedReader {
    reader: Box<dyn Read + Send>,
    fetched: Arc<AtomicU64>,
}

impl Read for CountedReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.reader.read(buf)?;
        self.fetched.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

/// Follows what a renderer says to what it does with the file.
struct Follower {
    state: PlayState,
    /// Where in the file its clock began at 0.
    start: Duration,
    duration: Option<Duration>,
    /// It has played since it got the file.
    begun: bool,
    /// Where it was, and when.
    position: (Duration, Instant),
    /// Where it was moved, and when, until its clock is there.
    moved: Option<(Duration, Instant)>,
    /// Since when it neither plays nor is paused.
    waits: Option<Instant>,
    /// How many times in a row it was at something else.
    away: u32,
}

impl Follower {
    fn new(start: Duration, duration: Option<Duration>, now: Instant) -> Follower {
        Follower {
            state: PlayState::Buffering,
            start,
            duration,
            begun: false,
            position: (start, now),
            moved: Some((start, now)),
            waits: Some(now),
            away: 0,
        }
    }

    /// How far it is. Between two answers our clock goes on, but not far: the
    /// renderer may be waiting for the network.
    fn position(&self) -> Duration {
        self.position_at(Instant::now())
    }

    fn position_at(&self, now: Instant) -> Duration {
        let (position, at) = self.position;
        let since = match self.state {
            PlayState::Playing => now.saturating_duration_since(at).min(ALONE),
            _ => Duration::ZERO,
        };
        self.duration.unwrap_or(Duration::MAX).min(position + since)
    }

    /// How much of the file is left, if anybody knows how long it is.
    fn left(&self) -> Option<Duration> {
        Some(self.duration?.saturating_sub(self.position()))
    }

    /// It was told to go on from `to`.
    fn moved(&mut self, to: Duration, now: Instant) {
        self.position = (to, now);
        self.moved = Some((to, now));
    }

    /// Takes in what the renderer said: whether that was about a file of
    /// `ours`, and whether it has `fetched` any of it.
    fn follow(&mut self, look: &Look, ours: bool, fetched: bool, now: Instant) {
        let position = self.position_at(now);
        let gone = !ours || look.transport == Transport::Stopped && self.begun;
        if gone {
            // It may only be between two states.
            self.away += 1;
            self.position = (position, now);
            if self.away >= 2 {
                let left = self.duration.map(|d| d.saturating_sub(position));
                self.state = match left {
                    Some(left) if left > NEAR_END => PlayState::Taken,
                    _ if !ours => PlayState::Taken,
                    _ => PlayState::Ended,
                };
            }
            return;
        }
        self.away = 0;
        match look.transport {
            Transport::Playing if fetched => self.goes(PlayState::Playing, now),
            Transport::Paused => self.goes(PlayState::Paused, now),
            _ => {
                let since = *self.waits.get_or_insert(now);
                let waited = now.saturating_duration_since(since);
                if look.transport == Transport::Stopped && waited > BEGIN {
                    self.state = PlayState::Taken;
                } else if waited > NOTICEABLE {
                    self.state = PlayState::Buffering;
                }
            }
        }
        let Some(said) = look.position.filter(|_| self.begun) else {
            self.position = (position, now);
            return;
        };
        let said = self.start + said;
        if let Some((to, at)) = self.moved {
            let since = now.saturating_duration_since(at);
            // It may have gone to the keyframe before, but not beyond.
            let expected = to.saturating_sub(SLACK)..=to + since + CLOCK;
            if since < SEEKS && !expected.contains(&said) {
                return;
            }
        }
        self.moved = None;
        self.position = (position.clamp(said, said + CLOCK), now);
    }

    fn goes(&mut self, state: PlayState, now: Instant) {
        if !self.begun {
            self.position.1 = now;
        }
        self.state = state;
        self.begun = true;
        self.waits = None;
    }
}

#[cfg(test)]
mod tests {
    use super::super::fake::{FakeRenderer, Habits, Trouble, UDN};
    use super::*;
    use crate::net::receiver::Receiver;
    use crate::net::target::Place;
    use crate::session::contract::{self, film, Renderer, LENGTH};
    use crate::types::Protocol;

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    fn target(fake: &FakeRenderer) -> Target {
        let found = super::super::describe(&fake.url()).unwrap().remove(0);
        assert_eq!(found.udn, UDN);
        let receiver = Receiver {
            dlna: Some(found),
            ..Receiver::default()
        };
        Place::Found(Box::new(receiver))
            .target(Protocol::Dlna)
            .unwrap()
    }

    impl Renderer for FakeRenderer {
        fn connect(&self, ctx: &Ctx) -> Result<Box<dyn Player>> {
            connect_player(&target(self), ctx)
        }

        fn is_playing(&self) -> bool {
            FakeRenderer::is_playing(self)
        }

        fn finish(&self) {
            // Its last seconds.
            self.move_to(LENGTH - secs(3));
        }

        fn take(&self) {
            FakeRenderer::take(self, Some("http://10.0.0.9/other.mp4"));
        }

        fn vanish(&self) {
            self.set_trouble(Trouble::Gone);
        }

        fn come_back(&self) {
            self.set_trouble(Trouble::None);
        }

        fn refuse(&self) {
            self.set_trouble(Trouble::Refuses);
        }

        fn block(&self) {
            self.set_trouble(Trouble::Blocked);
        }

        fn hesitate(&self) {
            self.set_trouble(Trouble::Hesitates);
        }
    }

    #[test]
    fn keeps_the_contract() {
        contract::player(|| FakeRenderer::start(Habits::default()));
    }

    /// One like Rygel.
    #[test]
    fn keeps_the_contract_with_a_mind_of_its_own() {
        contract::player(|| {
            FakeRenderer::start(Habits {
                version: 2,
                starts_itself: true,
                whole_seconds: false,
                ..Habits::default()
            })
        });
    }

    /// A player on a renderer with these habits, and what it plays from.
    struct Session {
        fake: FakeRenderer,
        player: Box<dyn Player>,
        server: MediaServer,
    }

    impl Session {
        fn start(habits: Habits, ctx: &Ctx) -> Session {
            let fake = FakeRenderer::start(habits);
            Session {
                player: connect_player(&target(&fake), ctx).unwrap(),
                server: MediaServer::start(&target(&fake)).unwrap(),
                fake,
            }
        }

        fn load(&mut self, item: &Item, at: Duration) -> Result<()> {
            self.player.load(item, &self.server, at)
        }

        fn wait(&mut self, state: PlayState) -> Playback {
            let since = Instant::now();
            loop {
                let now = self.player.status(Duration::from_millis(20)).unwrap();
                if now.state == state {
                    return now;
                }
                assert!(since.elapsed() < secs(20), "still {now:?}");
            }
        }
    }

    fn ctx() -> Ctx {
        Ctx::new(Storage::memory())
    }

    #[test]
    fn a_stuck_renderer_is_stopped_first() {
        let habits = Habits {
            is_stuck: true,
            // It takes no DLNA parameters, either.
            refuses: |o| (o.features != "*").then_some(402),
            ..Habits::default()
        };
        let mut session = Session::start(habits, &ctx());
        session.load(&film(), Duration::ZERO).unwrap();
        let log = ["SetAVTransportURI", "Stop"];
        let again = ["SetAVTransportURI", "SetAVTransportURI", "Play"];
        assert_eq!(session.fake.log(), [&log[..], &again].concat());
        session.player.stop().unwrap();
        assert_eq!(session.fake.log(), ["Stop"]);
    }

    #[test]
    fn one_that_was_stopped_at_the_receiver_is_left_alone() {
        let mut session = Session::start(Habits::default(), &ctx());
        session.load(&film(), Duration::ZERO).unwrap();
        session.wait(PlayState::Playing);
        session.fake.take(None);
        session.wait(PlayState::Taken);
        session.fake.log();
        session.player.stop().unwrap();
        assert!(session.fake.log().is_empty());
    }

    #[test]
    fn one_that_cannot_seek_says_so() {
        let habits = Habits {
            no_seek: true,
            ..Habits::default()
        };
        let mut session = Session::start(habits, &ctx());
        session.load(&film(), Duration::ZERO).unwrap();
        assert!(session.wait(PlayState::Playing).seekable);
        assert!(session.player.seek(secs(30)).is_err());
        assert!(!session.wait(PlayState::Playing).seekable);
    }

    /// Not to the very end.
    #[test]
    fn seeks_stay_in_the_file() {
        let mut session = Session::start(Habits::default(), &ctx());
        session.load(&film(), Duration::ZERO).unwrap();
        session.player.seek(LENGTH * 2).unwrap();
        assert_eq!(session.fake.log().last().unwrap(), "0:00:58");
    }

    /// Another device has its port by now.
    #[test]
    fn another_renderer_is_not_mistaken_for_it() {
        let fake = FakeRenderer::start(Habits::default());
        let mut target = target(&fake);
        let receiver = target.receiver.as_mut().unwrap();
        receiver.dlna.as_mut().unwrap().udn = "uuid:other".into();
        let e = connect_player(&target, &ctx()).err().unwrap();
        assert_eq!(e.code(), Some(UNREACHABLE));
    }

    #[cfg(feature = "ffmpeg")]
    mod converted {
        use super::*;
        use crate::media::ffmpeg::{self, tests::real_ffmpeg};
        use crate::media::remux::Converter;
        use crate::storage::tests::temp_dir;
        use crate::types::Encoder;

        /// A minute of video in a format that no renderer knows. `None`
        /// without ffmpeg.
        fn old_film(name: &str) -> Option<Item> {
            let (bin, _) = real_ffmpeg()?;
            let file = temp_dir(name).join("film.asf");
            let made = ffmpeg::command(&bin)
                .args(["-v", "error", "-f", "lavfi", "-i"])
                .arg("testsrc2=s=320x180:r=10:d=60")
                .args(["-f", "lavfi", "-i", "sine=d=60"])
                .args(["-c:v", "wmv2", "-c:a", "wmav2"])
                .arg(&file)
                .status()
                .unwrap();
            assert!(made.success());
            let mut item = film();
            item.contents.mime = String::new();
            item.contents.video.as_mut().unwrap().codec = "wmv2".into();
            item.contents.audio.as_mut().unwrap().codec = "wmav2".into();
            item.converter = Some(Converter::new(bin, Encoder::X264, file));
            Some(item)
        }

        #[test]
        fn a_converted_file_is_loaded_again_to_seek() {
            let Some(film) = old_film("dlna-seek") else {
                return;
            };
            let mut session = Session::start(Habits::default(), &ctx());
            session.load(&film, secs(10)).unwrap();
            assert_eq!(session.fake.offered().mime, "video/mpeg");
            let now = session.wait(PlayState::Playing);
            // Where the file is, not the clock of the renderer.
            assert!((10..15).contains(&now.position.as_secs()), "{now:?}");
            assert!(now.seekable);

            let log = ["SetAVTransportURI", "Play"];
            session.fake.log();
            session.player.seek(secs(30)).unwrap();
            assert_eq!(session.fake.log(), log);
            let now = session.wait(PlayState::Playing);
            assert!((30..35).contains(&now.position.as_secs()), "{now:?}");

            // It would show what it loads: that waits.
            session.player.set_playing(false).unwrap();
            session.wait(PlayState::Paused);
            session.fake.log();
            session.player.seek(secs(20)).unwrap();
            let now = session.wait(PlayState::Paused);
            assert_eq!(now.position, secs(20));
            assert!(session.fake.log().is_empty());
            session.player.set_playing(true).unwrap();
            assert_eq!(session.fake.log(), log);
            let now = session.wait(PlayState::Playing);
            assert!((20..25).contains(&now.position.as_secs()), "{now:?}");
        }

        /// As Kodi, with what has no length.
        #[test]
        fn one_that_cannot_pause_is_stopped() {
            let Some(film) = old_film("dlna-pause") else {
                return;
            };
            let habits = Habits {
                no_pause: true,
                ..Habits::default()
            };
            let mut session = Session::start(habits, &ctx());
            session.load(&film, secs(20)).unwrap();
            session.wait(PlayState::Playing);
            session.player.set_playing(false).unwrap();
            assert!(!session.fake.is_playing());
            let since = Instant::now();
            while since.elapsed() < POLL * 3 {
                let now = session.wait(PlayState::Paused);
                assert!((20..25).contains(&now.position.as_secs()), "{now:?}");
            }
            session.player.set_playing(true).unwrap();
            let now = session.wait(PlayState::Playing);
            assert!((20..25).contains(&now.position.as_secs()), "{now:?}");

            session.player.set_playing(false).unwrap();
            session.fake.take(Some("http://10.0.0.9/other.mp4"));
            session.wait(PlayState::Taken);
        }

        /// The first form that it plays is tried first the next time.
        #[test]
        fn one_form_after_the_other() {
            let Some(film) = old_film("dlna-forms") else {
                return;
            };
            let ctx = ctx();
            let habits = || Habits {
                // It says that it takes them all.
                plays: |o| o.length.is_some(),
                ..Habits::default()
            };
            let mut session = Session::start(habits(), &ctx);
            session.load(&film, Duration::ZERO).unwrap();
            let offered = session.fake.offered();
            assert_eq!(offered.length, Some(107_374_182_400));
            assert!(!offered.chunked);
            let loads = |fake: &FakeRenderer| {
                let log = fake.log();
                log.iter().filter(|a| *a == "SetAVTransportURI").count()
            };
            assert_eq!(loads(&session.fake), 3);

            let mut session = Session::start(habits(), &ctx);
            session.load(&film, Duration::ZERO).unwrap();
            assert_eq!(loads(&session.fake), 1);

            // Every form of it.
            let habits = Habits {
                refuses: |_| Some(714),
                ..Habits::default()
            };
            let mut session = Session::start(habits, &ctx);
            let e = session.load(&film, Duration::ZERO).unwrap_err();
            assert_eq!((e.kind(), e.code()), (ErrorKind::Unsupported, None));
            assert_eq!(loads(&session.fake), 5);
        }
    }

    fn look(transport: Transport, position: u64) -> Look {
        Look {
            transport,
            failed: false,
            position: Some(secs(position)),
            url: String::new(),
        }
    }

    /// Follows these answers, one every second. Returns the state and the
    /// position after each, and half a second later.
    fn follow(follower: &mut Follower, looks: &[Look]) -> Vec<(PlayState, u128, u128)> {
        let start = follower.position.1;
        let mut out = Vec::new();
        for (look, n) in looks.iter().zip(1..) {
            let now = start + secs(n);
            follower.follow(look, true, true, now);
            let at = |now| follower.position_at(now).as_millis();
            let later = now + Duration::from_millis(500);
            out.push((follower.state, at(now), at(later)));
        }
        out
    }

    #[test]
    fn the_position_runs_smoothly() {
        use PlayState::*;
        use Transport as T;
        let start = Instant::now();
        // A converted file that began 100 s into the film.
        let mut follower = Follower::new(secs(100), Some(secs(200)), start);
        // Whole seconds, read a little before or after they change.
        let looks = [0, 2, 2, 4, 4, 5].map(|s| look(T::Playing, s));
        let seen = follow(&mut follower, &looks);
        let expected = [
            (Playing, 100_000, 100_500),
            (Playing, 102_000, 102_500),
            (Playing, 103_000, 103_500),
            (Playing, 104_000, 104_500),
            (Playing, 105_000, 105_500),
            (Playing, 106_000, 106_500),
        ];
        assert_eq!(seen, expected);

        // It is moved with its own remote control, waits, and is paused.
        let looks = [
            look(T::Playing, 50),
            look(T::Busy, 50),
            look(T::Busy, 50),
            look(T::Busy, 50),
            look(T::Busy, 50),
            look(T::Paused, 51),
            look(T::Paused, 51),
        ];
        let seen: Vec<_> = follow(&mut follower, &looks).iter().map(|s| s.0).collect();
        let waits = [Playing, Playing, Playing, Playing, Buffering];
        assert_eq!(seen, [&waits[..], &[Paused, Paused]].concat());
        assert_eq!(follower.position_at(start + secs(99)).as_secs(), 151);
    }

    #[test]
    fn it_ends_near_its_end() {
        use PlayState::*;
        use Transport as T;
        for (duration, last) in [
            (Some(60), Ended),
            // Somebody stopped it in the middle.
            (Some(600), Taken),
            (None, Ended),
        ] {
            let mut follower = Follower::new(Duration::ZERO, duration.map(secs), Instant::now());
            // Not once it is between two states.
            let looks = [
                look(T::Stopped, 0),
                look(T::Playing, 57),
                look(T::Stopped, 0),
                look(T::Playing, 58),
                look(T::Stopped, 0),
                look(T::Stopped, 0),
            ];
            let seen: Vec<_> = follow(&mut follower, &looks).iter().map(|s| s.0).collect();
            let expected = [Buffering, Playing, Playing, Playing, Playing, last];
            assert_eq!(seen, expected, "{duration:?}");
        }
    }

    /// The clock of some goes on with the old position for a moment.
    #[test]
    fn a_seek_does_not_jump_back() {
        use Transport as T;
        let start = Instant::now();
        let mut follower = Follower::new(Duration::ZERO, Some(secs(600)), start);
        follow(&mut follower, &[look(T::Playing, 5)]);
        follower.moved(secs(300), start + secs(1));
        let looks = [5, 301, 302].map(|s| look(T::Playing, s));
        let seen: Vec<_> = follow(&mut follower, &looks)
            .iter()
            .map(|s| s.1 / 1000)
            .collect();
        assert_eq!(seen, [301, 301, 302]);
        // It did not go there after all.
        follower.moved(secs(100), start + secs(4));
        let looks = [305, 306, 307, 308].map(|s| look(T::Playing, s));
        let seen: Vec<_> = follow(&mut follower, &looks)
            .iter()
            .map(|s| s.1 / 1000)
            .collect();
        assert_eq!(seen[3], 308);
    }
}
