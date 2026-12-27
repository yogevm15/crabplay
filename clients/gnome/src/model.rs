//! What the window shows, without GTK and without a network: the views only
//! draw it, so every state can be tested and looked at.

use std::path::PathBuf;

use crabplay_client::{Failure, Msg, Rates, Reason};
use crabplay_core::{Device, Kind};

use crate::i18n::{gettext, gettext_with};
use crate::settings::Added;

/// What to send to a receiver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Media {
    Screen,
    Video(PathBuf),
    Music(PathBuf),
}

/// The MIME types of video files.
pub const VIDEO_TYPES: [&str; 4] = [
    "video/*",
    "application/mxf",
    "application/vnd.ms-asf",
    "application/vnd.rn-realmedia",
];

/// The MIME types of music files. The containers for videos can have nothing
/// but music in them, too, which their type does not say.
pub const MUSIC_TYPES: [&str; 4] = ["audio/*", "application/ogg", "video/mp4", "video/webm"];

impl Media {
    /// For a file of which nobody said what it is; `None` if a file of this
    /// MIME type is neither.
    pub fn from_file(path: PathBuf, mime: &str) -> Option<Media> {
        match mime.split('/').next()? {
            "video" => Some(Media::Video(path)),
            _ if VIDEO_TYPES.contains(&mime) => Some(Media::Video(path)),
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
    /// What it is known by, on the network and in the settings: the
    /// [`id`](Receiver::id) and what else may have been remembered.
    pub ids: Vec<String>,
    pub name: String,
    /// It has a PIN, and is not paired yet.
    pub needs_pin: bool,
    /// Not found on the network, but added by the user.
    pub address: Option<String>,
}

impl Receiver {
    /// `None` if it takes no pictures.
    pub fn found(device: &Device) -> Option<Receiver> {
        if device.protocols(Kind::Video).is_empty() {
            return None;
        }
        Some(Receiver {
            ids: device.ids(),
            name: device.name.clone(),
            // Some announce that they show a PIN as a password.
            needs_pin: device.needs(Kind::Video).is_some(),
            address: None,
        })
    }

    /// What it is chosen and remembered by.
    pub fn id(&self) -> &str {
        &self.ids[0]
    }

    /// Whether `id` is, or once was, its [`id`](Receiver::id).
    fn is(&self, id: &str) -> bool {
        self.ids.iter().any(|i| i == id)
    }
}

/// The receivers that take pictures, by name, then the `added` ones.
pub fn receivers(found: &[Device], added: &[Added]) -> Vec<Receiver> {
    let mut list: Vec<Receiver> = found.iter().filter_map(Receiver::found).collect();
    list.sort_by_cached_key(|r| r.name.to_lowercase());
    list.extend(added.iter().map(|a| Receiver {
        ids: vec![a.address.clone()],
        name: a.name.as_ref().unwrap_or(&a.address).clone(),
        needs_pin: false,
        address: Some(a.address.clone()),
    }));
    list
}

/// Choosing between the three actions, and where they go.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Home {
    pub receivers: Vec<Receiver>,
    /// The [id](Receiver::id) of the one to play on, which may be away.
    pub chosen: Option<String>,
    /// The search takes long enough to say what may be wrong.
    pub help: bool,
    /// A file the user opened: it only needs a receiver.
    pub file: Option<Media>,
}

impl Home {
    pub fn selected(&self) -> Option<&Receiver> {
        let chosen = self.chosen.as_deref()?;
        self.receivers.iter().find(|r| r.is(chosen))
    }

    /// Chooses for the user where that is clear: the `last` one used, or the
    /// only one. Never again once there was a choice, even if that receiver
    /// goes away: the screen would show on a TV nobody looked at.
    pub fn preselect(&mut self, last: Option<&str>) {
        if self.chosen.is_some() {
            return;
        }
        let known = last.filter(|last| self.receivers.iter().any(|r| r.is(last)));
        let chosen = match self.receivers.as_slice() {
            _ if known.is_some() => known,
            // The last one gets some time to answer first.
            [only] if last.is_none() || self.help => Some(only.id()),
            _ => None,
        };
        self.chosen = chosen.map(str::to_owned);
    }
}

/// From the start of a job until the user leaves its view.
#[derive(Debug, Clone, PartialEq)]
pub struct Session {
    pub media: Media,
    /// A picture of what plays: a frame of the video, the album's cover.
    pub artwork: Option<PathBuf>,
    pub receiver: Receiver,
    pub phase: Phase,
    /// It got as far as playing.
    pub played: bool,
    pub rates: Option<Rates>,
    /// The screen is shared, but its sound could not be had.
    pub silent: bool,
    network: Network,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    Connecting,
    /// The receiver wants a PIN, or checks it. `slow`: it has done so for a
    /// while; a receiver makes the user wait after a wrong one.
    Pairing {
        slow: bool,
    },
    Playing,
    Reconnecting,
    /// The user stopped it; the receiver has to hear about it.
    Stopping,
    /// Not because of the user.
    Over(Failure),
}

/// How well the network carries it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Health {
    Good,
    /// It copes, with a worse picture.
    Lowered,
    /// Pictures get lost.
    Lossy,
}

impl Session {
    pub fn new(media: Media, artwork: Option<PathBuf>, receiver: Receiver) -> Session {
        Session {
            media,
            artwork,
            receiver,
            phase: Phase::Connecting,
            played: false,
            rates: None,
            silent: false,
            network: Network::default(),
        }
    }

    pub fn is_over(&self) -> bool {
        matches!(self.phase, Phase::Over(_))
    }

    pub fn health(&self) -> Health {
        if self.rates.is_some_and(|r| r.lowered) {
            Health::Lowered
        } else if self.network.slow {
            Health::Lossy
        } else {
            Health::Good
        }
    }

    /// What the user may have to know or do now, if anything.
    pub fn note(&self) -> String {
        let choose = || gettext("If your desktop asks, choose what to share.");
        let wait = || gettext("After a wrong PIN, your TV may make you wait a minute.");
        match (&self.phase, &self.media) {
            (Phase::Connecting, Media::Screen) => choose(),
            (Phase::Pairing { slow: true }, _) => wait(),
            _ if self.silent => gettext("This computer’s sound could not be captured."),
            _ => String::new(),
        }
    }

    /// Takes in how it goes; the caller deals with [`Msg::Ended`].
    pub fn update(&mut self, msg: &Msg) {
        match msg {
            _ if self.phase == Phase::Stopping => {}
            Msg::Pin(..) => self.phase = Phase::Pairing { slow: false },
            Msg::Paired => self.phase = Phase::Connecting,
            Msg::Playing => {
                self.phase = Phase::Playing;
                self.played = true;
                self.network = Network::default();
            }
            Msg::Reconnecting => self.phase = Phase::Reconnecting,
            Msg::Rates(rates) => {
                self.rates = Some(*rates);
                self.network.update(rates);
            }
            Msg::NoSound => self.silent = true,
            Msg::Asks | Msg::Playback(_) | Msg::Behind(_) | Msg::Ended(_) => {}
        }
    }
}

/// Why it ended on `receiver`, and what to do about it.
pub fn explain(reason: Reason, receiver: &str) -> (String, String) {
    let title = match reason {
        Reason::ReceiverLeft => gettext_with("{} Ended the Session", receiver),
        Reason::NoAnswer => gettext_with("{} Does Not Answer", receiver),
        Reason::ConnectionLost => gettext("Connection Lost"),
        Reason::PairingFailed => gettext("Pairing Failed"),
        Reason::PairingLost => gettext_with("{} Wants to Pair Again", receiver),
        Reason::Refused => gettext_with("{} Did Not Allow It", receiver),
        Reason::Blocked => gettext_with("{} Cannot Reach This Computer", receiver),
        Reason::Taken => gettext_with("{} Plays Something Else", receiver),
        Reason::NotPlayable => gettext_with("{} Cannot Play This File", receiver),
        Reason::WifiDirectFailed => gettext_with("Cannot Connect to {}", receiver),
        Reason::ReceiverUnsupported => gettext_with("{} Cannot Play This", receiver),
        Reason::ComputerUnsupported => gettext("This Computer Cannot Do This"),
        Reason::NoCapture => gettext("The Screen Cannot Be Shared"),
        Reason::CaptureLost => gettext("Screen Sharing Broke Off"),
        Reason::FfmpegMissing => gettext("FFmpeg Is Missing"),
        Reason::FileMissing => gettext("The File Is Gone"),
        Reason::NoVideo => gettext("No Video in This File"),
        Reason::Other => gettext("Something Went Wrong"),
    };
    let hint = match reason {
        Reason::ReceiverLeft => {
            gettext("It was stopped there, or something else is playing on it now.")
        }
        Reason::NoAnswer => gettext("Check that it is switched on and on the same network."),
        Reason::ConnectionLost => gettext("Check your network and that the TV is switched on."),
        Reason::PairingFailed => {
            gettext("After several wrong PINs, wait a few minutes before you try again.")
        }
        Reason::PairingLost => gettext("Try again, and enter the PIN it shows."),
        Reason::Refused => gettext("Try again, and allow CrabPlay when the TV asks."),
        Reason::Blocked => {
            gettext("Allow CrabPlay in the firewall of this computer, then try again.")
        }
        Reason::Taken => gettext("Try again to play this there instead."),
        Reason::NotPlayable => gettext("Try another file, or another receiver."),
        Reason::WifiDirectFailed => gettext(
            "Make sure that it is on, near, and shows its screen mirroring page. Allow this computer there if it asks.",
        ),
        Reason::ReceiverUnsupported => {
            gettext("It lacks something that is needed. The details say what.")
        }
        Reason::ComputerUnsupported => {
            gettext("Something that is needed is missing. The details say what.")
        }
        Reason::NoCapture => gettext("Your desktop does not allow it. The details say why."),
        Reason::CaptureLost => gettext("Your desktop stopped sending the picture."),
        Reason::FfmpegMissing => gettext("Install FFmpeg, then try again."),
        Reason::FileMissing => gettext("It was moved or deleted. Go back and choose it again."),
        Reason::NoVideo => gettext("If it is music, go back and choose Play Music."),
        Reason::Other => gettext("Trying again may help. The details say what happened."),
    };
    (title, hint)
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
            ids: vec![name.into()],
            name: name.into(),
            needs_pin: false,
            address: None,
        }
    }

    fn home(names: &[&str]) -> Home {
        Home {
            receivers: names.iter().map(|n| receiver(n)).collect(),
            ..Home::default()
        }
    }

    fn selected(home: &Home) -> Option<&str> {
        home.selected().map(Receiver::id)
    }

    #[test]
    fn preselects_the_last_or_the_only_receiver() {
        let mut several = home(&["Attic", "Bedroom"]);
        several.preselect(None);
        assert_eq!(selected(&several), None);
        several.preselect(Some("Bedroom"));
        assert_eq!(selected(&several), Some("Bedroom"));

        let mut one = home(&["Attic"]);
        one.preselect(None);
        assert_eq!(selected(&one), Some("Attic"));
    }

    #[test]
    fn waits_for_the_last_receiver_before_it_takes_another() {
        let mut home = home(&["Bedroom"]);
        home.preselect(Some("Living Room"));
        assert_eq!(selected(&home), None);
        home.help = true;
        home.preselect(Some("Living Room"));
        assert_eq!(selected(&home), Some("Bedroom"));
        // Too late: the user has seen the other one selected.
        home.receivers.push(receiver("Living Room"));
        home.preselect(Some("Living Room"));
        assert_eq!(selected(&home), Some("Bedroom"));
    }

    #[test]
    fn a_choice_waits_for_its_receiver_to_come_back() {
        let mut home = home(&["Attic", "Bedroom"]);
        home.chosen = Some("Bedroom".into());
        home.receivers.pop();
        home.preselect(Some("Attic"));
        assert_eq!(selected(&home), None);
        home.receivers.push(receiver("Bedroom"));
        assert_eq!(selected(&home), Some("Bedroom"));
    }

    #[test]
    fn a_receiver_is_found_by_what_it_was_remembered_by() {
        // An older version saved the name.
        let ids = ["airplay:Bedroom", "cast:123", "Bedroom"];
        let mut home = home(&["Attic", "Bedroom"]);
        home.receivers[1].ids = ids.map(str::to_owned).to_vec();
        for last in ids {
            home.chosen = None;
            home.preselect(Some(last));
            assert_eq!(selected(&home), Some("airplay:Bedroom"), "{last}");
        }
    }

    #[test]
    fn added_receivers_are_known_by_their_address() {
        let added = Added {
            address: "10.0.0.7".into(),
            name: Some("Office".into()),
        };
        let list = receivers(&[], &[added]);
        assert_eq!(
            (list[0].name.as_str(), list[0].id()),
            ("Office", "10.0.0.7")
        );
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
        let old = Media::from_file(path(), "application/vnd.ms-asf");
        assert_eq!(old, Some(Media::Video(path())));
    }

    fn session() -> Session {
        Session::new(Media::Screen, None, receiver("TV"))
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
        let mut s = session();
        s.update(&Msg::Playing);
        for _ in 0..3 {
            second(&mut s, 40); // Starting up.
        }
        assert_eq!(s.health(), Health::Good);
        second(&mut s, 0);
        second(&mut s, 40);
        assert_eq!(s.health(), Health::Good, "a hiccup");
        second(&mut s, 40);
        assert_eq!(s.health(), Health::Lossy);
        second(&mut s, 0);
        assert_eq!(s.health(), Health::Lossy, "still recovering");
        for _ in 0..3 {
            second(&mut s, 0);
        }
        assert_eq!(s.health(), Health::Good);
    }

    #[test]
    fn a_right_pin_leaves_the_user_to_the_desktops_dialog() {
        let mut s = session();
        s.phase = Phase::Pairing { slow: true };
        assert!(s.note().contains("wrong PIN"));
        s.update(&Msg::Paired);
        assert!(s.note().contains("choose what to share"));
        // A file needs no such choice.
        s.media = Media::Video("/films/a.mkv".into());
        assert!(!s.note().contains("choose what to share"));
    }

    #[test]
    fn a_stopped_session_stays_stopped() {
        let mut s = session();
        s.phase = Phase::Stopping;
        s.update(&Msg::Playing);
        s.update(&Msg::Reconnecting);
        assert_eq!(s.phase, Phase::Stopping);
        assert!(!s.played);
    }
}
