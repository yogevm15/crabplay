//! A TV or a speaker as the window shows it: what it takes, how it is reached,
//! and what to know before it is chosen.

use crabplay_core::{Device, Kind, Need, Options, Protocol};

use crate::settings::Added;
use crate::text::{t, with};

#[derive(Debug, Clone, PartialEq)]
pub struct Receiver {
    /// The [`id`](Receiver::id), and what else it may have been remembered by.
    pub ids: Vec<String>,
    pub name: String,
    /// What to know before choosing it.
    pub note: Option<Note>,
    /// Shown to tell it from another one of the same name.
    pub address: Option<String>,
    /// How each of [`KINDS`] can be sent to it, the best first. Empty for all:
    /// it did not say.
    pub ways: [Vec<Protocol>; 3],
    /// The one the user wants; `None`: the best.
    pub method: Option<Protocol>,
    /// The user gave its address, and can take it back.
    pub added: bool,
    /// `None`: the id is the address.
    pub device: Option<Box<Device>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Note {
    NeedsPin,
    /// Only for the screen.
    ScreenNeedsPin,
    /// The core cannot give one.
    NeedsPassword,
    MusicOnly,
    /// Its screen is far behind, whatever the method.
    ScreenBehind,
    /// The user chose this method.
    Using(Protocol),
    /// It was chosen or added, and does not answer.
    Away,
}

impl Note {
    pub fn text(&self) -> String {
        match self {
            Note::NeedsPin => t().needs_pin.to_owned(),
            Note::ScreenNeedsPin => t().screen_needs_pin.to_owned(),
            Note::NeedsPassword => t().needs_password.to_owned(),
            Note::MusicOnly => t().music_only.to_owned(),
            Note::ScreenBehind => t().screen_behind.to_owned(),
            Note::Using(protocol) => with(t().using, &protocol.to_string()),
            Note::Away => t().not_there_now.to_owned(),
        }
    }
}

pub const KINDS: [Kind; 3] = [Kind::Screen, Kind::Video, Kind::Audio];

/// What to know about a receiver that takes each of [`KINDS`] by `ways`, the
/// best first, and asks for `needs` before.
fn note(ways: &[Vec<Protocol>], needs: &[Option<Need>], method: Option<Protocol>) -> Option<Note> {
    let (screen, video) = (&ways[0], &ways[1]);
    let asks = |need| needs.iter().map(move |n| *n == Some(need));
    let mut possible = ways.iter().map(|w| !w.is_empty()).zip(asks(Need::Password));
    if possible.all(|(possible, password)| password || !possible) {
        Some(Note::NeedsPassword)
    } else if screen.is_empty() && video.is_empty() {
        Some(Note::MusicOnly)
    } else if asks(Need::Pin).any(|pin| pin) {
        let files = needs[1] == Some(Need::Pin) || video.is_empty();
        Some(match files {
            true => Note::NeedsPin,
            false => Note::ScreenNeedsPin,
        })
    } else if let Some(method) = method {
        Some(Note::Using(method))
    } else {
        (screen[..] == [Protocol::Dlna]).then_some(Note::ScreenBehind)
    }
}

impl Receiver {
    /// One that is known by its address, or a made-up one.
    pub fn new(id: &str, name: &str, note: Option<Note>) -> Receiver {
        Receiver {
            ids: vec![id.to_owned()],
            name: name.to_owned(),
            note,
            address: None,
            ways: Default::default(),
            method: None,
            added: false,
            device: None,
        }
    }

    /// `None` when nothing can be sent to it: many speakers only have the
    /// sound of AirPlay.
    pub fn found(device: Device) -> Option<Receiver> {
        let ways = KINDS.map(|kind| device.protocols(kind));
        if ways.iter().all(Vec::is_empty) {
            return None;
        }
        let can = |method: &Protocol| ways.iter().any(|w| w.contains(method));
        let method = device.chosen().filter(can);
        Some(Receiver {
            ids: device.ids(),
            name: device.name.clone(),
            note: note(&ways, &KINDS.map(|kind| device.needs(kind)), method),
            address: None,
            ways,
            method,
            added: false,
            device: Some(Box::new(device)),
        })
    }

    /// One that was asked at its address. Some do not say that they mirror, but
    /// do when it is tried.
    pub fn answering(device: Device) -> Receiver {
        let silent = Receiver {
            ids: device.ids(),
            device: Some(Box::new(device.clone())),
            ..Receiver::new("", &device.name, None)
        };
        Receiver::found(device).unwrap_or(silent)
    }

    /// The one at an address that the user gave, which answered or not.
    pub fn at(added: &Added, answer: Option<&Option<Receiver>>) -> Receiver {
        let mut receiver = match answer {
            Some(Some(r)) => r.clone(),
            _ => Receiver::new(&added.address, &added.address, None),
        };
        if let Some(None) = answer {
            receiver.note = Some(Note::Away);
        }
        if let Some(name) = &added.name {
            receiver.name.clone_from(name);
        }
        receiver.ids.retain(|id| *id != added.address);
        receiver.ids.insert(0, added.address.clone());
        receiver.added = true;
        receiver
    }

    /// Tells it from others of the same name, now and in the next run.
    pub fn id(&self) -> &str {
        &self.ids[0]
    }

    /// Whether `id` is, or once was, its [`id`](Receiver::id).
    pub fn is(&self, id: &str) -> bool {
        self.ids.iter().any(|i| i == id)
    }

    /// Whether it is the one that was remembered by `ids`. Its best id may be
    /// another one now. The others alone say nothing: programs on one
    /// computer share some of them.
    pub fn is_any(&self, ids: &[String]) -> bool {
        ids.first().is_some_and(|best| self.is(best)) || ids.iter().any(|id| id == self.id())
    }

    pub fn choose(&mut self, method: Option<Protocol>) {
        self.method = method;
        if let None | Some(Note::Using(_) | Note::ScreenBehind) = self.note {
            self.note = method.map(Note::Using);
        }
    }

    /// Whether something can be sent to it now. One that was added by its
    /// address is not looked for: trying tells.
    pub fn usable(&self) -> bool {
        match self.note {
            Some(Note::NeedsPassword) => false,
            Some(Note::Away) => self.added,
            _ => true,
        }
    }

    /// A speaker. What takes a picture takes music with a title card.
    pub fn music_only(&self) -> bool {
        let [screen, video, audio] = &self.ways;
        screen.is_empty() && video.is_empty() && !audio.is_empty()
    }

    pub fn takes(&self, kind: Kind) -> bool {
        !self.music_only() || kind == Kind::Audio
    }

    /// Every way to send it something.
    pub fn methods(&self) -> Vec<Protocol> {
        let mut methods: Vec<Protocol> = Vec::new();
        for way in self.ways.iter().flatten() {
            if !methods.contains(way) {
                methods.push(*way);
            }
        }
        methods
    }

    fn ways_for(&self, kind: Kind) -> &[Protocol] {
        let ways = KINDS.iter().zip(&self.ways).find(|(k, _)| **k == kind);
        ways.map_or(&[], |(_, ways)| ways)
    }

    /// The method the user chose, if it can do that.
    pub fn chosen_for(&self, kind: Kind) -> Option<Protocol> {
        self.method.filter(|m| self.ways_for(kind).contains(m))
    }

    /// Whether it may have to connect to this computer to get `kind`: Windows
    /// asks the user whether it may.
    pub fn calls_back(&self, kind: Kind) -> bool {
        let calls = |way: &Protocol| match way {
            Protocol::Dlna | Protocol::Miracast => true,
            Protocol::Cast => kind != Kind::Screen,
            Protocol::AirPlay => false,
        };
        match self.chosen_for(kind) {
            Some(method) => calls(&method),
            None => self.ways_for(kind).iter().any(calls),
        }
    }

    /// Whether a picture of `kind` is shown seconds late, and only after a
    /// while.
    pub fn is_behind(&self, kind: Kind) -> bool {
        let best = self.ways_for(kind).first().copied();
        self.chosen_for(kind).or(best) == Some(Protocol::Dlna)
    }

    /// What to know before choosing it, in one line.
    pub fn about(&self) -> Option<String> {
        let note = self.note.as_ref().map(Note::text);
        // First, because what does not fit is cut off at the end.
        let parts: Vec<String> = self.address.clone().into_iter().chain(note).collect();
        (!parts.is_empty()).then(|| parts.join(" \u{b7} "))
    }

    /// What speaks for a method, and against it; `None`: the best one.
    pub fn trade_off(&self, method: Option<Protocol>) -> &'static str {
        match method {
            None => t().automatic_about,
            Some(_) if self.music_only() => t().speaker_about,
            Some(Protocol::AirPlay) => t().airplay_about,
            Some(Protocol::Cast) => t().cast_about,
            Some(Protocol::Miracast) => t().miracast_about,
            Some(Protocol::Dlna) => t().dlna_about,
        }
    }

    /// The address it is at, as far as known.
    pub fn is_at(&self) -> Option<String> {
        let device = self.device.as_ref();
        let known = device.and_then(|d| d.addresses.first());
        let given = self.added.then(|| self.id().to_owned());
        known.map(|a| a.to_string()).or(given)
    }

    /// Whether `address`, as the user typed it, is where it is.
    pub fn has(&self, address: &str) -> bool {
        self.device.as_ref().is_some_and(|d| d.is_at(address))
    }

    /// One that was added is asked again: it may speak something else by now.
    pub fn options(&self) -> Options {
        match &self.device {
            Some(device) if !self.added => Options::new().to_device(device),
            _ => Options::new().to(self.id()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_to_know_before() {
        use Protocol::{AirPlay, Cast, Dlna, Miracast};
        let (pin, password) = (Some(Need::Pin), Some(Need::Password));
        // For the screen, videos and music.
        let all = |way: &[Protocol]| [way.to_vec(), way.to_vec(), way.to_vec()];
        let screen = |way: &[Protocol]| [way.to_vec(), vec![Dlna], vec![Dlna]];
        for (ways, needs, method, expected) in [
            (all(&[AirPlay, Cast]), [None; 3], None, None),
            (all(&[AirPlay]), [pin; 3], None, Some(Note::NeedsPin)),
            (
                screen(&[AirPlay, Dlna]),
                [pin, None, None],
                None,
                Some(Note::ScreenNeedsPin),
            ),
            (screen(&[Miracast, Dlna]), [None; 3], None, None),
            (
                all(&[AirPlay]),
                [password; 3],
                None,
                Some(Note::NeedsPassword),
            ),
            (all(&[Dlna]), [None; 3], None, Some(Note::ScreenBehind)),
            (
                [vec![], vec![], vec![Cast]],
                [None; 3],
                None,
                Some(Note::MusicOnly),
            ),
            (
                all(&[Cast, AirPlay]),
                [None; 3],
                Some(Cast),
                Some(Note::Using(Cast)),
            ),
            (
                all(&[Cast, AirPlay]),
                [pin; 3],
                Some(AirPlay),
                Some(Note::NeedsPin),
            ),
        ] {
            assert_eq!(note(&ways, &needs, method), expected, "{ways:?} {method:?}");
        }
    }

    fn with(ways: [&[Protocol]; 3], method: Option<Protocol>) -> Receiver {
        Receiver {
            ways: ways.map(<[_]>::to_vec),
            method,
            ..Receiver::new("1", "TV", None)
        }
    }

    #[test]
    fn what_depends_on_the_way() {
        use Protocol::{AirPlay, Cast, Dlna, Miracast};
        // Whether the firewall matters, and whether the picture comes late:
        // for the screen, and for videos.
        for (screen, video, method, calls_back, behind) in [
            (&[AirPlay][..], &[AirPlay][..], None, [false; 2], [false; 2]),
            (&[Cast], &[Cast], None, [false, true], [false; 2]),
            (&[Miracast], &[Miracast], None, [true; 2], [false; 2]),
            (&[Dlna], &[Dlna], None, [true; 2], [true; 2]),
            // It may come to the second one.
            (&[AirPlay, Dlna], &[Dlna], None, [true; 2], [false, true]),
            (
                &[AirPlay, Dlna],
                &[Dlna, AirPlay],
                Some(AirPlay),
                [false; 2],
                [false; 2],
            ),
            (&[AirPlay, Dlna], &[Dlna], Some(Dlna), [true; 2], [true; 2]),
            // One that cannot do it does not count.
            (
                &[AirPlay],
                &[Dlna],
                Some(Dlna),
                [false, true],
                [false, true],
            ),
            (&[], &[], None, [false; 2], [false; 2]),
        ] {
            let tv = with([screen, video, video], method);
            let kinds = [Kind::Screen, Kind::Video];
            let is = (
                kinds.map(|k| tv.calls_back(k)),
                kinds.map(|k| tv.is_behind(k)),
            );
            assert_eq!(is, (calls_back, behind), "{screen:?} {video:?} {method:?}");
        }
    }

    #[test]
    fn a_speaker_is_no_tv() {
        use Protocol::{Cast, Dlna};
        let speaker = with([&[], &[], &[Cast, Dlna]], None);
        assert!(speaker.music_only());
        assert_eq!(speaker.methods(), [Cast, Dlna]);
        for method in [None, Some(Cast), Some(Dlna)] {
            let about = speaker.trade_off(method);
            assert!(
                !about.contains("TV") && !about.contains("screen"),
                "{about}"
            );
        }
        let tv = with([&[Cast], &[Cast, Dlna], &[Cast, Dlna]], None);
        assert!(!tv.music_only());
        assert!(tv.trade_off(Some(Dlna)).contains("screen"));
    }
}
