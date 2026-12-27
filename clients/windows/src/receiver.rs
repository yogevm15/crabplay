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
    /// A speaker.
    pub music_only: bool,
    /// Every way to send it something.
    pub methods: Vec<Protocol>,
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
    /// Its address: another one has the same name.
    At(String),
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
            Note::At(address) => address.clone(),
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
            music_only: false,
            methods: Vec::new(),
            method: None,
            added: false,
            device: None,
        }
    }

    /// `None` when nothing can be sent to it: many speakers only have the
    /// sound of AirPlay.
    pub fn found(device: Device) -> Option<Receiver> {
        let ways = KINDS.map(|kind| device.protocols(kind));
        let mut methods: Vec<Protocol> = Vec::new();
        for way in ways.iter().flatten() {
            if !methods.contains(way) {
                methods.push(*way);
            }
        }
        if methods.is_empty() {
            return None;
        }
        let method = device.chosen().filter(|m| methods.contains(m));
        Some(Receiver {
            ids: device.ids(),
            name: device.name.clone(),
            note: note(&ways, &KINDS.map(|kind| device.needs(kind)), method),
            // What takes a picture takes music with a title card.
            music_only: ways[0].is_empty() && ways[1].is_empty(),
            methods,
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

    pub fn takes(&self, kind: Kind) -> bool {
        !self.music_only || kind == Kind::Audio
    }

    /// Whether `address`, as the user typed it, is where it is.
    pub fn has(&self, address: &str) -> bool {
        self.device.as_ref().is_some_and(|d| d.is_at(address))
    }

    /// Whether it shows the screen seconds late, and only after a while.
    pub fn is_behind(&self) -> bool {
        self.note == Some(Note::ScreenBehind) || self.method == Some(Protocol::Dlna)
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
}
