//! What the window shows, without GTK and without a network: the views only
//! draw it, so every state can be tested and looked at.

mod session;

use std::collections::HashMap;
use std::path::PathBuf;

use crabplay_core::{Device, Kind, Need, Protocol};

use crate::i18n::{gettext, gettext_with};
use crate::settings::Added;

pub use session::{Health, Limit, Phase, Remedy, Session};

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

    pub fn kind(&self) -> Kind {
        match self {
            Media::Screen => Kind::Screen,
            Media::Video(_) => Kind::Video,
            Media::Music(_) => Kind::Audio,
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

/// How a receiver takes one [`Kind`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Way {
    /// The protocols it has for it, the best first.
    pub protocols: Vec<Protocol>,
    /// What it asks for before.
    pub need: Option<Need>,
}

/// One the user can choose.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Receiver {
    /// What it is known by, on the network and in the settings: the
    /// [`id`](Receiver::id) and what else may have been remembered.
    pub ids: Vec<String>,
    pub name: String,
    pub screen: Way,
    pub video: Way,
    pub music: Way,
    /// The protocol the user wants for it.
    pub chosen: Option<Protocol>,
    /// Not found on the network, but added by the user.
    pub address: Option<String>,
    /// It does not answer now.
    pub away: bool,
    /// What a session needs to find it, if it was ever found.
    pub device: Option<Device>,
}

/// What came of asking at an address that the user added.
#[derive(Debug, Clone, Default)]
pub struct Answer {
    /// Who answered last.
    device: Option<Device>,
    /// How often in a row nobody did.
    missed: u32,
}

impl Answer {
    /// Takes the next one: `None` if nobody answered.
    pub fn update(&mut self, device: Option<Device>) {
        self.missed = match device {
            Some(_) => 0,
            None => self.missed + 1,
        };
        self.device = device.or(self.device.take());
    }

    /// Somebody answered, and did so the last time.
    pub fn is_settled(&self) -> bool {
        self.device.is_some() && self.missed == 0
    }

    /// A single answer gets lost now and then.
    fn is_away(&self) -> bool {
        self.missed > u32::from(self.device.is_some())
    }
}

impl Receiver {
    /// `None` if it takes nothing.
    pub fn found(device: &Device) -> Option<Receiver> {
        let way = |kind| Way {
            protocols: device.protocols(kind),
            need: device.needs(kind),
        };
        let receiver = Receiver {
            ids: device.ids(),
            name: device.name.clone(),
            screen: way(Kind::Screen),
            video: way(Kind::Video),
            music: way(Kind::Audio),
            chosen: device.chosen(),
            device: Some(device.clone()),
            ..Receiver::default()
        };
        Some(receiver).filter(|r| !r.methods().is_empty())
    }

    /// One the user added, with the `answer` from its address if it was asked.
    fn added(added: &Added, answer: Option<&Answer>) -> Receiver {
        let device = answer.and_then(|a| a.device.as_ref());
        let found = device.and_then(Receiver::found).unwrap_or_default();
        let ids = std::iter::once(added.address.clone()).chain(found.ids);
        let name = added.name.as_deref();
        let name = name.or(device.and_then(|d| name_at(d, &added.address)));
        Receiver {
            ids: ids.collect(),
            name: name.unwrap_or(&added.address).to_owned(),
            address: Some(added.address.clone()),
            away: answer.is_some_and(Answer::is_away),
            ..found
        }
    }

    /// What it is chosen by.
    pub fn id(&self) -> &str {
        &self.ids[0]
    }

    /// Whether this is the one with the `ids`, maybe with other protocols than
    /// before. Not any of them will do: two programs on one computer can share
    /// the later ones, which older versions saved.
    pub fn is(&self, ids: &[String]) -> bool {
        ids.first().is_some_and(|id| self.ids.contains(id)) || ids.contains(&self.ids[0])
    }

    fn way(&self, kind: Kind) -> &Way {
        match kind {
            Kind::Screen => &self.screen,
            Kind::Video => &self.video,
            Kind::Audio => &self.music,
        }
    }

    /// The protocols it has for anything.
    pub fn methods(&self) -> Vec<Protocol> {
        let ways = [&self.screen, &self.video, &self.music];
        let has = |p: &Protocol| ways.iter().any(|way| way.protocols.contains(p));
        use Protocol::*;
        [AirPlay, Cast, Miracast, Dlna]
            .into_iter()
            .filter(has)
            .collect()
    }

    /// Whether it takes `kind`. One that has not said what it speaks may.
    pub fn takes(&self, kind: Kind) -> bool {
        !self.way(kind).protocols.is_empty() || self.methods().is_empty()
    }

    /// The one the user chose, if there is a choice now.
    pub fn choice(&self) -> Option<Protocol> {
        let methods = self.methods();
        self.chosen
            .filter(|chosen| methods.len() > 1 && methods.contains(chosen))
    }

    /// The protocol for `kind`, as far as is known before it is tried.
    pub fn method(&self, kind: Kind) -> Option<Protocol> {
        let protocols = &self.way(kind).protocols;
        let chosen = self.chosen.filter(|p| protocols.contains(p));
        chosen.or(protocols.first().copied())
    }

    /// The one thing to know before choosing it, for `file` if there is one.
    pub fn hint(&self, file: Option<&Media>) -> Option<String> {
        // Some announce that they show a PIN as a password.
        let pin = |kind| matches!(self.way(kind).need, Some(Need::Pin | Need::Password));
        let direct = |kind| self.way(kind).need == Some(Need::WifiDirect);
        let kind = file.map_or(Kind::Screen, Media::kind);
        if self.away {
            Some(gettext("Not found right now"))
        } else if !self.takes(Kind::Screen) && !self.takes(Kind::Video) {
            Some(gettext("Music only"))
        } else if pin(kind) && (file.is_some() || pin(Kind::Video)) {
            Some(gettext("Needs a PIN"))
        } else if pin(kind) {
            Some(gettext("Needs a PIN for the screen"))
        } else if let Some(chosen) = self.choice() {
            Some(gettext_with("Using {}", &chosen.to_string()))
        } else if direct(kind) {
            Some(gettext("Nearby, not on your network"))
        } else if file.is_none() && self.method(Kind::Screen) == Some(Protocol::Dlna) {
            Some(gettext("Screen several seconds behind"))
        } else {
            None
        }
    }

    /// What `method` is good at, and what not.
    pub fn trade_off(&self, method: Protocol) -> String {
        match method {
            _ if !self.takes(Kind::Screen) => gettext("It plays the music by itself."),
            Protocol::AirPlay => gettext("Smooth. Some TVs ask for a PIN once."),
            Protocol::Cast => gettext("No PIN. The TV plays files by itself."),
            Protocol::Miracast => gettext("Little delay. The TV may ask you to allow it."),
            Protocol::Dlna => {
                gettext("The TV plays files by itself. The screen is several seconds behind.")
            }
        }
    }
}

/// What the one that answered at `address` is called, if it has a name: one
/// without is called by its address.
pub fn name_at<'a>(device: &'a Device, address: &str) -> Option<&'a str> {
    Some(device.name.as_str()).filter(|name| !address.contains(name))
}

/// The receivers that were `found`, by name, then the `added` ones, as far as
/// these gave `answers`.
pub fn receivers(
    found: &[Device],
    added: &[Added],
    answers: &HashMap<String, Answer>,
) -> Vec<Receiver> {
    let found = found.iter().filter_map(Receiver::found);
    let added = added
        .iter()
        .map(|a| Receiver::added(a, answers.get(&a.address)));
    let mut list: Vec<Receiver> = found.chain(added).collect();
    sort(&mut list);
    list
}

fn sort(receivers: &mut [Receiver]) {
    receivers.sort_by_cached_key(|r| (r.address.is_some(), r.name.to_lowercase()));
}

/// How it goes with looking for receivers by Wi-Fi Direct.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Nearby {
    /// The user did not ask for it.
    Off,
    On,
    /// The user did, but Wi-Fi is off.
    NoWifi,
}

/// Choosing between the three actions, and where they go.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Home {
    pub receivers: Vec<Receiver>,
    /// The one to play on, as it was when last seen.
    pub chosen: Option<Receiver>,
    /// The search takes long enough to say what may be wrong.
    pub help: bool,
    /// If this computer can do it.
    pub nearby: Option<Nearby>,
    /// A file the user opened: it only needs a receiver.
    pub file: Option<Media>,
}

impl Home {
    /// Takes the receivers that are there now. The chosen one stays when it
    /// goes away: another one would show the screen on a TV nobody looked at.
    pub fn update(&mut self, receivers: Vec<Receiver>) {
        self.receivers = receivers;
        let Some(chosen) = &mut self.chosen else {
            return;
        };
        if let Some(now) = self.receivers.iter().find(|r| r.is(&chosen.ids)) {
            *chosen = now.clone();
        } else if chosen.address.is_some() {
            // The user removed it.
            self.chosen = None;
        } else {
            chosen.away = true;
            self.receivers.push(chosen.clone());
            sort(&mut self.receivers);
        }
    }

    /// Has the receiver with this `id` use `method`. Returns whether it is
    /// known to do so already.
    pub fn choose(&mut self, id: &str, method: Option<Protocol>) -> bool {
        let mut known = false;
        for receiver in self.receivers.iter_mut().chain(&mut self.chosen) {
            if receiver.id() == id {
                known = std::mem::replace(&mut receiver.chosen, method) == method;
            }
        }
        known
    }

    /// `receiver` as it was when last seen.
    pub fn latest(&self, receiver: Receiver) -> Receiver {
        let latest = self.receivers.iter().find(|r| r.is(&receiver.ids));
        latest.cloned().unwrap_or(receiver)
    }

    /// Whether receivers nearby are looked for and none is there yet.
    pub fn is_looking_nearby(&self) -> bool {
        let direct = |r: &Receiver| !r.away && r.screen.need == Some(Need::WifiDirect);
        self.nearby == Some(Nearby::On) && !self.receivers.iter().any(direct)
    }

    /// Chooses for the user where that is clear: the `last` one used, by its
    /// ids, or the only one. Never again once there was a choice.
    pub fn preselect(&mut self, last: &[String]) {
        if self.chosen.is_some() {
            return;
        }
        let known = self.receivers.iter().find(|r| r.is(last));
        let chosen = match self.receivers.as_slice() {
            _ if known.is_some() => known,
            // The last one gets some time to answer first.
            [only] if last.is_empty() || self.help => Some(only),
            _ => None,
        };
        self.chosen = chosen.cloned();
    }

    /// Whether the chosen one is there for `kind`.
    pub fn can_play(&self, kind: Kind) -> bool {
        // One that did not answer at its address may do so by now.
        let there = |r: &Receiver| !r.away || r.address.is_some();
        self.chosen
            .as_ref()
            .is_some_and(|r| r.takes(kind) && there(r))
    }

    /// Why the chosen one cannot do everything that is offered.
    pub fn obstacle(&self) -> Option<String> {
        let chosen = self.chosen.as_ref()?;
        let name = &chosen.name;
        let kinds = match &self.file {
            Some(file) => vec![file.kind()],
            None => vec![Kind::Screen, Kind::Video, Kind::Audio],
        };
        let missing: Vec<Kind> = kinds.into_iter().filter(|k| !chosen.takes(*k)).collect();
        Some(match missing.as_slice() {
            _ if chosen.away => gettext_with("{} cannot be found right now", name),
            [] => return None,
            [Kind::Audio] => gettext_with("{} cannot play music", name),
            [Kind::Screen] => gettext_with("{} cannot show your screen", name),
            _ => gettext_with("{} only plays music", name),
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crabplay_core::{DirectPeer, Discovery, Options, Storage};
    use Protocol::*;

    /// One that takes everything by `protocols`.
    pub(crate) fn receiver(name: &str, protocols: &[Protocol]) -> Receiver {
        let way = Way {
            protocols: protocols.to_vec(),
            need: None,
        };
        Receiver {
            ids: vec![name.into()],
            name: name.into(),
            screen: way.clone(),
            video: way.clone(),
            music: way,
            ..Receiver::default()
        }
    }

    fn speaker(name: &str) -> Receiver {
        Receiver {
            screen: Way::default(),
            video: Way::default(),
            ..receiver(name, &[Cast])
        }
    }

    fn all(names: &[&str]) -> Vec<Receiver> {
        names.iter().map(|n| receiver(n, &[AirPlay])).collect()
    }

    fn home(names: &[&str]) -> Home {
        Home {
            receivers: all(names),
            ..Home::default()
        }
    }

    fn chosen(home: &Home) -> Option<&str> {
        home.chosen.as_ref().map(Receiver::id)
    }

    fn ids(id: &str) -> Vec<String> {
        vec![id.to_owned()]
    }

    #[test]
    fn preselects_the_last_or_the_only_receiver() {
        let mut several = home(&["Attic", "Bedroom"]);
        several.preselect(&[]);
        assert_eq!(chosen(&several), None);
        several.preselect(&ids("Bedroom"));
        assert_eq!(chosen(&several), Some("Bedroom"));

        let mut one = home(&["Attic"]);
        one.preselect(&[]);
        assert_eq!(chosen(&one), Some("Attic"));
    }

    #[test]
    fn waits_for_the_last_receiver_before_it_takes_another() {
        let mut home = home(&["Bedroom"]);
        let last = ids("Living Room");
        home.preselect(&last);
        assert_eq!(chosen(&home), None);
        home.help = true;
        home.preselect(&last);
        assert_eq!(chosen(&home), Some("Bedroom"));
        // Too late: the user has seen the other one selected.
        home.update(all(&["Bedroom", "Living Room"]));
        home.preselect(&last);
        assert_eq!(chosen(&home), Some("Bedroom"));
    }

    #[test]
    fn a_choice_waits_for_its_receiver_to_come_back() {
        let mut home = home(&["Attic", "Bedroom", "Cellar"]);
        home.preselect(&ids("Bedroom"));
        home.update(all(&["Attic", "Cellar"]));
        home.preselect(&ids("Attic"));
        assert_eq!(chosen(&home), Some("Bedroom"));
        // It keeps its place, but there is nothing to do with it.
        let bedroom = &home.receivers[1];
        assert_eq!(bedroom.name, "Bedroom");
        assert_eq!(bedroom.hint(None).as_deref(), Some("Not found right now"));
        assert!(!home.can_play(Kind::Video));
        assert!(home.obstacle().unwrap().contains("cannot be found"));

        home.update(all(&["Attic", "Bedroom", "Cellar"]));
        assert!(home.can_play(Kind::Video));
        assert_eq!(home.obstacle(), None);

        // Nobody misses one that is not chosen any more.
        home.update(all(&["Attic", "Cellar"]));
        home.chosen = Some(home.receivers[0].clone());
        home.update(all(&["Attic", "Cellar"]));
        assert_eq!(home.receivers.len(), 2);
    }

    #[test]
    fn a_receiver_is_found_by_what_it_was_remembered_by() {
        // Older versions saved the name.
        let known = [
            "airplay:Bedroom",
            "cast:123",
            "Bedroom",
            "AA:BB:CC:00:00:01",
        ];
        let mut home = home(&["Attic", "Bedroom"]);
        home.receivers[1].ids = known.map(str::to_owned).to_vec();
        for last in known {
            home.chosen = None;
            home.preselect(&ids(last));
            assert_eq!(chosen(&home), Some("airplay:Bedroom"), "{last}");
        }
    }

    #[test]
    fn a_receiver_stays_the_same_with_other_protocols() {
        let with = |ids: &[&str]| Receiver {
            ids: ids.iter().map(|id| id.to_string()).collect(),
            ..receiver("TV", &[Dlna])
        };
        let mut home = Home {
            chosen: Some(with(&["airplay:TV", "dlna:1", "AA:BB:CC:00:00:01"])),
            ..Home::default()
        };
        home.update(vec![with(&["dlna:1"])]);
        assert_eq!(chosen(&home), Some("dlna:1"));
        home.update(vec![with(&["cast:7", "dlna:1"])]);
        assert_eq!(chosen(&home), Some("cast:7"));
        // Another program on the same computer.
        let one = with(&["airplay:One", "AA:BB:CC:00:00:01"]);
        assert!(!one.is(&with(&["airplay:Two", "AA:BB:CC:00:00:01"]).ids));
        assert!(!one.is(&[]));
    }

    #[test]
    fn added_receivers_are_known_by_their_address() {
        let added = Added {
            address: "10.0.0.7".into(),
            name: Some("Office".into()),
        };
        let mut answers = HashMap::<String, Answer>::new();
        let list = |answers: &HashMap<_, _>| {
            let mut list = receivers(&[], std::slice::from_ref(&added), answers);
            list.swap_remove(0)
        };
        let office = list(&answers);
        assert_eq!((office.name.as_str(), office.id()), ("Office", "10.0.0.7"));
        // Nobody knows yet what it can do.
        assert_eq!(office.hint(None), None);
        assert!(office.takes(Kind::Screen));

        answers.entry("10.0.0.7".into()).or_default().update(None);
        let mut home = Home::default();
        home.update(vec![list(&answers)]);
        home.preselect(&ids("10.0.0.7"));
        assert!(home.receivers[0].away);
        assert!(home.can_play(Kind::Screen), "it may be on by now");
        home.update(Vec::new());
        assert_eq!(home.chosen, None, "the user removed it");
    }

    /// One that Wi-Fi Direct found: the only kind that needs no network here.
    fn device(name: &str) -> Device {
        let options = Options::new().storage(Storage::memory());
        let discovery = Discovery::start(&options).unwrap();
        discovery.pause();
        discovery.set_direct(vec![DirectPeer::new(name, "02:00:00:00:00:01").unwrap()]);
        let mut devices = discovery.devices().into_iter();
        devices.find(|d| d.name == name).unwrap()
    }

    #[test]
    fn an_address_that_answered_says_who_it_is_and_when_it_is_gone() {
        let mut answers = HashMap::from([("10.0.0.7".to_owned(), Answer::default())]);
        let mut show = |device| {
            answers.get_mut("10.0.0.7").unwrap().update(device);
            // Added again, so the settings do not have its name.
            let added = Added {
                address: "10.0.0.7".into(),
                name: None,
            };
            receivers(&[], &[added], &answers).swap_remove(0)
        };
        let office = show(Some(device("Office")));
        assert_eq!((office.name.as_str(), office.away), ("Office", false));
        assert!(!show(None).away, "a lost answer");
        let gone = show(None);
        assert!(gone.away);
        assert_eq!(gone.name, "Office");
        assert!(!show(Some(device("Office"))).away);
    }

    #[test]
    fn what_is_needed_to_reach_a_receiver_outlives_it() {
        let found = Receiver::found(&device("Beamer")).unwrap();
        let mut home = Home {
            receivers: vec![found.clone()],
            chosen: Some(found.clone()),
            ..Home::default()
        };
        home.update(Vec::new());
        assert!(home.receivers[0].away);
        assert_eq!(home.latest(found.clone()).device, found.device);
        // Also of one that is not even remembered in the list.
        home.chosen = None;
        home.update(Vec::new());
        assert_eq!(home.latest(found.clone()), found);
    }

    #[test]
    fn a_chosen_method_shows_before_the_search_knows_it() {
        let mut home = home(&["Attic", "Bedroom"]);
        home.preselect(&ids("Bedroom"));
        assert!(!home.choose("Bedroom", Some(Dlna)));
        assert_eq!(home.receivers[1].chosen, Some(Dlna));
        assert_eq!(home.chosen, Some(home.receivers[1].clone()));
        assert!(home.choose("Bedroom", Some(Dlna)));
        assert_eq!(home.receivers[0].chosen, None);
    }

    #[test]
    fn a_hint_only_when_it_changes_a_decision() {
        let film = Media::Video("film.mkv".into());
        let hints =
            |r: &Receiver| [r.hint(None), r.hint(Some(&film))].map(|h| h.unwrap_or_default());
        assert_eq!(hints(&receiver("TV", &[Cast, Dlna])), ["", ""]);
        assert_eq!(hints(&speaker("Den")), ["Music only"; 2]);
        let slow = "Screen several seconds behind";
        assert_eq!(hints(&receiver("TV", &[Dlna])), [slow, ""]);

        // The PIN is only for AirPlay, and files do without.
        let mut tv = receiver("TV", &[AirPlay]);
        tv.screen.need = Some(Need::Pin);
        assert_eq!(hints(&tv), ["Needs a PIN for the screen", ""]);
        tv.video.need = Some(Need::Password);
        assert_eq!(hints(&tv), ["Needs a PIN"; 2]);

        let mut tv = receiver("TV", &[AirPlay, Dlna]);
        tv.chosen = Some(Dlna);
        assert_eq!(hints(&tv), ["Using DLNA"; 2]);
        tv.away = true;
        assert_eq!(hints(&tv), ["Not found right now"; 2]);
        // It only has this one now, or lost the chosen one.
        for protocol in [Dlna, AirPlay] {
            let mut tv = receiver("TV", &[protocol]);
            tv.chosen = Some(Dlna);
            assert_eq!(hints(&tv)[1], "");
        }
    }

    #[test]
    fn a_speaker_only_plays_music() {
        let mut home = Home {
            chosen: Some(speaker("Den")),
            ..Home::default()
        };
        let can = |home: &Home| [Kind::Screen, Kind::Video, Kind::Audio].map(|k| home.can_play(k));
        assert_eq!(can(&home), [false, false, true]);
        assert!(home.obstacle().unwrap().contains("Den only plays music"));
        home.file = Some(Media::Music("song.flac".into()));
        assert_eq!(home.obstacle(), None);
    }

    #[test]
    fn the_methods_are_those_for_anything() {
        let tv = Receiver {
            screen: receiver("TV", &[Miracast, Dlna]).screen,
            video: receiver("TV", &[Dlna, Miracast]).video,
            ..speaker("TV")
        };
        assert_eq!(tv.methods(), [Cast, Miracast, Dlna]);
        assert!(tv.trade_off(Dlna).contains("several seconds"));
        assert!(!speaker("Den").trade_off(Cast).contains("screen"));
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
}
