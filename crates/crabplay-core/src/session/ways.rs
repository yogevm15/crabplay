//! How to send something to a receiver: with which protocol, and whether it
//! gets the file itself or a picture that is made here. This is the only
//! place that calls the protocols by name.
//!
//! Many receivers speak several, and what is announced does not always work:
//! AirPlay may be switched off, or a firewall in between. So a session tries
//! one [`Way`] after the other until one works, and only fails, with an error
//! that the user sees, when none does.

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use super::rejoin::is_loss;
use crate::ctx::Ctx;
use crate::error::{Error, ErrorKind, Result};
use crate::net::discover::{stored_pairings, DeviceInfo};
use crate::net::receiver::{Kind, Receiver};
use crate::net::target::{self, protocol_at, Place, Target, UNREACHABLE};
use crate::storage::{Memory, Storage};
use crate::types::{Player, Protocol, Sink, Wish};
use crate::util::time::since_1970;

/// Connects a receiver that a picture is sent to.
pub fn connect(t: &Target, wish: &Wish, ctx: &Ctx) -> Result<Box<dyn Sink>> {
    match t.protocol {
        Protocol::AirPlay => crate::airplay::sink::connect_mirror(t, &wish.into(), &ctx.storage),
        Protocol::Cast => crate::cast::connect(t, wish, ctx),
        Protocol::Dlna => crate::dlna::connect(t, wish, ctx),
        Protocol::Miracast => crate::miracast::connect(t, wish, ctx),
    }
}

/// Connects a receiver that plays files by itself.
pub fn connect_player(t: &Target, ctx: &Ctx) -> Result<Box<dyn Player>> {
    match t.protocol {
        Protocol::AirPlay => Err(Error::unsupported(
            "files are only mirrored to AirPlay receivers",
        )),
        Protocol::Cast => crate::cast::connect_player(t, ctx),
        Protocol::Dlna => crate::dlna::connect_player(t, ctx),
        Protocol::Miracast => Err(Error::unsupported(
            "files are only mirrored to Miracast receivers",
        )),
    }
}

/// Whether [`connect`] would work, as far as that can be told quickly.
#[cfg(all(target_os = "linux", feature = "portal"))]
pub fn check(t: &Target, ctx: &Ctx) -> Result<()> {
    use crate::airplay::{credentials::Store, pair};
    match t.protocol {
        Protocol::AirPlay => pair::check(t, &mut Store::open(&ctx.storage)?),
        Protocol::Cast => crate::cast::check(t, ctx),
        Protocol::Dlna => crate::dlna::check(t, ctx),
        Protocol::Miracast => crate::miracast::check(t, ctx),
    }
}

/// What a receiver gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum How {
    /// The file, which it plays by itself: in its own quality, and it can be
    /// paused.
    Plays,
    /// A picture that is encoded here.
    Mirrors,
}

/// One way to send something to a receiver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Way {
    pub protocol: Protocol,
    pub how: How,
}

const AIRPLAY: Way = Way {
    protocol: Protocol::AirPlay,
    how: How::Mirrors,
};

/// Whether receivers with `protocol` play files by themselves.
fn plays(protocol: &Protocol) -> bool {
    matches!(protocol, Protocol::Cast | Protocol::Dlna)
}

/// The ways to send `kind` with `protocol`, whatever the receiver says about
/// itself.
fn ways_with(protocol: Protocol, kind: Kind) -> Vec<Way> {
    let file = kind != Kind::Screen && plays(&protocol);
    let hows = file.then_some(How::Plays).into_iter().chain([How::Mirrors]);
    hows.map(|how| Way { protocol, how }).collect()
}

/// For the log and the [`Memory`].
impl fmt::Display for Way {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let how = match self.how {
            How::Plays => "plays",
            How::Mirrors => "mirrors",
        };
        write!(f, "{} {how}", self.protocol.as_str())
    }
}

/// Every way to send `kind` to `receiver`, the best first. `paired`: with
/// AirPlay; `chosen`: the only protocol the user wants, if it can do that.
fn ways(receiver: &Receiver, kind: Kind, paired: bool, chosen: Option<Protocol>) -> Vec<Way> {
    let by = |how| move |protocol| Way { protocol, how };
    let mut protocols = receiver.protocols(kind, paired);
    let mut ways: Vec<Way> = Vec::new();
    if kind != Kind::Screen {
        ways.extend(protocols.into_iter().filter(plays).map(by(How::Plays)));
        // Mirrored music has a picture, which a speaker does not take. What
        // could have played the file comes last: something is wrong with it.
        protocols = receiver.protocols(Kind::Video, paired);
        protocols.sort_by_key(plays);
    }
    ways.extend(protocols.into_iter().map(by(How::Mirrors)));
    if chosen.is_some_and(|p| ways.iter().any(|w| w.protocol == p)) {
        ways.retain(|w| Some(w.protocol) == chosen);
    }
    // Not every AirPlay receiver says that it mirrors.
    if ways.is_empty() && receiver.airplay.is_some() {
        ways.push(AIRPLAY);
    }
    ways
}

/// How long a way that failed for good is tried last.
const REMEMBERED: Duration = Duration::from_secs(24 * 3600);

/// The key in the [`Memory`] for the ways that failed, each with when that was,
/// in seconds since 1970: `cast plays 1798329600,dlna plays 1798329600`.
fn failed_key(kind: Kind) -> &'static str {
    match kind {
        Kind::Screen => "failed.screen",
        Kind::Video => "failed.video",
        Kind::Audio => "failed.audio",
    }
}

/// A receiver to connect, and every way to do that.
#[derive(Debug, Clone)]
pub struct Contact {
    place: Place,
    kind: Kind,
    /// The one to try first comes first.
    ways: Vec<Way>,
}

impl Contact {
    /// The ways to send `kind` to the receiver at `place`, by what is known
    /// about it in `storage`, or only those with `protocol`.
    pub fn new(place: Place, kind: Kind, protocol: Option<Protocol>, storage: &Storage) -> Contact {
        let ways = match (&place, protocol) {
            (_, Some(protocol)) => ways_with(protocol, kind),
            (Place::Address(addr), None) => ways_with(protocol_at(addr), kind),
            (Place::Asked(receiver) | Place::Found(receiver), None) => {
                let memory = Memory::load(storage);
                let pairings = stored_pairings(storage);
                let info = DeviceInfo::new((**receiver).clone(), pairings.as_ref(), &memory);
                let paired = info.paired() == Some(true);
                let mut ways = ways(receiver, kind, paired, info.chosen());
                let failed = failed(&memory, receiver, kind);
                ways.sort_by_key(|way| {
                    // Seconds late, the screen is only for when nothing else
                    // works right now.
                    let late = kind == Kind::Screen && way.protocol == Protocol::Dlna;
                    (late, failed.contains_key(&way.to_string()))
                });
                ways
            }
        };
        Contact { place, kind, ways }
    }

    pub fn label(&self) -> String {
        self.place.label()
    }

    /// Whether it may play a file by itself.
    pub fn plays(&self) -> bool {
        self.ways.iter().any(|way| way.how == How::Plays)
    }

    /// Tries the ways that come before the first one with `protocol` last: that
    /// one works, and they do not right now.
    #[cfg(all(target_os = "linux", feature = "portal"))]
    pub fn begin_with(&mut self, protocol: Protocol) {
        let works = self.ways.iter().position(|w| w.protocol == protocol);
        self.ways.rotate_left(works.unwrap_or(0));
    }

    /// Whether there is any way to connect it.
    pub fn is_possible(&self) -> bool {
        !self.ways.is_empty()
    }

    /// Leaves out the other ways.
    pub fn only(&mut self, how: How) {
        self.ways.retain(|way| way.how == how);
    }

    /// The ways that are left after the picture was sent with `protocol`, for
    /// when that turns out not to work.
    pub fn after(&self, protocol: Protocol) -> Contact {
        let how = How::Mirrors;
        let tried = self.ways.iter().position(|w| *w == Way { protocol, how });
        Contact {
            ways: self.ways[tried.map_or(0, |at| at + 1)..].to_vec(),
            ..self.clone()
        }
    }

    /// Runs `open` with one way after the other until it succeeds. If none
    /// works, the error is that of the first one, which the user expects. A
    /// receiver that cannot be reached is looked up again, once, as it may have
    /// a new address.
    pub fn connect<T>(&self, open: impl Fn(&Target, How) -> Result<T>, ctx: &Ctx) -> Result<T> {
        self.connect_with(open, target::find_again, ctx)
    }

    fn connect_with<T>(
        &self,
        open: impl Fn(&Target, How) -> Result<T>,
        find_again: impl Fn(&Receiver, Protocol) -> Result<Receiver>,
        ctx: &Ctx,
    ) -> Result<T> {
        let name = self.label();
        let mut place = self.place.clone();
        let mut looked_up = false;
        // An address at which nobody is, and protocols that lead nowhere.
        let (mut empty, mut useless) = (None, Vec::new());
        let (mut first, mut blocked) = (None, Vec::new());
        for way in &self.ways {
            let target = match place.target(way.protocol) {
                Ok(target) => target,
                Err(e) => {
                    first.get_or_insert(e);
                    continue;
                }
            };
            if useless.contains(&way.protocol) || empty == Some(target.addr.ip()) {
                continue;
            }
            let attempt = |target: &Target| target::on_any_port(target, |t| open(t, way.how));
            let mut result = attempt(&target);
            if let (Err(e), Place::Found(known), false) = (&result, &place, looked_up) {
                if e.code() == Some(UNREACHABLE) && !ctx.stop.requested() {
                    looked_up = true;
                    match find_again(known, way.protocol) {
                        Ok(now) => {
                            place = Place::Found(Box::new(now));
                            let now = place.target(way.protocol)?;
                            if now.addr != target.addr {
                                info!("{name} moved to {}", now.addr);
                                result = attempt(&now);
                            }
                        }
                        Err(gone) => {
                            debug!("{gone}");
                            empty = target::is_silence(e).then_some(target.addr.ip());
                        }
                    }
                }
            }
            let e = match result {
                Ok(opened) => {
                    self.put_last(&blocked, &ctx.storage);
                    return Ok(opened);
                }
                Err(e) => e,
            };
            if ctx.stop.requested() || !another_may_work(&e) {
                return Err(e);
            }
            info!("{name}: {way} does not work: {e}");
            let is_blocked = e.code() == Some("blocked");
            if is_blocked {
                blocked.push(*way);
            }
            // A renderer fetches the picture from here as it does the file.
            if e.code() == Some(UNREACHABLE) || is_blocked && way.protocol == Protocol::Dlna {
                useless.push(way.protocol);
            }
            first.get_or_insert(e);
        }
        Err(first.unwrap_or_else(|| Error::unsupported(format!("{name} cannot play this"))))
    }

    /// The picture was `refused` by `protocol`, which connects: the next sessions
    /// try that last. Not if the receiver may only have been lost.
    pub fn refused(&self, protocol: Protocol, refused: &Error, storage: &Storage) {
        let how = How::Mirrors;
        let way = Way { protocol, how };
        info!("{}: {way} does not work: {refused}", self.label());
        if !is_loss(refused) || refused.code() == Some("record-closed") {
            self.put_last(&[way], storage);
        }
    }

    /// Has the next sessions try these ways last. Only for what will be there
    /// again: a receiver that did not answer may do so the next time, and
    /// another file may do better.
    fn put_last(&self, ways: &[Way], storage: &Storage) {
        let (Place::Asked(receiver) | Place::Found(receiver)) = &self.place else {
            return;
        };
        if ways.is_empty() {
            return;
        }
        let mut all = failed(&Memory::load(storage), receiver, self.kind);
        let now = since_1970().as_secs();
        all.extend(ways.iter().map(|way| (way.to_string(), now)));
        let all: Vec<_> = all.iter().map(|(way, at)| format!("{way} {at}")).collect();
        let (key, value) = (failed_key(self.kind), all.join(","));
        if let Err(e) = Memory::set(storage, &receiver.ids(), key, Some(&value)) {
            debug!("{}: {e}", self.label());
        }
    }
}

/// The ways that failed lately, and when.
fn failed(memory: &Memory, receiver: &Receiver, kind: Kind) -> BTreeMap<String, u64> {
    let value = memory.get(&receiver.ids(), failed_key(kind));
    let lately = |entry: &str| {
        let (way, at) = entry.rsplit_once(' ')?;
        let at = at.parse().ok()?;
        let age = since_1970().checked_sub(Duration::from_secs(at))?;
        (age < REMEMBERED).then(|| (way.to_owned(), at))
    };
    let entries = value.unwrap_or_default().split(',');
    entries.filter_map(lately).collect()
}

/// Whether the receiver may take it in another way after `e`. Not when
/// somebody has a say in it: a PIN is wanted (the picture is better with
/// AirPlay and a PIN than seconds late without), or somebody said no at the
/// receiver, or started something else there. And not when it is this computer that cannot go on. A receiver
/// that answers 403 or 404 only does not do it this way.
pub fn another_may_work(e: &Error) -> bool {
    let decided = matches!(
        e.code(),
        Some(
            "stopped"
                | "refused"
                | "taken"
                | "pairing-required"
                | "pairing-rejected"
                | "pin-missing"
        )
    );
    let ours = matches!(e.kind(), ErrorKind::Process | ErrorKind::Usage);
    !decided && !ours
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::device::tests::lan_devices;
    use crate::net::discover::CHOSEN;
    use crate::net::http::{Response, Version};
    use crate::net::receiver::tests::{cast, display, dlna};
    use std::cell::{Cell, RefCell};
    use std::io;

    /// A TV that speaks all but Miracast; it wants no PIN.
    fn tv() -> Receiver {
        let mut airplay = lan_devices().remove(0);
        let service = airplay.airplay.as_mut().unwrap();
        (service.txt.features, service.txt.flags) = (Some(1 << 7), None);
        Receiver {
            airplay: Some(airplay),
            cast: Some(cast("TV", "10.0.0.5")),
            dlna: Some(dlna("TV", "10.0.0.5")),
            miracast: None,
        }
    }

    fn names(ways: &[Way]) -> Vec<String> {
        ways.iter().map(Way::to_string).collect()
    }

    /// Every way to send something to a TV that speaks everything.
    #[test]
    fn the_order_of_the_ways() {
        use Kind::{Audio, Screen, Video};
        use Protocol::{AirPlay, Cast, Dlna, Miracast};
        let screen = "airplay mirrors, cast mirrors, miracast mirrors, dlna mirrors";
        let pin = "cast mirrors, airplay mirrors, miracast mirrors, dlna mirrors";
        let file = "cast plays, dlna plays, airplay mirrors, miracast mirrors, \
                    cast mirrors, dlna mirrors";
        // By what the user chose for the TV, and what the program asks for.
        for (kind, wants_pin, chosen, asked, expected) in [
            (Screen, false, None, None, screen),
            (Screen, true, None, None, pin),
            (Video, false, None, None, file),
            (Audio, true, None, None, file),
            (Screen, false, Some(Miracast), None, "miracast mirrors"),
            (Video, false, Some(Cast), None, "cast plays, cast mirrors"),
            (Video, false, None, Some(Dlna), "dlna plays, dlna mirrors"),
            (Video, false, None, Some(AirPlay), "airplay mirrors"),
            (Screen, false, Some(Cast), Some(Dlna), "dlna mirrors"),
        ] {
            let mut tv = tv();
            tv.miracast = Some(display("TV", "10.0.0.5"));
            let service = tv.airplay.as_mut().unwrap().airplay.as_mut().unwrap();
            service.txt.flags = wants_pin.then_some(0x200);
            let storage = Storage::memory();
            let name = chosen.map(Protocol::as_str);
            Memory::set(&storage, &tv.ids(), CHOSEN, name).unwrap();
            let contact = Contact::new(Place::Found(Box::new(tv)), kind, asked, &storage);
            assert_eq!(names(&contact.ways).join(", "), expected);
        }
    }

    #[test]
    fn files_play_before_they_are_mirrored() {
        let choose = |receiver: &Receiver, kind, chosen| names(&ways(receiver, kind, true, chosen));
        let tv = tv();
        let screen = ["airplay mirrors", "cast mirrors", "dlna mirrors"];
        assert_eq!(choose(&tv, Kind::Screen, None), screen);
        let file = [
            "cast plays",
            "dlna plays",
            "airplay mirrors",
            "cast mirrors",
            "dlna mirrors",
        ];
        assert_eq!(choose(&tv, Kind::Video, None), file);
        assert_eq!(choose(&tv, Kind::Audio, None), file);

        // By hand; but it has no Miracast (any more).
        let chosen = choose(&tv, Kind::Video, Some(Protocol::Dlna));
        assert_eq!(chosen, ["dlna plays", "dlna mirrors"]);
        assert_eq!(choose(&tv, Kind::Screen, Some(Protocol::Miracast)), screen);

        // A speaker takes the music, but not with a picture.
        let mut speaker = cast("Speaker", "10.0.0.6");
        speaker.video = false;
        let speaker = Receiver {
            cast: Some(speaker),
            ..Receiver::default()
        };
        assert_eq!(choose(&speaker, Kind::Audio, None), ["cast plays"]);
        assert!(ways(&speaker, Kind::Screen, true, None).is_empty());

        // An AirPlay receiver that says little about itself.
        let mut quiet = Receiver {
            cast: None,
            dlna: None,
            ..tv.clone()
        };
        let service = quiet.airplay.as_mut().unwrap().airplay.as_mut().unwrap();
        service.txt = Default::default();
        assert_eq!(choose(&quiet, Kind::Video, None), ["airplay mirrors"]);
    }

    /// An address has a protocol, too.
    #[test]
    fn the_port_says_what_listens_there() {
        let ways = |address: &str, kind| {
            let place = Place::Address(address.parse().unwrap());
            names(&Contact::new(place, kind, None, &Storage::memory()).ways)
        };
        let file = ["cast plays", "cast mirrors"];
        assert_eq!(ways("10.0.0.5:8009", Kind::Video), file);
        assert_eq!(ways("10.0.0.5:8009", Kind::Screen), ["cast mirrors"]);
        assert_eq!(ways("10.0.0.5:7250", Kind::Video), ["miracast mirrors"]);
        assert_eq!(ways("10.0.0.5:7000", Kind::Video), ["airplay mirrors"]);
    }

    /// Connects `contact` where `outcome` says how each way ends; returns the
    /// ways tried, and the error.
    fn connect(
        contact: &Contact,
        ctx: &Ctx,
        outcome: impl Fn(&str) -> Result<()>,
    ) -> (Vec<String>, Option<Error>) {
        let tried = RefCell::new(Vec::new());
        let open = |target: &Target, how| {
            let protocol = target.protocol;
            let way = Way { protocol, how }.to_string();
            tried.borrow_mut().push(way.clone());
            outcome(&way)
        };
        let e = contact.connect(open, ctx).err();
        (tried.into_inner(), e)
    }

    fn contact(kind: Kind, ctx: &Ctx) -> Contact {
        Contact::new(Place::Found(Box::new(tv())), kind, None, &ctx.storage)
    }

    #[test]
    fn one_way_after_the_other_until_one_works() {
        let ctx = Ctx::new(Storage::memory());
        let screen = contact(Kind::Screen, &ctx);
        let gone = |way: &str| Err(Error::timeout(way.to_owned()));
        let (tried, e) = connect(&screen, &ctx, gone);
        assert_eq!(tried, ["airplay mirrors", "cast mirrors", "dlna mirrors"]);
        assert_eq!(e.unwrap().message(), "airplay mirrors");

        // The receiver does not let everybody in, or does not know a request.
        for (status, kind) in [(403, ErrorKind::Auth), (404, ErrorKind::NotFound)] {
            let answer = Response::new(Version::Http11, status, "");
            let e = answer.error_for_status("SETUP").unwrap_err();
            assert_eq!(e.kind(), kind);
            let (tried, got) = connect(&screen, &ctx, |_| Err(e.clone_lossy()));
            assert_eq!(tried, ["airplay mirrors", "cast mirrors", "dlna mirrors"]);
            assert_eq!(got.unwrap().kind(), kind);
        }

        // Somebody has to decide: the user types a PIN, or was refused. Or
        // somebody has: the receiver does something else.
        for e in [
            Error::auth("a PIN").with_code("pairing-required"),
            Error::auth("not that one").with_code("pairing-rejected"),
            Error::closed("no").with_code("refused"),
            Error::closed("something else runs").with_code("taken"),
            Error::process("no ffmpeg"),
        ] {
            let decided = |_: &str| Err(e.clone_lossy());
            let (tried, got) = connect(&screen, &ctx, decided);
            assert_eq!(tried, ["airplay mirrors"]);
            assert_eq!(got.unwrap().kind(), e.kind());
        }

        // Or stops it.
        let (tried, _) = connect(&screen, &ctx, |way| {
            ctx.stop.request();
            gone(way)
        });
        assert_eq!(tried.len(), 1);
    }

    #[test]
    fn what_was_blocked_comes_last_the_next_time() {
        let ctx = Ctx::new(Storage::memory());
        let only_answers = |answers: &'static str, code: Option<&'static str>| {
            move |way: &str| match (way, code) {
                (way, _) if way == answers => Ok(()),
                (_, Some(code)) => Err(Error::timeout("no answer").with_code(code)),
                (_, None) => Err(Error::timeout("no answer")),
            }
        };
        let order = |kind| names(&contact(kind, &ctx).ways);
        let usual = ["airplay mirrors", "cast mirrors", "dlna mirrors"];

        // A TV that is still starting speaks AirPlay in a moment.
        for code in [None, Some(UNREACHABLE)] {
            let screen = contact(Kind::Screen, &ctx);
            let (tried, e) = connect(&screen, &ctx, only_answers("dlna mirrors", code));
            assert_eq!((tried.len(), e.is_none()), (3, true));
            assert_eq!(order(Kind::Screen), usual);
        }

        let screen = contact(Kind::Screen, &ctx);
        let (_, e) = connect(&screen, &ctx, only_answers("cast mirrors", Some("blocked")));
        assert!(e.is_none());
        let expected = ["cast mirrors", "airplay mirrors", "dlna mirrors"];
        assert_eq!(order(Kind::Screen), expected);
        assert_eq!(order(Kind::Video)[0], "cast plays");

        // For a day. The screen comes too late by DLNA to prefer that.
        let ids = tv().ids();
        for (hours, first) in [(1, "dlna mirrors"), (25, "cast plays")] {
            let at = since_1970().as_secs() - hours * 3600;
            let value = format!("airplay mirrors {at},cast mirrors {at}");
            let key = failed_key(Kind::Screen);
            Memory::set(&ctx.storage, &ids, key, Some(&value)).unwrap();
            assert_eq!(order(Kind::Screen), usual);
            let key = failed_key(Kind::Video);
            let value = format!("cast plays {at},dlna plays {at},{value}");
            Memory::set(&ctx.storage, &ids, key, Some(&value)).unwrap();
            assert_eq!(order(Kind::Video)[0], first);
        }
    }

    /// Connects a TV of which `found` is what the network says when it is
    /// looked up again, and that nobody answers at 10.0.0.5. Returns the ways
    /// tried, each with the address, and how often it was looked up.
    fn reach(refuses: bool, found: Option<&str>) -> (Vec<String>, usize) {
        let ctx = Ctx::new(Storage::memory());
        let (tried, looked_up) = (RefCell::new(Vec::new()), Cell::new(0));
        let open = |target: &Target, how| {
            let protocol = target.protocol;
            let ip = target.addr.ip().to_string();
            let way = Way { protocol, how };
            tried.borrow_mut().push(format!("{way} {ip}"));
            let kind = match refuses {
                true => io::ErrorKind::ConnectionRefused,
                false => io::ErrorKind::TimedOut,
            };
            match &*ip {
                "10.0.0.5" => Err(Error::io("connect", kind.into()).with_code(UNREACHABLE)),
                _ => Ok(()),
            }
        };
        let find_again = |known: &Receiver, _| {
            looked_up.set(looked_up.get() + 1);
            let mut now = known.clone();
            let ip = found.ok_or_else(|| Error::not_found("it is gone"))?;
            now.cast = Some(cast("TV", ip));
            now.dlna = Some(dlna("TV", ip));
            Ok(now)
        };
        let mut tv = tv();
        tv.airplay = None;
        let place = Place::Found(Box::new(tv));
        let tv = Contact::new(place, Kind::Video, None, &ctx.storage);
        let connected = tv.connect_with(open, find_again, &ctx);
        assert_eq!(connected.is_ok(), found.is_some_and(|ip| ip != "10.0.0.5"));
        (tried.into_inner(), looked_up.get())
    }

    /// Whoever waits for a TV that is off does not wait for each way.
    #[test]
    fn a_receiver_that_is_off_is_tried_and_looked_up_once() {
        let (tried, looked_up) = reach(false, None);
        assert_eq!(
            (&*tried, looked_up),
            (&["cast plays 10.0.0.5".into()][..], 1)
        );
        // It is there, but only that program is not.
        let each = ["cast plays 10.0.0.5", "dlna plays 10.0.0.5"].map(str::to_owned);
        for (refuses, found) in [
            (true, None),
            (true, Some("10.0.0.5")),
            (false, Some("10.0.0.5")),
        ] {
            assert_eq!(reach(refuses, found), (each.to_vec(), 1));
        }
        let moved = ["cast plays 10.0.0.5", "cast plays 10.0.0.6"].map(str::to_owned);
        assert_eq!(reach(false, Some("10.0.0.6")), (moved.to_vec(), 1));
    }

    #[test]
    fn a_refused_file_says_nothing_about_the_next() {
        let ctx = Ctx::new(Storage::memory());
        let refused = |code: Option<&'static str>| {
            let outcome = move |way: &str| {
                let e = Error::unsupported("no");
                match way {
                    "airplay mirrors" => Ok(()),
                    _ => Err(match code {
                        Some(code) => e.with_code(code),
                        None => e,
                    }),
                }
            };
            connect(&contact(Kind::Video, &ctx), &ctx, outcome).0
        };
        for _ in 0..2 {
            assert_eq!(
                refused(None),
                ["cast plays", "dlna plays", "airplay mirrors"]
            );
        }
        // But a firewall will be there again.
        assert_eq!(refused(Some("blocked")).len(), 3);
        assert_eq!(refused(None), ["airplay mirrors"]);
    }

    /// The user can open the firewall: nothing else may seem to work first.
    #[test]
    fn a_firewall_blocks_the_picture_like_the_file() {
        let ctx = Ctx::new(Storage::memory());
        let renderer = Receiver {
            dlna: Some(dlna("TV", "10.0.0.5")),
            ..Receiver::default()
        };
        let place = Place::Found(Box::new(renderer));
        let contact = Contact::new(place, Kind::Video, None, &ctx.storage);
        let (tried, e) = connect(&contact, &ctx, |way| match way {
            "dlna plays" => Err(Error::unsupported("no request").with_code("blocked")),
            _ => Ok(()),
        });
        assert_eq!(tried, ["dlna plays"]);
        assert_eq!(e.unwrap().code(), Some("blocked"));
    }
}
