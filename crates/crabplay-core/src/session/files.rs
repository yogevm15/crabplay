//! A session in which the receiver plays a file by itself. It fetches the
//! file from here (`net::serve`) and has the say about pause and position:
//! its own remote control works, too.

use std::net::IpAddr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use super::rejoin::{is_loss, Backoff};
use super::{connect_player, receiver_failed, resolve_all};
use crate::ctx::Ctx;
use crate::error::{Error, ErrorKind, Result};
use crate::events::{
    ConnectedEvent, EndInfo, EndReason, Event, Progress, ReceiverEnd, ReceiverEndInfo,
    ReceiverState, ReceiverStats, Step,
};
use crate::media::item::Item;
use crate::net::serve::MediaServer;
use crate::net::target::{self, Target};
use crate::opts::FileOptions;
use crate::types::{PlayState, Playback, Player};

/// How long a wait for news of the receiver may take: a stop and the user's
/// wishes wait for its end.
const POLL: Duration = Duration::from_millis(100);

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

/// Has the receiver of `opts` play `item`, until it ends.
pub fn play_item(item: &Item, opts: &FileOptions, ctx: &Ctx) -> Result<()> {
    play_item_with(item, opts, &connect_player, ctx)
}

/// [`play_item`] with the connector given: the tests use fakes.
fn play_item_with(
    item: &Item,
    opts: &FileOptions,
    connect: &dyn Fn(&Target) -> Result<Box<dyn Player>>,
    ctx: &Ctx,
) -> Result<()> {
    if opts.to.len() != 1 {
        return Err(Error::usage("a file plays by itself on one receiver"));
    }
    let targets = resolve_all(&opts.to, &ctx.events);
    if ctx.stop.requested() {
        return Ok(());
    }
    let (player, addr) = connect_to(&targets?[0], connect, ctx)?;
    if ctx.stop.requested() {
        return Ok(());
    }
    run(player, addr, item, opts, ctx)
}

/// Connects the receiver; returns it with its address, which it may have
/// changed.
fn connect_to(
    target: &Target,
    connect: &dyn Fn(&Target) -> Result<Box<dyn Player>>,
    ctx: &Ctx,
) -> Result<(Box<dyn Player>, IpAddr)> {
    let name = target.label();
    ctx.events
        .progress(Progress::Begin(Step::Connect(name.clone())));
    let connected = target::reach(target, |t| Ok((connect(t)?, t.addr.ip())));
    match connected {
        Ok((player, addr)) => {
            ctx.events.receiver(&name, ReceiverState::Connected, None);
            ctx.events.emit(Event::Connected(ConnectedEvent {
                receivers: vec![player.name().to_owned()],
            }));
            Ok((player, addr))
        }
        Err(e) => {
            ctx.events.receiver(&name, ReceiverState::Failed, Some(&e));
            Err(e.with_device(name))
        }
    }
}

/// Plays `item` on the connected `player` at `addr`, and says how it ended.
fn run(
    mut player: Box<dyn Player>,
    addr: IpAddr,
    item: &Item,
    opts: &FileOptions,
    ctx: &Ctx,
) -> Result<()> {
    let name = player.name().to_owned();
    let server = MediaServer::start(addr)?;
    let result = match play_file(&mut *player, item, &server, opts, ctx) {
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

/// Plays `item` until it ends, somebody stops it, or the receiver is lost for
/// good.
fn play_file(
    player: &mut dyn Player,
    item: &Item,
    server: &MediaServer,
    opts: &FileOptions,
    ctx: &Ctx,
) -> Result<EndReason> {
    if let Err(e) = player.load(item, server, Duration::ZERO) {
        // Before it refuses a file, it looks at it.
        if e.kind() == ErrorKind::Unsupported && !server.asked() {
            let blocked = format!("{} cannot reach this computer", player.name());
            return Err(Error::unsupported(blocked)
                .with_code("blocked")
                .with_source(e));
        }
        return Err(e);
    }
    let mut last: Option<Playback> = None;
    let mut over = false;
    while !ctx.stop.requested() {
        let loaded = match over {
            true => player.load(item, server, Duration::ZERO),
            false => Ok(()),
        };
        let news = loaded
            .and_then(|()| opts.remote.carry_out(player))
            .and_then(|()| player.status(POLL));
        let mut now = match news {
            Ok(playback) => playback,
            Err(e) if is_loss(&e) && !opts.reconnect.is_zero() => {
                reconnect(player, e, opts.reconnect, ctx)?;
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
            state => over = state == PlayState::Ended,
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
    use crate::media::item::Contents;
    use crate::net::http::{Conn, Headers, Request, Version};
    use crate::net::serve::{Body, Resource};
    use crate::net::target::Wanted;
    use crate::storage::Storage;
    use std::io::Read;
    use std::net::TcpStream;

    const LENGTH: Duration = Duration::from_secs(60);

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
        /// Attempts to connect that fail after a loss.
        unreachable: u32,
        log: Arc<Mutex<Vec<String>>>,
    }

    struct Fake {
        receiver: Receiver,
        looks: u32,
        script: Script,
    }

    impl Fake {
        fn log(&self, what: impl Into<String>) {
            self.receiver.log.lock().unwrap().push(what.into());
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
            assert_eq!(fetch(&url), b"film");
            self.log(format!("load {}", at.as_secs()));
            (self.receiver.state, self.receiver.position) = (PlayState::Playing, at);
            Ok(())
        }

        fn set_playing(&mut self, on: bool) -> Result<()> {
            self.log(if on { "play" } else { "pause" });
            self.receiver.state = match on {
                true => PlayState::Playing,
                false => PlayState::Paused,
            };
            Ok(())
        }

        fn seek(&mut self, to: Duration) -> Result<()> {
            self.log(format!("seek {}", to.as_secs()));
            if to > LENGTH {
                return Err(Error::protocol("no such place"));
            }
            self.receiver.position = to;
            Ok(())
        }

        fn status(&mut self, _: Duration) -> Result<Playback> {
            self.looks += 1;
            (self.script)(self.looks, &mut self.receiver)?;
            let r = &mut self.receiver;
            if r.state == PlayState::Playing {
                r.position += secs(1);
                if r.position >= LENGTH {
                    r.state = PlayState::Ended;
                }
            }
            Ok(Playback {
                state: r.state,
                position: r.position,
                duration: None,
                seekable: true,
            })
        }

        fn reconnect(&mut self) -> Result<()> {
            if self.receiver.unreachable > 0 {
                self.receiver.unreachable -= 1;
                return Err(Error::timeout("still gone"));
            }
            self.log("reconnect");
            Ok(())
        }

        fn stop(&mut self) -> Result<()> {
            self.log("stop");
            Ok(())
        }
    }

    /// The contents of a file as a [`Body`].
    struct Film;

    impl Body for Film {
        fn size(&self) -> Option<u64> {
            Some(4)
        }

        fn open(&self, from: u64) -> Result<Box<dyn Read + Send>> {
            Ok(Box::new(&b"film"[from as usize..]))
        }
    }

    fn film() -> Item {
        Item {
            title: "A film".into(),
            contents: Contents {
                mime: "video/mp4".into(),
                duration: Some(LENGTH),
                ..Contents::default()
            },
            file: Arc::new(Film),
            #[cfg(feature = "ffmpeg")]
            converter: None,
        }
    }

    fn options() -> FileOptions {
        FileOptions {
            to: vec![Wanted::Name("127.0.0.1".into())],
            reconnect: secs(20),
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
        let log = Arc::<Mutex<Vec<String>>>::default();
        let fake = Mutex::new(Some(Fake {
            receiver: Receiver {
                state: PlayState::Buffering,
                position: Duration::ZERO,
                unreachable: 0,
                log: log.clone(),
            },
            looks: 0,
            script: Box::new(script),
        }));
        let connect = |_: &Target| Ok(Box::new(fake.lock().unwrap().take().unwrap()) as _);
        let (result, events) = play_on(opts, ctx, &connect);
        let log = std::mem::take(&mut *log.lock().unwrap());
        Played {
            result,
            log,
            events,
        }
    }

    fn play_on(
        opts: &FileOptions,
        mut ctx: Ctx,
        connect: &dyn Fn(&Target) -> Result<Box<dyn Player>>,
    ) -> (Result<()>, Vec<Event>) {
        let events = Arc::<Mutex<Vec<Event>>>::default();
        let sent = events.clone();
        ctx.events = Events::to(move |e| sent.lock().unwrap().push(e));
        let result = play_item_with(&film(), opts, connect, &ctx);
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

    /// Fails to load the file, after something happened.
    struct Refuses<F>(F);

    impl<F: FnMut(&Item, &MediaServer) -> Error + Send> Player for Refuses<F> {
        fn name(&self) -> &str {
            "Fake TV"
        }
        fn load(&mut self, item: &Item, server: &MediaServer, _: Duration) -> Result<()> {
            Err(self.0(item, server))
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

    #[test]
    fn a_refused_file_is_told_from_a_blocked_connection() {
        let refused = || Error::unsupported("no player for it");
        let plays = |fetches: bool| {
            let connect = |_: &Target| {
                let refuse = move |item: &Item, server: &MediaServer| {
                    let resource = Resource {
                        body: item.file.clone(),
                        headers: Headers::new(),
                    };
                    let url = server.add(resource, "mp4").unwrap();
                    if fetches {
                        fetch(&url);
                    }
                    refused()
                };
                Ok(Box::new(Refuses(refuse)) as _)
            };
            let (result, _) = play_on(&options(), ctx(), &connect);
            let e = result.unwrap_err();
            assert_eq!(e.kind(), ErrorKind::Unsupported);
            e.code()
        };
        assert_eq!(plays(true), None);
        assert_eq!(plays(false), Some("blocked"));
    }

    #[test]
    fn a_stop_while_it_loads_is_no_error() {
        let ctx = ctx();
        let stop = ctx.stop.clone();
        let connect = move |_: &Target| {
            let stop = stop.clone();
            let refuse = move |_: &Item, _: &MediaServer| {
                stop.request();
                Error::closed("stopped")
            };
            Ok(Box::new(Refuses(refuse)) as _)
        };
        let (result, events) = play_on(&options(), ctx, &connect);
        result.unwrap();
        let Some(Event::End(end)) = events.last() else {
            panic!("{events:?}");
        };
        assert_eq!(end.reason, EndReason::Stopped);
    }

    #[test]
    fn a_receiver_that_does_not_connect_is_named() {
        let connect = |_: &Target| Err(Error::closed("no answer"));
        let (result, events) = play_on(&options(), ctx(), &connect);
        assert_eq!(result.unwrap_err().device(), Some("127.0.0.1:7000"));
        let failed =
            |e: &Event| matches!(e, Event::Receiver(r) if r.state == ReceiverState::Failed);
        assert!(events.iter().any(failed), "{events:?}");
    }
}
