//! What the window shows, without GTK and without a network: the views only
//! draw it, so every state can be tested and looked at.

use std::path::PathBuf;

use crabplay_client::{Failure, Msg, Rates};
use crabplay_core::Device;

use crate::i18n::{gettext, gettext_with};

/// What to send to a receiver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Media {
    Screen,
    Video(PathBuf),
    Music(PathBuf),
}

impl Media {
    /// `None` if a file of this MIME type is neither.
    pub fn from_file(path: PathBuf, mime: &str) -> Option<Media> {
        match mime.split('/').next()? {
            "video" => Some(Media::Video(path)),
            "audio" => Some(Media::Music(path)),
            // Both can be in there; players take it for music as well.
            _ if mime == "application/ogg" => Some(Media::Music(path)),
            _ => None,
        }
    }

    pub fn title(&self) -> String {
        match self {
            Media::Screen => gettext("Sharing Your Screen"),
            Media::Video(path) | Media::Music(path) => {
                let name = path.file_stem().unwrap_or(path.as_os_str());
                name.to_string_lossy().into_owned()
            }
        }
    }
}

/// One the user can choose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receiver {
    pub name: String,
    /// It has a PIN, and is not paired yet.
    pub needs_pin: bool,
    /// Not found on the network but added by the user; `name` is its address.
    pub added: bool,
}

/// The receivers that take pictures, by name, then the `added` addresses.
pub fn receivers(found: &[Device], added: &[String]) -> Vec<Receiver> {
    let mut list: Vec<Receiver> = found
        .iter()
        .filter_map(|d| {
            let airplay = d.airplay.as_ref().filter(|a| a.mirroring)?;
            // Some announce that they show a PIN as a password.
            let protected = airplay.pin || airplay.password;
            Some(Receiver {
                name: d.name.clone(),
                needs_pin: protected && airplay.paired != Some(true),
                added: false,
            })
        })
        .collect();
    list.sort_by_cached_key(|r| r.name.to_lowercase());
    list.extend(added.iter().map(|address| Receiver {
        name: address.clone(),
        needs_pin: false,
        added: true,
    }));
    list
}

/// Choosing between the three actions, and where they go.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Home {
    pub receivers: Vec<Receiver>,
    /// The name of the one that is selected.
    pub selected: Option<String>,
    /// The search takes long enough to say what may be wrong.
    pub help: bool,
    /// A file the user opened: it only needs a receiver.
    pub file: Option<Media>,
}

impl Home {
    /// Selects a receiver after the list changed. One the user `chose` is
    /// never replaced by another: that would show the screen on the wrong TV.
    /// Before that it is the `last` one used, or the only one.
    pub fn select(&mut self, chosen: Option<&str>, last: Option<&str>) {
        let there = |name: &&str| self.receivers.iter().any(|r| r.name == *name);
        let selected = match (chosen, self.receivers.as_slice()) {
            (Some(name), _) => Some(name).filter(there),
            (None, [only]) => Some(only.name.as_str()),
            (None, _) => last
                .filter(there)
                .or(self.selected.as_deref().filter(there)),
        };
        self.selected = selected.map(str::to_owned);
    }
}

/// From the start of a job until the user leaves its view.
#[derive(Debug, Clone, PartialEq)]
pub struct Session {
    pub media: Media,
    pub receiver: String,
    pub phase: Phase,
    pub rates: Option<Rates>,
    /// The screen is shared, but its sound could not be had.
    pub silent: bool,
    network: Network,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    Connecting,
    Playing,
    Reconnecting,
    /// The user stopped it; the receiver has to hear about it.
    Stopping,
    /// Not because of the user. Without a detail the receiver ended it.
    Over(Failure),
}

impl Session {
    pub fn new(media: Media, receiver: String) -> Session {
        Session {
            media,
            receiver,
            phase: Phase::Connecting,
            rates: None,
            silent: false,
            network: Network::default(),
        }
    }

    pub fn is_over(&self) -> bool {
        matches!(self.phase, Phase::Over(_))
    }

    /// The network does not keep up, so that the core lowers the quality.
    pub fn is_slow(&self) -> bool {
        self.phase == Phase::Playing && self.network.slow
    }

    /// The technical side: what went wrong, or the numbers of the last
    /// second. A music file only has a still picture, whose numbers say
    /// nothing.
    pub fn details(&self) -> Option<String> {
        match (&self.phase, &self.media, &self.rates) {
            (Phase::Over(failure), ..) => {
                Some(failure.detail.clone()).filter(|detail| !detail.is_empty())
            }
            (_, Media::Screen | Media::Video(_), Some(rates)) => Some(format!(
                "{:.0} fps · {:.1} Mbit/s · {}",
                rates.fps,
                rates.mbit_per_s,
                gettext_with("{} dropped", &rates.dropped.to_string()),
            )),
            _ => None,
        }
    }

    /// Takes in how it goes; [`Msg::Pin`] and [`Msg::Ended`] are for the
    /// caller.
    pub fn update(&mut self, msg: &Msg) {
        match msg {
            _ if self.phase == Phase::Stopping => {}
            Msg::Playing => {
                self.phase = Phase::Playing;
                self.network = Network::default();
            }
            Msg::Reconnecting => self.phase = Phase::Reconnecting,
            Msg::Rates(rates) => {
                self.rates = Some(*rates);
                self.network.update(rates);
            }
            Msg::NoSound => self.silent = true,
            Msg::Pin(..) | Msg::Ended(_) => {}
        }
    }
}

/// Whether the network is slow, judged over some seconds: a verdict that
/// changes with every hiccup helps nobody.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Network {
    slow: bool,
    strain: u8,
    /// Seconds since it (re)connected. The first ones always lose pictures.
    seconds: u32,
}

impl Network {
    fn update(&mut self, rates: &Rates) {
        self.seconds += 1;
        // Fewer are hard to see.
        let lossy = rates.dropped as f64 > (rates.fps * 0.1).max(2.0);
        if lossy && self.seconds > 3 {
            self.strain = (self.strain + 2).min(6);
        } else {
            self.strain = self.strain.saturating_sub(1);
        }
        self.slow = self.strain >= if self.slow { 1 } else { 4 };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn receiver(name: &str) -> Receiver {
        Receiver {
            name: name.into(),
            needs_pin: false,
            added: false,
        }
    }

    fn home(names: &[&str]) -> Home {
        Home {
            receivers: names.iter().map(|n| receiver(n)).collect(),
            ..Home::default()
        }
    }

    #[test]
    fn preselects_the_only_or_the_last_receiver() {
        let mut one = home(&["Bedroom"]);
        one.select(None, Some("Living Room"));
        assert_eq!(one.selected.as_deref(), Some("Bedroom"));
        // The one used last comes later: it is what the user wants.
        one.receivers.push(receiver("Living Room"));
        one.select(None, Some("Living Room"));
        assert_eq!(one.selected.as_deref(), Some("Living Room"));

        let mut unknown = home(&["Attic", "Bedroom"]);
        unknown.select(None, None);
        assert_eq!(unknown.selected, None);
    }

    #[test]
    fn another_receiver_that_comes_does_not_change_the_selection() {
        let mut home = home(&["Bedroom"]);
        home.select(None, None);
        home.receivers.insert(0, receiver("Attic"));
        home.select(None, None);
        assert_eq!(home.selected.as_deref(), Some("Bedroom"));
    }

    #[test]
    fn a_chosen_receiver_is_not_replaced_when_it_goes_away() {
        let mut home = home(&["Attic", "Bedroom"]);
        home.select(Some("Bedroom"), Some("Attic"));
        assert_eq!(home.selected.as_deref(), Some("Bedroom"));
        home.receivers.pop();
        home.select(Some("Bedroom"), Some("Attic"));
        assert_eq!(home.selected, None);
        home.receivers.push(receiver("Bedroom"));
        home.select(Some("Bedroom"), Some("Attic"));
        assert_eq!(home.selected.as_deref(), Some("Bedroom"));
    }

    #[test]
    fn files_are_told_apart_by_their_type() {
        let path = || PathBuf::from("/films/Tom & Jerry.S01.mkv");
        let video = Media::from_file(path(), "video/x-matroska").unwrap();
        assert_eq!(video, Media::Video(path()));
        assert_eq!(video.title(), "Tom & Jerry.S01");
        let music = Media::from_file(path(), "audio/flac");
        assert_eq!(music, Some(Media::Music(path())));
        assert_eq!(Media::from_file(path(), "text/plain"), None);
    }

    fn second(session: &mut Session, dropped: u64) {
        session.update(&Msg::Rates(Rates {
            fps: 60.0,
            dropped,
            ..Rates::default()
        }));
    }

    #[test]
    fn the_network_is_slow_only_when_it_stays_so() {
        let mut s = Session::new(Media::Screen, "TV".into());
        s.update(&Msg::Playing);
        for _ in 0..3 {
            second(&mut s, 40); // Starting up.
        }
        assert!(!s.is_slow());
        second(&mut s, 0);
        second(&mut s, 40);
        assert!(!s.is_slow(), "a hiccup");
        second(&mut s, 40);
        assert!(s.is_slow());
        second(&mut s, 0);
        assert!(s.is_slow(), "still recovering");
        for _ in 0..3 {
            second(&mut s, 0);
        }
        assert!(!s.is_slow());
    }

    #[test]
    fn a_stopped_session_stays_stopped() {
        let mut s = Session::new(Media::Screen, "TV".into());
        s.phase = Phase::Stopping;
        s.update(&Msg::Playing);
        s.update(&Msg::Reconnecting);
        assert_eq!(s.phase, Phase::Stopping);
    }
}
