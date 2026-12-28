//! A session in which the receiver plays a file by itself. It fetches the
//! file from here (`net::serve`) and has the say about pause and position:
//! its own remote control works, too.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use super::rejoin::{is_loss, Backoff};
use super::ways::{self, How};
use super::{connect_all, receiver_failed, resolve_all, start, PlayerConnector};
use crate::ctx::Ctx;
use crate::error::{Error, ErrorKind, Result};
use crate::events::{
    ConnectedEvent, ConnectedReceiver, EndInfo, EndReason, Event, ReceiverEnd, ReceiverEndInfo,
    ReceiverState, ReceiverStats,
};
use crate::media::item::Item;
use crate::net::receiver::Kind;
use crate::net::serve::MediaServer;
use crate::net::target::{Target, Wanted};
use crate::opts::FileOptions;
use crate::types::{PlayState, Playback, Player, Protocol, BROKE_OFF};

/// How long a wait for news of the receiver may take: a stop and the user's
/// wishes wait for its end.
const POLL: Duration = Duration::from_millis(100);
/// How far a file has to get beyond the place at which it broke off last to be
/// loaded again when it breaks off once more. Else it is the file that is broken.
const PROGRESS: Duration = Duration::from_secs(10);
/// How many times it is loaded again at one place while the connection is lost in
/// between: that may be why, but a file can also bring a receiver down.
const TRIES: u32 = 5;

/// Controls a file that the receiver plays by itself. Made up front and given
/// to [`Options::remote`](crate::Options::remote); cloning shares it.
///
/// A new wish replaces an older one that was not carried out yet, so a slider
/// can be dragged. What comes of them is in
/// [`Event::Playback`](crate::Event::Playback).
#[derive(Debug, Clone, Default)]
pub struct Remote(Arc<Mutex<Wishes>>);

#[derive(Debug, Clone, Copy, Default)]
struct Wishes {
    playing: Option<bool>,
    seek: Option<Duration>,
}

impl Remote {
    /// A remote control for one session to come.
    pub fn new() -> Remote {
        Remote::default()
    }

    /// Plays on, or pauses.
    pub fn set_playing(&self, on: bool) {
        self.lock().playing = Some(on);
    }

    /// Goes on from `to`, playing or paused as before.
    pub fn seek(&self, to: Duration) {
        self.lock().seek = Some(to);
    }

    fn lock(&self) -> MutexGuard<'_, Wishes> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Passes the wishes on. One that meets a lost connection stays for when
    /// it is back; one that the receiver refuses does not end the playback.
    fn carry_out(&self, player: &mut dyn Player) -> Result<()> {
        let refused = |result| match result {
            Err(e) if !is_loss(&e) => {
                warn!("the receiver refused: {e}");
                Ok(())
            }
            result => result,
        };
        let wishes = *self.lock();
        if let Some(to) = wishes.seek {
            refused(player.seek(to))?;
            self.lock().seek.take_if(|newest| *newest == to);
        }
        if let Some(on) = wishes.playing {
            refused(player.set_playing(on))?;
            self.lock().playing.take_if(|newest| *newest == on);
        }
        Ok(())
    }
}

/// Has the receiver `to` play `item`, until it ends.
pub fn play_item(item: &Item, to: &[Wanted], opts: &FileOptions, ctx: &Ctx) -> Result<()> {
    play_item_with(item, to, opts, &|t| ways::connect_player(t, ctx), ctx)
}

/// [`play_item`] with the connector given: the tests use fakes.
fn play_item_with(
    item: &Item,
    to: &[Wanted],
    opts: &FileOptions,
    connect: PlayerConnector<'_>,
    ctx: &Ctx,
) -> Result<()> {
    if to.len() != 1 {
        return Err(Error::usage("a file plays by itself on one receiver"));
    }
    let kind = match item.contents.video {
        Some(_) => Kind::Video,
        None => Kind::Audio,
    };
    let contacts = resolve_all(to, kind, opts.protocol, ctx);
    if ctx.stop.requested() {
        return Ok(());
    }
    let mut contacts = contacts?;
    contacts.iter_mut().for_each(|c| c.only(How::Plays));
    let loaded = connect_all(
        &contacts,
        &|t, _| load(t, item, opts.start_at, connect),
        ctx,
    );
    if ctx.stop.requested() && loaded.is_err() {
        return Ok(());
    }
    loaded?
        .into_iter()
        .try_for_each(|loaded| run(loaded, opts, ctx))
}

/// A receiver that took a file.
pub(super) struct Loaded<'a> {
    player: Box<dyn Player>,
    protocol: Protocol,
    /// Where it fetches the file.
    server: MediaServer,
    item: &'a Item,
}

/// Connects the receiver and has it begin to play `item`, from `at` on.
pub(super) fn load<'a>(
    target: &Target,
    item: &'a Item,
    at: Duration,
    connect: PlayerConnector<'_>,
) -> Result<Loaded<'a>> {
    let mut player = connect(target)?;
    let server = MediaServer::start(target)?;
    let at = start(at, item.contents.duration);
    if let Err(e) = player.load(item, &server, at) {
        if let Err(e) = player.stop() {
            debug!("{}: stop: {e}", player.name());
        }
        // It takes none of the forms that there are of the file.
        return Err(match (e.kind(), e.code()) {
            (ErrorKind::Unsupported, None) => e.with_code("not-playable"),
            _ => e,
        });
    }
    Ok(Loaded {
        player,
        protocol: target.protocol,
        server,
        item,
    })
}

/// Lets the file play, and says how it ended.
pub(super) fn run(loaded: Loaded<'_>, opts: &FileOptions, ctx: &Ctx) -> Result<()> {
    let Loaded {
        mut player,
        protocol,
        mut server,
        item,
    } = loaded;
    let name = player.name().to_owned();
    ctx.events.emit(Event::Connected(ConnectedEvent {
        receivers: vec![ConnectedReceiver {
            name: name.clone(),
            protocol,
        }],
        picture: None,
    }));
    let result = match play_file(&mut *player, item, &mut server, opts, ctx) {
        Err(e) if ctx.stop.requested() => {
            debug!("{name}: after the stop request: {e}");
            Ok(EndReason::Stopped)
        }
        result => result,
    };
    let (state, end) = match &result {
        Ok(EndReason::ReceiversGone) => (ReceiverState::Ended, ReceiverEnd::Ended),
        Ok(_) => (ReceiverState::Stopped, ReceiverEnd::Stopped),
        Err(_) => (ReceiverState::Failed, ReceiverEnd::Failed),
    };
    // What somebody else started there is left alone.
    if state != ReceiverState::Ended {
        if let Err(e) = player.stop() {
            warn!("{name}: stop: {e}");
        }
    }
    let error = result.as_ref().err();
    ctx.events.receiver(&name, state, error);
    ctx.events.emit(Event::End(EndInfo {
        reason: *result.as_ref().unwrap_or(&EndReason::ReceiversGone),
        receivers: vec![ReceiverEndInfo {
            stats: ReceiverStats {
                name: name.clone(),
                ..ReceiverStats::default()
            },
            end,
            error: error.map(Error::to_string),
        }],
    }));
    result.map(drop).map_err(|e| receiver_failed(name, e))
}

/// Follows the playback of `item` until it ends, somebody stops it, or the
/// receiver is lost for good.
fn play_file(
    player: &mut dyn Player,
    item: &Item,
    server: &mut MediaServer,
    opts: &FileOptions,
    ctx: &Ctx,
) -> Result<EndReason> {
    let mut last: Option<Playback> = None;
    // Where to load the file again.
    let mut again = None;
    // Where it broke off last, how many times it did there, and whether the
    // connection was lost since then.
    let mut broke_off: Option<(Duration, u32)> = None;
    let mut lost = false;
    while !ctx.stop.requested() {
        let loaded = match again {
            // Each time adds what it offers.
            Some(at) => server.renew().and_then(|()| player.load(item, server, at)),
            None => Ok(()),
        };
        let news = loaded
            .and_then(|()| opts.remote.carry_out(player))
            .and_then(|()| player.status(POLL));
        let mut now = match news {
            Ok(playback) => playback,
            // What gives up then has not lost the receiver.
            Err(_) if ctx.stop.requested() => break,
            Err(e) if e.code() == Some("taken") => return Ok(EndReason::ReceiversGone),
            Err(e) if is_loss(&e) && !opts.reconnect.is_zero() => {
                reconnect(player, e, opts.reconnect, ctx)?;
                lost = true;
                continue;
            }
            Err(e) if e.code() == Some(BROKE_OFF) => {
                let first = || start(opts.start_at, item.contents.duration);
                let at = last.map_or_else(first, |last| last.position);
                let same = broke_off.filter(|(before, _)| at.abs_diff(*before) < PROGRESS);
                let times = same.map_or(0, |(_, times)| times);
                if times >= if lost { TRIES } else { 1 } {
                    return Err(e);
                }
                info!("{}: {e}; loading it again from {at:?}", player.name());
                (again, broke_off, lost) = (Some(at), Some((at, times + 1)), false);
                if last.is_some_and(|last| last.state == PlayState::Paused) {
                    opts.remote.lock().playing.get_or_insert(false);
                }
                continue;
            }
            Err(e) => return Err(e),
        };
        now.duration = now.duration.or(item.contents.duration);
        if last.is_none_or(|last| differs(&last, &now)) {
            ctx.events.emit(Event::Playback(now));
            last = Some(now);
        }
        match now.state {
            PlayState::Taken => return Ok(EndReason::ReceiversGone),
            PlayState::Ended if !opts.looped => return Ok(EndReason::Eof),
            PlayState::Ended => (again, broke_off) = (Some(Duration::ZERO), None),
            _ => again = None,
        }
    }
    Ok(EndReason::Stopped)
}

/// Whether `now` is news after `last`: anything but the position, or that by
/// a second.
fn differs(last: &Playback, now: &Playback) -> bool {
    let same = Playback {
        position: last.position,
        ..*now
    };
    same != *last || now.position.abs_diff(last.position) >= Duration::from_secs(1)
}

/// Connects the receiver again, for at most `window`; it plays on meanwhile.
/// Returns early when the session is stopped.
fn reconnect(player: &mut dyn Player, loss: Error, window: Duration, ctx: &Ctx) -> Result<()> {
    let name = player.name().to_owned();
    info!("lost {name} ({loss}); reconnecting…");
    ctx.events.receiver(&name, ReceiverState::Lost, Some(&loss));
    let since = Instant::now();
    let mut delay = Backoff::DEFAULT.first;
    while !ctx.stop.requested() {
        match player.reconnect() {
            Ok(()) => {
                let secs = since.elapsed().as_secs_f64();
                info!("{name} back after {secs:.1} s");
                ctx.events.receiver(&name, ReceiverState::Reconnected, None);
                return Ok(());
            }
            Err(e) if is_loss(&e) && since.elapsed() < window => {
                debug!("{name}: reconnecting: {e}");
            }
            Err(e) => {
                ctx.events.receiver(&name, ReceiverState::GaveUp, Some(&e));
                return Err(e);
            }
        }
        // The last attempt at the end of the window.
        let next = (since.elapsed() + delay).min(window);
        while since.elapsed() < next && !ctx.stop.requested() {
            std::thread::sleep(Duration::from_millis(20));
        }
        delay = Backoff::DEFAULT.next(delay);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::Events;
    use crate::net::http::{Conn, Headers, Request, Version};
    use crate::net::receiver::{self, tests::cast};
    use crate::net::serve::Resource;
    use crate::session::contract::{self, film, Renderer, LENGTH};
    use crate::storage::Storage;
    use crate::util::stop::Stop;
    use std::net::TcpStream;

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    /// What a test does to the receiver when it is asked for the nth time how
    /// it stands.
    type Script = Box<dyn FnMut(u32, &mut Receiver) -> Result<()> + Send>;

    /// A receiver on which a second passes with every look at it.
    struct Receiver {
        state: PlayState,
        position: Duration,
        /// Attempts to reach it that fail.
        unreachable: u32,
        /// It plays no file.
        refuses: bool,
        /// It cannot reach this computer.
        blocked: bool,
        /// It loads until it is stopped.
        hesitates: bool,
        /// The commands it got.
        log: Vec<String>,
    }

    impl Default for Receiver {
        fn default() -> Receiver {
            Receiver {
                state: PlayState::Buffering,
                position: Duration::ZERO,
                unreachable: 0,
                refuses: false,
                blocked: false,
                hesitates: false,
                log: Vec::new(),
            }
        }
    }

    type Tv = Arc<Mutex<Receiver>>;

    struct Fake {
        tv: Tv,
        looks: u32,
        script: Script,
        stop: Stop,
    }

    impl Fake {
        /// Reaches the receiver, for a command.
        fn command(&self, what: impl Into<String>) -> Result<MutexGuard<'_, Receiver>> {
            let mut tv = self.tv.lock().unwrap();
            if tv.unreachable > 0 {
                tv.unreachable -= 1;
                return Err(Error::closed("gone"));
            }
            tv.log.push(what.into());
            Ok(tv)
        }
    }

    /// Fetches the beginning of `url`, as a player does.
    fn fetch(url: &str) -> Vec<u8> {
        let (host, path) = url
            .strip_prefix("http://")
            .and_then(|rest| rest.split_once('/'))
            .unwrap();
        let mut conn = Conn::new(TcpStream::connect(host).unwrap());
        let request = Request::new("GET", &format!("/{path}"), Version::Http11);
        let response = conn.request(&request.header("Range", "bytes=0-3")).unwrap();
        assert_eq!(response.status, 206);
        response.body
    }

    impl Player for Fake {
        fn name(&self) -> &str {
            "Fake TV"
        }

        fn load(&mut self, item: &Item, server: &MediaServer, at: Duration) -> Result<()> {
            let mut headers = Headers::new();
            headers.set("Content-Type", &*item.contents.mime);
            let body = item.file.clone();
            let url = server.add(Resource { body, headers }, item.contents.extension())?;
            assert!(url.ends_with(".mp4"), "{url}");
            // Nothing is left of the times before when it is looped, as soon
            // as the server is through with the last answer.
            let until = Instant::now() + secs(10);
            while Arc::strong_count(&item.file) > 2 {
                assert!(Instant::now() < until, "the server keeps the file");
                std::thread::sleep(Duration::from_millis(5));
            }
            let mut tv = self.command(format!("load {}", at.as_secs()))?;
            if tv.refuses {
                return Err(Error::unsupported("no player for it"));
            }
            if tv.blocked {
                let e = Error::unsupported("it cannot reach this computer");
                return Err(e.with_code("blocked"));
            }
            let mut start = [0; 4];
            item.file.open(0)?.read_exact(&mut start)?;
            assert_eq!(fetch(&url), start);
            if tv.hesitates {
                while !self.stop.requested() {
                    std::thread::sleep(Duration::from_millis(10));
                }
                return Err(Error::closed("stopped"));
            }
            (tv.state, tv.position) = (PlayState::Playing, at);
            Ok(())
        }

        fn set_playing(&mut self, on: bool) -> Result<()> {
            self.command(if on { "play" } else { "pause" })?.state = match on {
                true => PlayState::Playing,
                false => PlayState::Paused,
            };
            Ok(())
        }

        fn seek(&mut self, to: Duration) -> Result<()> {
            let mut tv = self.command(format!("seek {}", to.as_secs()))?;
            if to > LENGTH {
                return Err(Error::protocol("no such place"));
            }
            tv.position = to;
            Ok(())
        }

        fn status(&mut self, _: Duration) -> Result<Playback> {
            self.looks += 1;
            let mut tv = self.tv.lock().unwrap();
            (self.script)(self.looks, &mut tv)?;
            if tv.state == PlayState::Playing {
                tv.position += secs(1);
                if tv.position >= LENGTH {
                    tv.state = PlayState::Ended;
                }
            }
            Ok(Playback {
                state: tv.state,
                position: tv.position,
                duration: None,
                seekable: true,
            })
        }

        fn reconnect(&mut self) -> Result<()> {
            self.command("reconnect").map(drop)
        }

        fn stop(&mut self) -> Result<()> {
            let mut tv = self.command("stop")?;
            if tv.state != PlayState::Taken {
                tv.state = PlayState::Ended;
            }
            Ok(())
        }
    }

    impl Renderer for Tv {
        fn connect(&self, ctx: &Ctx) -> Result<Box<dyn Player>> {
            Ok(Box::new(Fake {
                tv: self.clone(),
                looks: 0,
                script: Box::new(|_, tv| {
                    // No news in between.
                    std::thread::sleep(Duration::from_millis(50));
                    match tv.unreachable {
                        0 => Ok(()),
                        _ => Err(Error::closed("gone")),
                    }
                }),
                stop: ctx.stop.clone(),
            }))
        }

        fn is_playing(&self) -> bool {
            let state = self.lock().unwrap().state;
            matches!(state, PlayState::Playing | PlayState::Taken)
        }

        fn finish(&self) {
            self.lock().unwrap().position = LENGTH;
        }

        fn take(&self) {
            self.lock().unwrap().state = PlayState::Taken;
        }

        fn vanish(&self) {
            self.lock().unwrap().unreachable = u32::MAX;
        }

        fn come_back(&self) {
            self.lock().unwrap().unreachable = 0;
        }

        fn refuse(&self) {
            self.lock().unwrap().refuses = true;
        }

        fn block(&self) {
            self.lock().unwrap().blocked = true;
        }

        fn hesitate(&self) {
            self.lock().unwrap().hesitates = true;
        }
    }

    #[test]
    fn the_fake_keeps_the_contract() {
        contract::player(Tv::default);
    }

    /// A receiver that plays files, as discovery finds it.
    fn tv() -> Wanted {
        Wanted::Device(Box::new(receiver::Receiver {
            cast: Some(cast("Fake TV", "127.0.0.1")),
            ..Default::default()
        }))
    }

    fn options() -> FileOptions {
        FileOptions {
            protocol: None,
            reconnect: secs(20),
            start_at: Duration::ZERO,
            looped: false,
            remote: Remote::new(),
        }
    }

    /// How a session went.
    struct Played {
        result: Result<()>,
        /// The commands the receiver got.
        log: Vec<String>,
        events: Vec<Event>,
    }

    impl Played {
        fn playbacks(&self) -> Vec<Playback> {
            let playback = |e: &Event| match e {
                Event::Playback(p) => Some(*p),
                _ => None,
            };
            self.events.iter().filter_map(playback).collect()
        }

        fn states(&self) -> Vec<ReceiverState> {
            let state = |e: &Event| match e {
                Event::Receiver(r) => Some(r.state),
                _ => None,
            };
            self.events.iter().filter_map(state).collect()
        }

        fn end(&self) -> (EndReason, ReceiverEnd) {
            match self.events.last() {
                Some(Event::End(e)) => (e.reason, e.receivers[0].end),
                e => panic!("{e:?}"),
            }
        }
    }

    /// Plays the film on a [`Fake`] that `script` happens to.
    fn play(
        opts: &FileOptions,
        ctx: Ctx,
        script: impl FnMut(u32, &mut Receiver) -> Result<()> + Send + 'static,
    ) -> Played {
        let tv = Tv::default();
        let fake = Mutex::new(Some(Fake {
            tv: tv.clone(),
            looks: 0,
            script: Box::new(script),
            stop: ctx.stop.clone(),
        }));
        let connect = |_: &Target| Ok(Box::new(fake.lock().unwrap().take().unwrap()) as _);
        let (result, events) = play_on(opts, ctx, &connect);
        let log = std::mem::take(&mut tv.lock().unwrap().log);
        Played {
            result,
            log,
            events,
        }
    }

    fn play_on(
        opts: &FileOptions,
        mut ctx: Ctx,
        connect: PlayerConnector<'_>,
    ) -> (Result<()>, Vec<Event>) {
        let events = Arc::<Mutex<Vec<Event>>>::default();
        let sent = events.clone();
        ctx.events = Events::to(move |e| sent.lock().unwrap().push(e));
        let result = play_item_with(&film(), &[tv()], opts, connect, &ctx);
        let events = std::mem::take(&mut *events.lock().unwrap());
        (result, events)
    }

    fn ctx() -> Ctx {
        Ctx::new(Storage::memory())
    }

    #[test]
    fn a_file_plays_to_its_end() {
        let played = play(&options(), ctx(), |_, _| Ok(()));
        played.result.as_ref().unwrap();
        assert_eq!(played.log, ["load 0", "stop"]);
        assert_eq!(played.end(), (EndReason::Eof, ReceiverEnd::Stopped));
        use ReceiverState::*;
        assert_eq!(played.states(), [Connected, Stopped]);
        let playbacks = played.playbacks();
        assert_eq!(playbacks.len(), 60);
        // The receiver does not know the length, but we do.
        assert!(playbacks.iter().all(|p| p.duration == Some(LENGTH)));
        assert_eq!(playbacks[0].position, secs(1));
        assert_eq!(playbacks[59].state, PlayState::Ended);
    }

    #[test]
    fn the_user_and_the_receiver_both_have_a_remote_control() {
        let opts = options();
        let remote = opts.remote.clone();
        let played = play(&opts, ctx(), move |look, receiver| {
            match look {
                3 => remote.set_playing(false),
                // Dragged while it is paused: only the last one counts.
                6 => {
                    remote.seek(secs(20));
                    remote.seek(secs(70));
                    remote.seek(secs(50));
                }
                8 => remote.set_playing(true),
                // Refused, and it plays on.
                10 => remote.seek(LENGTH * 2),
                // At the receiver.
                12 => receiver.state = PlayState::Paused,
                14 => receiver.state = PlayState::Playing,
                _ => {}
            }
            Ok(())
        });
        played.result.as_ref().unwrap();
        let log = ["load 0", "pause", "seek 50", "play", "seek 120", "stop"];
        assert_eq!(played.log, log);
        let seen: Vec<_> = played
            .playbacks()
            .iter()
            .map(|p| (p.state, p.position.as_secs()))
            .collect();
        use PlayState::*;
        let start = [
            (Playing, 1),
            (Playing, 2),
            (Playing, 3),
            (Paused, 3),
            (Paused, 50),
            (Playing, 51),
            (Playing, 52),
            (Playing, 53),
            (Paused, 53),
            (Playing, 54),
        ];
        assert_eq!(seen[..start.len()], start);
        assert_eq!(seen.last(), Some(&(Ended, 60)));
    }

    #[test]
    fn what_somebody_else_started_is_left_alone() {
        let played = play(&options(), ctx(), |look, receiver| {
            if look == 5 {
                receiver.state = PlayState::Taken;
            }
            Ok(())
        });
        played.result.as_ref().unwrap();
        assert_eq!(played.log, ["load 0"]);
        assert_eq!(played.end(), (EndReason::ReceiversGone, ReceiverEnd::Ended));
        assert_eq!(played.states().last(), Some(&ReceiverState::Ended));
    }

    #[test]
    fn a_loss_does_not_end_it() {
        let opts = options();
        let remote = opts.remote.clone();
        let played = play(&opts, ctx(), move |look, receiver| {
            if look == 5 {
                receiver.unreachable = 1;
                receiver.position = secs(30);
                // Heard once it is back.
                remote.set_playing(false);
                return Err(Error::closed("gone"));
            }
            if look == 8 {
                remote.set_playing(true);
            }
            Ok(())
        });
        played.result.as_ref().unwrap();
        assert_eq!(played.log, ["load 0", "reconnect", "pause", "play", "stop"]);
        use ReceiverState::*;
        assert_eq!(played.states(), [Connected, Lost, Reconnected, Stopped]);
        assert!(played.playbacks().iter().any(|p| p.position == secs(30)));
    }

    /// It ran out of data while the network was away, say.
    #[test]
    fn a_file_that_breaks_off_goes_on() {
        let broke_off = || Error::protocol("it cannot fetch it").with_code(BROKE_OFF);
        let opts = options();
        let remote = opts.remote.clone();
        let played = play(&opts, ctx(), move |look, receiver| {
            match look {
                5 | 20 => {
                    // Not where it is then.
                    receiver.position = Duration::ZERO;
                    return Err(broke_off());
                }
                // It stays paused.
                18 => remote.set_playing(false),
                22 => remote.set_playing(true),
                _ => {}
            }
            Ok(())
        });
        played.result.as_ref().unwrap();
        let log = [
            "load 0", "load 4", "pause", "load 17", "pause", "play", "stop",
        ];
        assert_eq!(played.log, log);
        assert_eq!(played.end().0, EndReason::Eof);
        assert_eq!(played.playbacks().last().unwrap().position, LENGTH);

        // But not for ever at the same place.
        let played = play(&options(), ctx(), move |look, _| match look {
            ..15 => Ok(()),
            _ => Err(broke_off()),
        });
        assert_eq!(played.result.unwrap_err().kind(), ErrorKind::Protocol);
        assert_eq!(played.log, ["load 0", "load 14", "stop"]);
    }

    /// A network that comes and goes is no broken file. But what always takes the
    /// receiver down with it is one.
    #[test]
    fn a_file_breaks_off_each_time_the_network_is_away() {
        let broke_off = || Error::protocol("it cannot fetch it").with_code(BROKE_OFF);
        let gone = || Error::closed("gone");
        let played = play(&options(), ctx(), move |look, _| match look {
            5 | 12 => Err(gone()),
            6 | 13 => Err(broke_off()),
            _ => Ok(()),
        });
        played.result.as_ref().unwrap();
        assert_eq!(played.end().0, EndReason::Eof);
        let loads = |played: &Played| {
            let loads = played.log.iter().filter(|l| l.starts_with("load"));
            loads.count() as u32
        };
        assert_eq!(loads(&played), 3);

        let played = play(&options(), ctx(), move |look, _| match look % 3 {
            0 => Err(gone()),
            1 if look > 3 => Err(broke_off()),
            _ => Ok(()),
        });
        played.result.as_ref().unwrap_err();
        assert_eq!(loads(&played), 1 + TRIES);
    }

    #[test]
    fn a_stop_is_no_loss() {
        let ctx = ctx();
        let stop = ctx.stop.clone();
        let played = play(&options(), ctx, move |look, _| {
            if look == 3 {
                stop.request();
                return Err(Error::closed("gave up"));
            }
            Ok(())
        });
        played.result.as_ref().unwrap();
        use ReceiverState::*;
        assert_eq!(played.states(), [Connected, Stopped]);
        assert_eq!(played.end().0, EndReason::Stopped);
    }

    #[test]
    fn a_receiver_that_stays_away_is_given_up() {
        let mut opts = options();
        opts.reconnect = Duration::from_millis(100);
        let played = play(&opts, ctx(), |look, receiver| {
            if look == 2 {
                receiver.unreachable = u32::MAX;
                return Err(Error::closed("gone"));
            }
            Ok(())
        });
        let e = played.result.as_ref().unwrap_err();
        assert_eq!(e.code(), Some("connection-lost"));
        assert_eq!(e.device(), Some("Fake TV"));
        assert_eq!(played.end().1, ReceiverEnd::Failed);
        use ReceiverState::*;
        assert_eq!(played.states(), [Connected, Lost, GaveUp, Failed]);
    }

    #[test]
    fn a_looped_file_starts_over_until_it_is_stopped() {
        let mut opts = options();
        opts.looped = true;
        let ctx = ctx();
        let stop = ctx.stop.clone();
        let played = play(&opts, ctx, move |look, receiver| {
            match look {
                // The loss is noticed when it starts over.
                61 => return Err(Error::closed("gone")),
                100 => receiver.position = secs(59),
                105 => stop.request(),
                _ => {}
            }
            Ok(())
        });
        played.result.as_ref().unwrap();
        let log = ["load 0", "load 0", "reconnect", "load 0", "load 0", "stop"];
        assert_eq!(played.log, log);
        assert_eq!(played.end(), (EndReason::Stopped, ReceiverEnd::Stopped));
    }

    #[test]
    fn a_file_starts_part_way_but_starts_over_from_its_beginning() {
        let log = |start_at, looped| {
            let mut opts = options();
            (opts.start_at, opts.looped) = (start_at, looped);
            let ctx = ctx();
            let stop = ctx.stop.clone();
            let played = play(&opts, ctx, move |look, _| {
                if look == 70 {
                    stop.request();
                }
                Ok(())
            });
            played.result.as_ref().unwrap();
            // It is never seen anywhere else.
            let first = played.playbacks()[0].position;
            assert!(first >= start_at || start_at >= LENGTH, "{first:?}");
            played.log
        };
        assert_eq!(log(secs(20), false), ["load 20", "stop"]);
        assert_eq!(log(secs(20), true), ["load 20", "load 0", "stop"]);
        assert_eq!(log(LENGTH, false), ["load 0", "stop"]);
    }

    /// Fails to load the file, after something happened.
    struct Refuses<F>(F);

    impl<F: FnMut() -> Error + Send> Player for Refuses<F> {
        fn name(&self) -> &str {
            "Fake TV"
        }
        fn load(&mut self, _: &Item, _: &MediaServer, _: Duration) -> Result<()> {
            Err(self.0())
        }
        fn set_playing(&mut self, _: bool) -> Result<()> {
            unreachable!()
        }
        fn seek(&mut self, _: Duration) -> Result<()> {
            unreachable!()
        }
        fn status(&mut self, _: Duration) -> Result<Playback> {
            unreachable!()
        }
        fn reconnect(&mut self) -> Result<()> {
            unreachable!()
        }
        fn stop(&mut self) -> Result<()> {
            Ok(())
        }
    }

    /// Only the player knows why: a receiver that refuses a file by its type
    /// alone does not ask for it either.
    #[test]
    fn a_refused_file_is_told_from_a_blocked_connection() {
        for (code, expected) in [(None, "not-playable"), (Some("blocked"), "blocked")] {
            let refuse = move || {
                let e = Error::unsupported("no");
                match code {
                    Some(code) => e.with_code(code),
                    None => e,
                }
            };
            let connect = |_: &Target| Ok(Box::new(Refuses(refuse)) as _);
            let (result, _) = play_on(&options(), ctx(), &connect);
            let e = result.unwrap_err();
            assert_eq!(
                (e.kind(), e.code()),
                (ErrorKind::Unsupported, Some(expected))
            );
        }
    }

    #[test]
    fn a_stop_while_it_loads_is_no_error() {
        let ctx = ctx();
        let stop = ctx.stop.clone();
        let connect = move |_: &Target| {
            let stop = stop.clone();
            let refuse = move || {
                stop.request();
                Error::closed("stopped")
            };
            Ok(Box::new(Refuses(refuse)) as _)
        };
        let (result, events) = play_on(&options(), ctx, &connect);
        result.unwrap();
        let connected = |e: &Event| matches!(e, Event::Connected(_));
        assert!(!events.iter().any(connected), "{events:?}");
    }

    /// Plays a film of four seconds from disk, from `start_at` on, to a TV with
    /// AirPlay that `tv` stands for, too. Returns what happened and the
    /// pictures it was sent. `None` without ffmpeg.
    #[cfg(feature = "ffmpeg")]
    fn play_from_disk(name: &str, tv: &Tv, start_at: Duration) -> Option<(Vec<Event>, usize)> {
        use crate::airplay::fake_mirror::FakeMirror;
        use crate::media::ffmpeg;
        use crate::opts::InputSpec;
        use crate::session::{play_with, rejoin::Rejoin, Frames};
        use crate::types::Wish;

        let (bin, _) = ffmpeg::tests::real_ffmpeg()?;
        let dir = crate::storage::tests::temp_dir(name);
        let film = dir.join("film.mp4");
        let made = ffmpeg::command(&bin)
            .args(["-v", "error", "-f", "lavfi", "-i", "testsrc2=s=320x180:d=4"])
            .args(["-c:v", "libx264", "-preset", "ultrafast"])
            .arg(&film)
            .status()
            .unwrap();
        assert!(made.success());

        let mut airplay = crate::net::device::tests::lan_devices().remove(0);
        let service = airplay.airplay.as_mut().unwrap();
        service.txt.features = Some(1 << 7);
        let receiver = receiver::Receiver {
            airplay: Some(airplay),
            cast: Some(cast("TV", "127.0.0.1")),
            ..Default::default()
        };
        let mut opts = crate::Options::new()
            .ffmpeg_path(bin)
            .start_at(start_at)
            .play_options(InputSpec::Path(film.into()));
        opts.to = vec![Wanted::Device(Box::new(receiver))];

        let events = Arc::<Mutex<Vec<Event>>>::default();
        let (mut ctx, sent) = (ctx(), events.clone());
        ctx.events = Events::to(move |e| sent.lock().unwrap().push(e));
        let screen = FakeMirror::tv();
        play_with(
            None,
            opts,
            Frames::none(),
            &|_: &Target, wish: &Wish| contract::Screen::connect(&screen, wish),
            &|_| tv.connect(&ctx),
            &ctx,
            &Rejoin::system(Duration::ZERO, &ctx),
        )
        .unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        let events = std::mem::take(&mut *events.lock().unwrap());
        Some((events, contract::Screen::pictures(&screen).len()))
    }

    #[cfg(feature = "ffmpeg")]
    #[test]
    fn a_file_plays_by_itself_or_is_mirrored() {
        let tv = Tv::default();
        let Some((events, pictures)) = play_from_disk("file-plays", &tv, secs(1)) else {
            return;
        };
        assert_eq!(pictures, 0);
        let protocols = |events: &[Event]| -> Vec<Protocol> {
            let connected = events.iter().filter_map(|e| match e {
                Event::Connected(c) => Some(c),
                _ => None,
            });
            let receivers = connected.flat_map(|c| &c.receivers);
            receivers.map(|r| r.protocol).collect()
        };
        assert_eq!(protocols(&events), [Protocol::Cast]);
        let playback = |e: &Event| match e {
            Event::Playback(p) => Some(*p),
            _ => None,
        };
        let last = events.iter().filter_map(playback).next_back().unwrap();
        // What ffprobe said.
        assert_eq!(last.duration, Some(secs(4)));
        assert_eq!(tv.lock().unwrap().log[0], "load 1");

        let tv = Tv::default();
        tv.refuse();
        let (events, pictures) = play_from_disk("file-mirrored", &tv, secs(1)).unwrap();
        // Three seconds of 25 each.
        assert!((60..80).contains(&pictures), "{pictures}");
        let position = |e: &Event| match e {
            Event::Stats(s) => s.position.map(|p| p.as_secs_f64().round()),
            _ => None,
        };
        let positions: Vec<_> = events.iter().filter_map(position).collect();
        assert!(positions.starts_with(&[2.0, 3.0]), "{positions:?}");
        assert!(!events.iter().any(|e| playback(e).is_some()));
        assert_eq!(protocols(&events), [Protocol::AirPlay]);
        // Nobody hears of the refusal.
        let connected = |e: &Event| matches!(e, Event::Connected(c) if c.picture.is_some());
        assert_eq!(events.iter().filter(|e| connected(e)).count(), 1);
        let failed =
            |e: &Event| matches!(e, Event::Receiver(r) if r.state == ReceiverState::Failed);
        assert!(!events.iter().any(failed), "{events:?}");
    }

    #[test]
    fn a_receiver_that_does_not_connect_is_named() {
        let connect = |_: &Target| Err(Error::closed("no answer"));
        let (result, events) = play_on(&options(), ctx(), &connect);
        assert_eq!(result.unwrap_err().device(), Some("Fake TV"));
        let failed =
            |e: &Event| matches!(e, Event::Receiver(r) if r.state == ReceiverState::Failed);
        assert!(events.iter().any(failed), "{events:?}");
    }
}
