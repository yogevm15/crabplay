//! What the window shows, and how that changes. No window and no network
//! here: [`State`] is told what happened.

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{mpsc, Arc};

use crabplay_client::{Failure, Job, Msg, Rates};
use crabplay_core::{Device, Options, ScreenSource, Shareable};

use crate::settings::Settings;

/// The title of the window.
pub const TITLE: &str = "CrabPlay";

/// How long nothing is found before the window offers help.
const PATIENCE: u32 = 8;

/// The same for a receiver that takes long to answer.
const CONNECT_PATIENCE: u32 = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Home,
    /// What to share of the screen.
    Share,
    Settings,
}

/// Everything the window shows.
pub struct State {
    pub page: Page,
    /// Of the window's content.
    pub width: f64,
    pub settings: Settings,
    pub receivers: Vec<Receiver>,
    /// The name of the selected receiver.
    pub selected: Option<String>,
    /// The user acted on the selection: it does not move by itself any more.
    settled: bool,
    /// Seconds without any receiver.
    searching: u32,
    /// Why there is no discovery.
    pub search_error: Option<String>,
    /// Whether ffmpeg is there.
    pub ffmpeg: bool,
    /// What can be shared; `None` until that is known.
    pub tiles: Option<Vec<Tile>>,
    pub chosen: Option<ScreenSource>,
    /// Replaces the pages while there is one.
    pub session: Option<Session>,
    pub notice: Option<Notice>,
    pub prompt: Option<Prompt>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Receiver {
    pub name: String,
    /// What to know before choosing it.
    pub note: Option<&'static str>,
    /// The user typed its address, and can take it back.
    pub added: bool,
    /// `None`: `name` is the address.
    device: Option<Box<Device>>,
}

impl Receiver {
    /// One at the address `name`.
    pub fn new(name: &str, note: Option<&'static str>) -> Receiver {
        Receiver {
            name: name.to_owned(),
            note,
            added: false,
            device: None,
        }
    }

    /// `None` when it takes no pictures.
    fn found(device: Device) -> Option<Receiver> {
        let airplay = device.airplay.as_ref().filter(|a| a.mirroring)?;
        let note = note(airplay.pin, airplay.password, airplay.paired == Some(true));
        Some(Receiver {
            name: device.name.clone(),
            note,
            added: false,
            device: Some(Box::new(device)),
        })
    }

    fn options(&self) -> Options {
        match &self.device {
            Some(device) => Options::new().to_device(device),
            None => Options::new().to(&self.name),
        }
    }
}

fn note(pin: bool, password: bool, paired: bool) -> Option<&'static str> {
    if password {
        Some("Password not supported")
    } else {
        (pin && !paired).then_some("Needs a PIN")
    }
}

/// A screen or a window that can be shared.
#[derive(Debug, Clone, PartialEq)]
pub struct Tile {
    pub source: ScreenSource,
    pub title: String,
    /// A preview, as the bytes of an image file.
    pub picture: Option<Arc<[u8]>>,
}

impl Tile {
    pub fn is_screen(&self) -> bool {
        matches!(self.source, ScreenSource::Display(_))
    }
}

/// The tiles for `found`, each with its title, without this app's window.
/// Windows with the same title cannot be told apart when capturing: only the
/// first one is offered.
pub fn tiles(found: &[Shareable]) -> Vec<Tile> {
    let mut tiles: Vec<Tile> = Vec::new();
    let screens = |s: &&Shareable| matches!(s, Shareable::Screen { .. });
    let alone = found.iter().filter(screens).count() == 1;
    for shareable in found {
        let (source, title) = match shareable {
            Shareable::Screen { source, .. } if alone => (source, "Entire screen".to_owned()),
            Shareable::Screen { source, .. } => (source, format!("Screen {}", tiles.len() + 1)),
            Shareable::Window { source, title } if title != TITLE => (source, title.clone()),
            _ => continue,
        };
        if tiles.iter().all(|t| t.source != *source) {
            tiles.push(Tile {
                source: source.clone(),
                title,
                picture: None,
            });
        }
    }
    tiles
}

/// What a session sends.
#[derive(Debug, Clone, PartialEq)]
pub enum What {
    Video(PathBuf),
    Audio(PathBuf),
    /// A screen or a window, and its title.
    Screen(ScreenSource, String),
}

impl What {
    pub const VIDEO: &'static [&'static str] = &[
        "mp4", "mkv", "mov", "avi", "webm", "m4v", "ts", "m2ts", "wmv", "flv", "mpg", "mpeg",
        "ogv", "3gp",
    ];
    pub const AUDIO: &'static [&'static str] = &[
        "mp3", "m4a", "aac", "flac", "wav", "ogg", "oga", "opus", "wma", "aif", "aiff", "mka",
    ];

    /// A file dropped onto the window: one with sound only gets a title card.
    pub fn file(path: PathBuf) -> What {
        let extension = path.extension().unwrap_or_default().to_ascii_lowercase();
        if What::AUDIO.iter().any(|a| extension == *a) {
            What::Audio(path)
        } else {
            What::Video(path)
        }
    }

    pub fn title(&self) -> String {
        match self {
            What::Video(p) | What::Audio(p) => {
                let name = p.file_stem().unwrap_or(p.as_os_str());
                name.to_string_lossy().into_owned()
            }
            What::Screen(_, title) => title.clone(),
        }
    }

    fn job(&self) -> Job {
        match self {
            What::Video(p) => Job::Video(p.clone()),
            What::Audio(p) => Job::Audio(p.clone()),
            What::Screen(source, _) => Job::Screen(source.clone()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Connecting,
    Playing,
    Reconnecting,
    Stopping,
}

pub struct Session {
    pub what: What,
    pub to: Receiver,
    pub phase: Phase,
    pub rates: Rates,
    health: Health,
    pub details: bool,
    /// Seconds spent connecting.
    waiting: u32,
}

impl Session {
    pub fn new(what: What, to: Receiver) -> Session {
        Session {
            what,
            to,
            phase: Phase::Connecting,
            rates: Rates::default(),
            health: Health::default(),
            details: false,
            waiting: 0,
        }
    }

    /// What happens, in one line.
    pub fn headline(&self) -> String {
        let to = &self.to.name;
        match (self.phase, &self.what) {
            (Phase::Connecting, _) => format!("Connecting to {to}"),
            (Phase::Reconnecting, _) => format!("Reconnecting to {to}"),
            (Phase::Stopping, _) => "Stopping".to_owned(),
            (Phase::Playing, What::Screen(..)) => format!("Sharing to {to}"),
            (Phase::Playing, _) => format!("Playing on {to}"),
        }
    }

    /// How it goes, or what it waits for.
    pub fn status(&self) -> &'static str {
        match self.phase {
            Phase::Connecting if self.waiting >= CONNECT_PATIENCE => {
                "This takes longer than usual. If Windows asks whether CrabPlay may use the \
                 network, allow it."
            }
            Phase::Connecting => "Waiting for it to answer",
            Phase::Reconnecting => "The connection was lost. It goes on as soon as it is back.",
            Phase::Stopping => "",
            Phase::Playing if self.health.slow => "The network is slow. Some pictures are skipped.",
            Phase::Playing => "Running smoothly",
        }
    }

    pub fn slow(&self) -> bool {
        self.phase == Phase::Playing && self.health.slow
    }
}

/// Whether the pictures get through. One bad second does not change it, and
/// neither does one good one.
#[derive(Default)]
struct Health {
    trouble: u8,
    slow: bool,
}

impl Health {
    fn update(&mut self, rates: &Rates) {
        /// The share of the pictures that may get lost unnoticed.
        const FINE: f64 = 0.05;
        let lost = rates.dropped as f64;
        if lost > FINE * (lost + rates.fps) {
            self.trouble = (self.trouble + 3).min(9);
        } else {
            self.trouble = self.trouble.saturating_sub(1);
        }
        self.slow = self.trouble > if self.slow { 0 } else { 3 };
    }
}

/// Why the last session is over, until the user has seen it.
pub struct Notice {
    pub failure: Failure,
    pub what: What,
    pub to: Receiver,
    pub details: bool,
}

/// What a dialog asks for.
pub enum Prompt {
    Pin {
        receiver: String,
        text: String,
        /// Dropping it gives up.
        answer: mpsc::Sender<String>,
    },
    Address {
        text: String,
    },
}

impl Prompt {
    /// The text as typed, without what cannot be meant.
    pub fn edit(&mut self, typed: &str) {
        match self {
            Prompt::Pin { text, .. } => {
                *text = typed
                    .chars()
                    .filter(char::is_ascii_digit)
                    .take(16)
                    .collect();
            }
            Prompt::Address { text } => *text = typed.to_owned(),
        }
    }

    pub fn complete(&self) -> bool {
        match self {
            Prompt::Pin { text, .. } => !text.is_empty(),
            Prompt::Address { text } => address(text).is_some(),
        }
    }
}

/// An IP address, with a port or without.
fn address(text: &str) -> Option<&str> {
    let text = text.trim();
    let valid = text.parse::<IpAddr>().is_ok() || text.parse::<SocketAddr>().is_ok();
    valid.then_some(text)
}

impl State {
    pub fn new(settings: Settings) -> State {
        let mut state = State {
            page: Page::Home,
            width: 480.0,
            settings,
            receivers: Vec::new(),
            selected: None,
            settled: false,
            searching: 0,
            search_error: None,
            ffmpeg: true,
            tiles: None,
            chosen: None,
            session: None,
            notice: None,
            prompt: None,
        };
        state.show(Vec::new());
        state
    }

    /// A second passed.
    pub fn tick(&mut self) {
        if let Some(s) = &mut self.session {
            if s.phase == Phase::Connecting && self.prompt.is_none() {
                s.waiting += 1;
            }
        } else if self.receivers.is_empty() {
            self.searching += 1;
        } else {
            self.searching = 0;
        }
    }

    /// Whether to say what may keep receivers from being found.
    pub fn needs_help(&self) -> bool {
        self.searching >= PATIENCE
    }

    // Receivers.

    /// Discovery's current list.
    pub fn found(&mut self, devices: Vec<Device>) {
        self.show(devices.into_iter().filter_map(Receiver::found).collect());
    }

    /// Lists `found` and the one with an address. The user's selection stays.
    /// Before there is one, the receiver used last is selected as soon as it
    /// is there, and any other one until then.
    pub fn show(&mut self, mut found: Vec<Receiver>) {
        found.sort_by_key(|r| r.name.to_lowercase());
        found.extend(self.settings.address.as_deref().map(|address| Receiver {
            added: true,
            ..Receiver::new(address, None)
        }));
        let there = |name: &Option<String>| {
            let mut names = found.iter().map(|r| &r.name);
            names.find(|n| Some(*n) == name.as_ref()).cloned()
        };
        let (shown, last) = (there(&self.selected), there(&self.settings.receiver));
        self.selected = if self.settled {
            shown.or(last)
        } else {
            last.or(shown)
        }
        .or_else(|| found.first().map(|r| r.name.clone()));
        self.receivers = found;
    }

    pub fn select(&mut self, index: usize) {
        if let Some(r) = self.receivers.get(index) {
            self.selected = Some(r.name.clone());
            self.settled = true;
        }
    }

    pub fn selected_index(&self) -> Option<usize> {
        let mut names = self.receivers.iter().map(|r| &r.name);
        names.position(|n| Some(n) == self.selected.as_ref())
    }

    /// The receiver to send to, if anything can be sent now.
    pub fn ready(&self) -> Option<&Receiver> {
        self.selected_index()
            .filter(|_| self.ffmpeg && self.session.is_none())
            .map(|i| &self.receivers[i])
    }

    /// The user is about to send something: the selection must not move
    /// while a dialog is open.
    pub fn settle(&mut self) {
        self.settled = true;
    }

    /// Takes the address the user typed.
    pub fn accept_address(&mut self) {
        let Some(Prompt::Address { text }) = self.prompt.take() else {
            return;
        };
        if let Some(address) = address(&text) {
            self.replace_address(Some(address.to_owned()));
            self.select(self.receivers.len() - 1);
        }
    }

    pub fn replace_address(&mut self, address: Option<String>) {
        let mut found = std::mem::take(&mut self.receivers);
        found.retain(|r| !r.added);
        self.settings.address = address;
        self.show(found);
    }

    // What to share.

    pub fn offer(&mut self, tiles: Vec<Tile>) {
        let there = tiles
            .iter()
            .any(|t| Some(&t.source) == self.chosen.as_ref());
        if !there {
            self.chosen = tiles.first().map(|t| t.source.clone());
        }
        self.tiles = Some(tiles);
    }

    pub fn chosen_tile(&self) -> Option<&Tile> {
        let mut tiles = self.tiles.iter().flatten();
        tiles.find(|t| Some(&t.source) == self.chosen.as_ref())
    }

    // Sessions.

    /// Shows a session that sends `what` to `to`; the caller starts it with
    /// what this returns.
    pub fn begin(&mut self, what: What, to: Receiver) -> (Job, Options, bool) {
        use crabplay_core::Encoder;
        use std::time::Duration;

        self.page = Page::Home;
        self.notice = None;
        self.tiles = None;
        self.settled = true;
        self.settings.receiver = Some(to.name.clone());
        let s = &self.settings;

        let mut options = to.options();
        if !s.hardware_encoding {
            options = options.encoder(Encoder::X264);
        }
        if let Some(ms) = s.delay {
            options = options.latency(Duration::from_millis(ms.into()));
        }
        let screen = matches!(what, What::Screen(..));
        if screen {
            options = options.fps(s.frame_rate);
        }
        if let (Some((width, height)), false) = (s.resolution, matches!(what, What::Audio(_))) {
            options = options.size(width, height);
        }
        // ffmpeg cannot record the computer's sound on Windows; the window
        // says so before.
        let sound = s.sound && !screen;
        let job = what.job();
        self.session = Some(Session::new(what, to));
        (job, options, sound)
    }

    pub fn stopping(&mut self) {
        self.prompt = None;
        if let Some(s) = &mut self.session {
            s.phase = Phase::Stopping;
        }
    }

    /// What the running session reports.
    pub fn handle(&mut self, msg: Msg) {
        let Some(session) = &mut self.session else {
            return;
        };
        let stopping = session.phase == Phase::Stopping;
        match msg {
            Msg::Ended(failure) => {
                self.prompt = None;
                let session = self.session.take();
                self.notice = failure.zip(session).map(|(failure, s)| Notice {
                    failure,
                    what: s.what,
                    to: s.to,
                    details: false,
                });
            }
            _ if stopping => {}
            Msg::Playing => session.phase = Phase::Playing,
            Msg::Reconnecting => session.phase = Phase::Reconnecting,
            Msg::Rates(rates) => {
                session.rates = rates;
                session.health.update(&rates);
            }
            Msg::Pin(receiver, answer) => {
                self.prompt = Some(Prompt::Pin {
                    receiver,
                    text: String::new(),
                    answer,
                });
            }
            Msg::NoSound => {}
        }
    }
}

/// How wide equal items are that fill a row `width` wide with `gap` between
/// them: as many as there is room for at `min`, or one.
pub fn item_width(width: f64, min: f64, gap: f64) -> f64 {
    let n = ((width + gap) / (min + gap)).floor().max(1.0);
    ((width + gap) / n - gap).floor()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn receiver(name: &str) -> Receiver {
        Receiver::new(name, None)
    }

    fn state(names: &[&str], last: Option<&str>) -> State {
        let mut s = State::new(Settings {
            receiver: last.map(str::to_owned),
            ..Settings::default()
        });
        s.show(names.iter().map(|n| receiver(n)).collect());
        s
    }

    fn failure() -> Failure {
        Failure {
            title: "t".into(),
            hint: "h".into(),
            detail: "d".into(),
        }
    }

    #[test]
    fn the_selection_does_not_change_under_the_user() {
        // The one used last is off: another one is selected until it comes.
        let mut s = state(&["Bedroom"], Some("Living Room"));
        assert_eq!(s.selected.as_deref(), Some("Bedroom"));
        let all = || ["Living Room", "attic", "Bedroom"].map(receiver).to_vec();
        s.show(all());
        assert_eq!(s.selected_index(), Some(2));
        assert_eq!(s.receivers[0].name, "attic");
        // Unless the user did something.
        let mut s = state(&["Bedroom"], Some("Living Room"));
        s.select(0);
        s.show(all());
        assert_eq!(s.selected.as_deref(), Some("Bedroom"));
        s.show(Vec::new());
        assert_eq!(s.selected_index(), None);
        assert!(s.ready().is_none());
    }

    #[test]
    fn an_address_is_listed_and_can_be_removed() {
        let mut s = State::new(Settings::default());
        s.prompt = Some(Prompt::Address {
            text: " 10.0.0.7 ".into(),
        });
        assert!(s.prompt.as_ref().unwrap().complete());
        s.accept_address();
        assert_eq!(s.ready().unwrap().name, "10.0.0.7");
        assert_eq!(s.settings.address.as_deref(), Some("10.0.0.7"));
        s.replace_address(None);
        assert!(s.receivers.is_empty() && s.settings.address.is_none());

        for good in [
            "192.168.1.20",
            "192.168.1.20:7000",
            "fe80::1",
            "[fe80::1]:7000",
        ] {
            assert!(address(good).is_some(), "{good}");
        }
        for bad in ["", "tv", "192.168.1", "192.168.1.20:", "300.1.1.1"] {
            assert!(address(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn notes() {
        assert_eq!(note(true, false, false), Some("Needs a PIN"));
        assert_eq!(note(true, false, true), None);
        assert_eq!(note(false, false, false), None);
        assert!(note(false, true, false).unwrap().contains("Password"));
    }

    #[test]
    fn help_comes_after_a_while_and_goes_with_the_first_receiver() {
        let mut s = State::new(Settings::default());
        for _ in 0..PATIENCE {
            assert!(!s.needs_help());
            s.tick();
        }
        assert!(s.needs_help());
        s.show(vec![receiver("TV")]);
        s.tick();
        assert!(!s.needs_help());
    }

    #[test]
    fn a_session_from_start_to_failure() {
        let mut s = state(&["TV"], None);
        let what = What::Video("/films/Holiday.mp4".into());
        let tv = s.ready().unwrap().clone();
        let (_, _, sound) = s.begin(what.clone(), tv);
        assert!(sound);
        assert!(s.ready().is_none(), "one at a time");
        assert_eq!(s.settings.receiver.as_deref(), Some("TV"));
        let headline = |s: &State| s.session.as_ref().unwrap().headline();
        assert_eq!(headline(&s), "Connecting to TV");

        let (answer, pin) = mpsc::channel();
        s.handle(Msg::Pin("TV".into(), answer));
        let prompt = s.prompt.as_mut().unwrap();
        assert!(!prompt.complete());
        prompt.edit("12 34a56");
        assert!(matches!(prompt, Prompt::Pin { text, .. } if text == "123456"));
        s.prompt = None;
        assert!(pin.recv().is_err(), "closing it gives up");

        s.handle(Msg::Playing);
        assert_eq!(headline(&s), "Playing on TV");
        s.handle(Msg::Reconnecting);
        assert_eq!(headline(&s), "Reconnecting to TV");
        s.handle(Msg::Ended(Some(failure())));
        assert!(s.session.is_none());
        assert_eq!(s.notice.as_ref().unwrap().what, what);
        // Trying again clears it.
        let n = s.notice.take().unwrap();
        s.begin(n.what, n.to);
        assert!(s.notice.is_none());
    }

    #[test]
    fn stopping_is_quiet() {
        let mut s = state(&["TV"], None);
        let tv = s.ready().unwrap().clone();
        let screen = What::Screen(ScreenSource::Display(1), "Entire screen".into());
        let (_, _, sound) = s.begin(screen, tv);
        assert!(!sound, "there is none for screens");
        s.stopping();
        s.handle(Msg::Playing);
        assert_eq!(s.session.as_ref().unwrap().phase, Phase::Stopping);
        let (answer, _pin) = mpsc::channel();
        s.handle(Msg::Pin("TV".into(), answer));
        assert!(s.prompt.is_none());
        s.handle(Msg::Ended(None));
        assert!(s.session.is_none() && s.notice.is_none());
    }

    #[test]
    fn one_bad_second_is_no_slow_network() {
        let second = |fps, dropped| Rates {
            fps,
            dropped,
            ..Rates::default()
        };
        let mut h = Health::default();
        h.update(&second(60.0, 0));
        h.update(&second(40.0, 20));
        assert!(!h.slow);
        h.update(&second(40.0, 20));
        assert!(h.slow);
        h.update(&second(60.0, 1));
        assert!(h.slow, "not yet over");
        for _ in 0..8 {
            h.update(&second(60.0, 1));
        }
        assert!(!h.slow);
    }

    #[test]
    fn dropped_files() {
        assert!(matches!(What::file("a/b.MP3".into()), What::Audio(_)));
        assert!(matches!(What::file("a/b.mkv".into()), What::Video(_)));
        assert!(matches!(What::file("a/noise".into()), What::Video(_)));
        assert_eq!(
            What::file("a/Tom & Jerry.mkv".into()).title(),
            "Tom & Jerry"
        );
    }

    #[test]
    fn what_can_be_shared() {
        let screen = |n| Shareable::Screen {
            source: ScreenSource::Display(n),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let window = |title: &str| Shareable::Window {
            source: ScreenSource::Window(title.into()),
            title: title.into(),
        };
        let titles = |found: &[Shareable]| -> Vec<String> {
            tiles(found).into_iter().map(|t| t.title).collect()
        };
        let found = [
            screen(1),
            window("Mail"),
            window(TITLE),
            window("Notes"),
            window("Mail"),
        ];
        assert_eq!(titles(&found), ["Entire screen", "Mail", "Notes"]);
        assert_eq!(titles(&[screen(1), screen(2)]), ["Screen 1", "Screen 2"]);
    }

    #[test]
    fn the_chosen_tile_stays_while_it_is_there() {
        let tile = |source: ScreenSource| Tile {
            source,
            title: "x".into(),
            picture: None,
        };
        let screen = tile(ScreenSource::Display(1));
        let window = tile(ScreenSource::Window("Mail".into()));
        let mut s = State::new(Settings::default());
        s.offer(vec![screen.clone(), window.clone()]);
        assert_eq!(s.chosen_tile(), Some(&screen));
        s.chosen = Some(window.source.clone());
        s.offer(vec![screen.clone(), window.clone()]);
        assert_eq!(s.chosen_tile(), Some(&window), "stays");
        // It was closed.
        s.offer(vec![screen.clone()]);
        assert_eq!(s.chosen_tile(), Some(&screen));
    }

    #[test]
    fn items_fill_the_row() {
        assert_eq!(item_width(292.0, 143.0, 4.0), 144.0);
        assert_eq!(item_width(432.0, 143.0, 4.0), 214.0);
        assert_eq!(item_width(512.0, 143.0, 4.0), 168.0);
        assert_eq!(item_width(100.0, 143.0, 4.0), 100.0);
        assert_eq!(item_width(432.0, f64::INFINITY, 4.0), 432.0);
    }
}
