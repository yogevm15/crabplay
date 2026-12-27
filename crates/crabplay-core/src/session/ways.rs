//! How to send something to a receiver: with which protocol, and whether it
//! gets the file itself or a picture that is made here. This is the only
//! place that calls the protocols by name.
//!
//! Many receivers speak several, and what is announced does not always work:
//! AirPlay may be switched off, or a firewall in between. So a session tries
//! one [`Way`] after the other until one works, and only fails, with an error
//! that the user sees, when none does.

use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::ctx::Ctx;
use crate::error::{Error, ErrorKind, Result};
use crate::net::discover::{stored_pairings, DeviceInfo};
use crate::net::receiver::{Kind, Receiver};
use crate::net::target::{protocol_at, Place, Target};
use crate::storage::{Memory, Storage};
use crate::types::{Player, Protocol, Sink, Wish};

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

/// How long the way that worked instead of a better one is tried first.
const REMEMBERED: Duration = Duration::from_secs(24 * 3600);

/// The key in the [`Memory`] for the way that worked and when, in seconds
/// since 1970: `cast mirrors 1798329600`.
fn worked_key(kind: Kind) -> &'static str {
    match kind {
        Kind::Screen => "worked.screen",
        Kind::Video => "worked.video",
        Kind::Audio => "worked.audio",
    }
}

fn since_1970() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

/// A receiver to connect, and every way to do that.
#[derive(Debug)]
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
                if let Some(worked) = worked(&memory, receiver, kind) {
                    ways.sort_by_key(|way| way.to_string() != worked);
                }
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

    /// Leaves out the other ways.
    pub fn only(&mut self, how: How) {
        self.ways.retain(|way| way.how == how);
    }

    /// Runs `open` with one way after the other until it succeeds. If none
    /// works, the error is that of the first one, which the user expects.
    pub fn connect<T>(&self, open: impl Fn(&Target, How) -> Result<T>, ctx: &Ctx) -> Result<T> {
        let name = self.label();
        let mut first = None;
        let mut remember = false;
        let mut cut_off = false;
        for (i, way) in self.ways.iter().enumerate() {
            // A renderer fetches the picture from here as it does the file.
            if cut_off && way.protocol == Protocol::Dlna {
                continue;
            }
            let target = self.place.target(way.protocol);
            let e = match target.and_then(|target| open(&target, way.how)) {
                Ok(opened) => {
                    if remember {
                        self.remember(*way, &ctx.storage);
                    }
                    return Ok(opened);
                }
                Err(e) => e,
            };
            if ctx.stop.requested() || !another_may_work(&e) {
                return Err(e);
            }
            if let Some(next) = self.ways.get(i + 1) {
                info!("{name}: {way} does not work ({e}); trying {next}");
            }
            // Another file may do better, but a connection that fails takes
            // its time every time.
            let blocked = e.code() == Some("blocked");
            remember |= e.kind() != ErrorKind::Unsupported || blocked;
            cut_off |= blocked && way.protocol == Protocol::Dlna;
            first.get_or_insert(e);
        }
        Err(first.unwrap_or_else(|| Error::unsupported(format!("{name} cannot play this"))))
    }

    /// Has the next sessions begin with `way`.
    fn remember(&self, way: Way, storage: &Storage) {
        let (Place::Asked(receiver) | Place::Found(receiver)) = &self.place else {
            return;
        };
        let value = format!("{way} {}", since_1970().as_secs());
        let saved = Memory::set(
            storage,
            &receiver.ids(),
            worked_key(self.kind),
            Some(&value),
        );
        if let Err(e) = saved {
            debug!("{}: {e}", self.label());
        }
    }
}

/// The way that worked lately where a better one did not.
fn worked(memory: &Memory, receiver: &Receiver, kind: Kind) -> Option<String> {
    let value = memory.get(&receiver.ids(), worked_key(kind))?;
    let (way, at) = value.rsplit_once(' ')?;
    let age = since_1970().checked_sub(Duration::from_secs(at.parse().ok()?))?;
    (age < REMEMBERED).then(|| way.to_owned())
}

/// Whether the receiver may take it in another way after `e`. Not when
/// somebody has a say in it: a PIN is wanted (the picture is better with
/// AirPlay and a PIN than seconds late without), or somebody said no at the
/// receiver, or started something else there. And not when it is this computer that cannot go on. A receiver
/// that answers 403 or 404 only does not do it this way.
fn another_may_work(e: &Error) -> bool {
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
    use std::cell::RefCell;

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
    fn what_worked_comes_first_the_next_time() {
        let ctx = Ctx::new(Storage::memory());
        let only_cast_answers = |way: &str| match way {
            "cast mirrors" => Ok(()),
            _ => Err(Error::timeout("no answer")),
        };
        let first = |kind| connect(&contact(kind, &ctx), &ctx, |_| Ok(())).0;
        let screen = contact(Kind::Screen, &ctx);
        assert!(connect(&screen, &ctx, only_cast_answers).1.is_none());
        assert_eq!(first(Kind::Screen), ["cast mirrors"]);
        assert_eq!(first(Kind::Video), ["cast plays"]);

        // For a day.
        let value = |age: u64| format!("dlna mirrors {}", since_1970().as_secs() - age);
        for (age, way) in [(3600, "dlna mirrors"), (25 * 3600, "airplay mirrors")] {
            let value = value(age);
            let key = worked_key(Kind::Screen);
            Memory::set(&ctx.storage, &tv().ids(), key, Some(&value)).unwrap();
            assert_eq!(first(Kind::Screen), [way]);
        }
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
