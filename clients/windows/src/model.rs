//! What the window shows, and how that changes. No window and no network
//! here: [`State`] is told what happened.

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use crabplay_client::{Failure, Job, Msg, Rates, Reason};
use crabplay_core::{Device, Kind, Need, Options, ScreenSource, Shareable};

use crate::settings::{Added, Settings};
use crate::text::{t, with};

/// The name of the app.
pub const TITLE: &str = "CrabPlay";

/// How many seconds nothing is found before the window offers help, and
/// before it stops waiting for the receiver used last.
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
    pub size: (f64, f64),
    pub look: Look,
    /// There is more below what the page shows.
    pub more_below: bool,
    pub settings: Settings,
    /// What discovery found.
    found: Vec<Receiver>,
    /// Those to choose from: the found ones, the added ones, and the chosen
    /// one even when it is away.
    pub receivers: Vec<Receiver>,
    pub chosen: Option<Receiver>,
    /// Seconds without any found receiver.
    searching: u32,
    /// Seconds without a chosen one.
    undecided: u32,
    /// The user did something.
    pub touched: bool,
    /// Why there is no discovery.
    pub search_error: Option<String>,
    pub ffmpeg: Ffmpeg,
    /// What can be shared; `None` until that is known.
    pub tiles: Option<Vec<Tile>>,
    pub chosen_tile: Option<Tile>,
    /// The previews of all there was since the page opened: a window that is
    /// minimized comes back.
    pictures: Vec<(ScreenSource, Option<Area>, Arc<[u8]>)>,
    /// Replaces the pages while there is one.
    pub session: Option<Session>,
    pub notice: Option<Notice>,
    pub prompt: Option<Prompt>,
}

/// How the user wants Windows to look.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Look {
    pub dark: bool,
    pub high_contrast: bool,
    /// From 1 to 2.25.
    pub text_scale: f64,
}

impl Look {
    /// The height of a line of text. WinUI makes small text grow more than
    /// large text.
    pub fn line(&self, size: f64) -> f64 {
        const LINE: f64 = 1.33;
        let growth = (18.0 - std::f64::consts::E * size.ln()).max(0.0);
        ((size + growth * (self.text_scale - 1.0)) * LINE).round()
    }
}

/// Whether ffmpeg is there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ffmpeg {
    Ready,
    Missing,
    Installing,
    /// It could not be installed.
    Failed {
        why: String,
        details: bool,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Receiver {
    /// The [`id`](Receiver::id), and what else it may have been remembered by.
    ids: Vec<String>,
    pub name: String,
    /// What to know before choosing it.
    pub note: Option<Note>,
    /// `None`: the id is the address.
    device: Option<Box<Device>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Note {
    NeedsPin,
    /// The core cannot give one.
    NeedsPassword,
    /// The user did, and can take it back.
    Added,
    /// It was chosen, and is gone.
    Away,
    /// Its address: another one has the same name.
    At(String),
}

impl Note {
    pub fn text(&self) -> &str {
        match self {
            Note::NeedsPin => t().needs_pin,
            Note::NeedsPassword => t().needs_password,
            Note::Added => t().added_by_address,
            Note::Away => t().not_there_now,
            Note::At(address) => address,
        }
    }
}

impl Receiver {
    /// One that is known by its address, or a made-up one.
    pub fn new(id: &str, name: &str, note: Option<Note>) -> Receiver {
        Receiver {
            ids: vec![id.to_owned()],
            name: name.to_owned(),
            note,
            device: None,
        }
    }

    /// `None` when it takes no pictures.
    fn found(device: Device) -> Option<Receiver> {
        if device.protocols(Kind::Video).is_empty() {
            return None;
        }
        Some(Receiver {
            ids: device.ids(),
            name: device.name.clone(),
            note: device.needs(Kind::Video).and_then(|need| match need {
                Need::Pin => Some(Note::NeedsPin),
                Need::Password => Some(Note::NeedsPassword),
                // Windows has its own Miracast for these.
                Need::WifiDirect => None,
            }),
            device: Some(Box::new(device)),
        })
    }

    /// Tells it from others of the same name, now and in the next run.
    pub fn id(&self) -> &str {
        &self.ids[0]
    }

    /// Whether `id` is, or once was, its [`id`](Receiver::id).
    fn is(&self, id: &str) -> bool {
        self.ids.iter().any(|i| i == id)
    }

    /// Whether something can be sent to it now.
    pub fn usable(&self) -> bool {
        !matches!(self.note, Some(Note::NeedsPassword | Note::Away))
    }

    /// Whether the user gave its address, and `address` is it.
    fn has(&self, address: &str) -> bool {
        let addresses = self.device.iter().flat_map(|d| &d.addresses);
        ip(address).is_some_and(|ip| addresses.into_iter().any(|a| *a == ip))
    }

    fn options(&self) -> Options {
        match &self.device {
            Some(device) => Options::new().to_device(device),
            None => Options::new().to(self.id()),
        }
    }
}

/// A screen or a window that can be shared.
#[derive(Debug, Clone, PartialEq)]
pub struct Tile {
    pub source: ScreenSource,
    pub title: String,
    /// A preview, as the bytes of an image file.
    pub picture: Option<Arc<[u8]>>,
    /// Where a screen is on the desktop. Screens are only counted: without
    /// this, unplugging one would make another one take its place.
    area: Option<Area>,
}

/// The left and top edge, the width and the height.
type Area = (i32, i32, u32, u32);

fn area(of: &Shareable) -> Option<Area> {
    match of {
        Shareable::Screen {
            x,
            y,
            width,
            height,
            ..
        } => Some((*x, *y, *width, *height)),
        _ => None,
    }
}

impl Tile {
    pub fn is_screen(&self) -> bool {
        self.area.is_some()
    }

    /// Whether it is the same screen or window. Titles change.
    pub fn is(&self, other: &Tile) -> bool {
        self.source == other.source && self.area == other.area
    }
}

/// The tiles for `found`, each with its title, without the window `own`.
pub fn tiles(found: &[Shareable], own: &ScreenSource) -> Vec<Tile> {
    let screens = |s: &&Shareable| matches!(s, Shareable::Screen { .. });
    let alone = found.iter().filter(screens).count() == 1;
    let numbered = found.iter().zip(1..);
    numbered
        .filter(|(s, _)| s.source() != own)
        .filter_map(|(shareable, n)| {
            let title = match shareable {
                Shareable::Screen { .. } if alone => t().entire_screen.to_owned(),
                Shareable::Screen { .. } => with(t().screen_number, &n.to_string()),
                Shareable::Window { title, .. } => title.clone(),
                _ => return None,
            };
            Some(Tile {
                source: shareable.source().clone(),
                title,
                picture: None,
                area: area(shareable),
            })
        })
        .collect()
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
    since: Instant,
    /// Seconds spent connecting.
    waiting: u32,
    /// The user has entered a PIN.
    answered: bool,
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
            since: Instant::now(),
            waiting: 0,
            answered: false,
        }
    }

    /// Whether a click may still be the second one of a double click that
    /// started this: the button that stops it is where the other one was.
    pub fn just_started(&self, double_click: Duration) -> bool {
        self.since.elapsed() < double_click
    }

    /// What happens, in one line.
    pub fn headline(&self) -> String {
        let text = match (self.phase, &self.what) {
            (Phase::Connecting, _) => t().connecting,
            (Phase::Reconnecting, _) => t().reconnecting,
            (Phase::Stopping, _) => t().stopping,
            (Phase::Playing, What::Screen(..)) => t().sharing,
            (Phase::Playing, _) => t().playing,
        };
        with(text, &self.to.name)
    }

    /// How it goes, or what it waits for.
    pub fn status(&self) -> String {
        match self.phase {
            Phase::Connecting if self.waiting >= CONNECT_PATIENCE => t().waiting_long.to_owned(),
            Phase::Connecting => with(t().waiting, &self.to.name),
            Phase::Reconnecting => t().connection_lost.to_owned(),
            Phase::Stopping => String::new(),
            Phase::Playing if self.rates.lowered => t().lowered.to_owned(),
            Phase::Playing if self.health.slow => t().slow.to_owned(),
            Phase::Playing => t().smooth.to_owned(),
        }
    }

    /// Whether the status is something to worry about.
    pub fn troubled(&self) -> bool {
        match self.phase {
            Phase::Playing => self.rates.lowered || self.health.slow,
            Phase::Reconnecting => true,
            Phase::Connecting | Phase::Stopping => false,
        }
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
    pub title: String,
    pub hint: &'static str,
    /// The technical message, if there is one.
    pub detail: String,
    /// Something went wrong; otherwise the receiver ended it.
    pub error: bool,
    pub what: What,
    pub to: Receiver,
    pub details: bool,
}

/// What happened, and what the user can do about it.
fn explain(reason: Reason, receiver: &str) -> (String, &'static str) {
    let t = t();
    let (title, hint) = match reason {
        Reason::ReceiverLeft => (t.receiver_left, t.receiver_left_hint),
        Reason::NoAnswer => (t.no_answer, t.no_answer_hint),
        Reason::ConnectionLost => (t.connection_over, t.connection_over_hint),
        Reason::PairingFailed => (t.pairing_failed, t.pairing_failed_hint),
        Reason::PairingLost => (t.pairing_lost, t.pairing_lost_hint),
        Reason::Refused => (t.refused, t.refused_hint),
        Reason::Blocked => (t.blocked, t.blocked_hint),
        Reason::Taken => (t.taken, t.taken_hint),
        Reason::NotPlayable => (t.not_playable, t.not_playable_hint),
        Reason::WifiDirectFailed => (t.direct_failed, t.direct_failed_hint),
        Reason::ReceiverUnsupported => (t.receiver_cannot, t.receiver_cannot_hint),
        Reason::ComputerUnsupported => (t.computer_cannot, t.computer_cannot_hint),
        Reason::NoCapture => (t.no_capture, t.no_capture_hint),
        Reason::CaptureLost => (t.capture_lost, t.capture_lost_hint),
        Reason::FfmpegMissing => (t.ffmpeg_needed, t.ffmpeg_why),
        Reason::FileMissing => (t.file_missing, t.file_missing_hint),
        Reason::NoVideo => (t.no_video, t.no_video_hint),
        Reason::Other => (t.other, t.other_hint),
    };
    (with(title, receiver), hint)
}

/// What a dialog asks for.
pub enum Prompt {
    Pin {
        receiver: String,
        text: String,
        /// The one before was not right.
        again: bool,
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

/// Something for a screen reader to say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Announcement {
    pub text: String,
    /// It must not get lost.
    pub important: bool,
}

/// An IP address, with a port or without.
fn address(text: &str) -> Option<&str> {
    let text = text.trim();
    ip(text).map(|_| text)
}

fn ip(address: &str) -> Option<IpAddr> {
    let with_port = |a: &str| a.parse::<SocketAddr>().map(|a| a.ip());
    address.parse().or_else(|_| with_port(address)).ok()
}

impl State {
    pub fn new(settings: Settings, ffmpeg: Ffmpeg) -> State {
        let mut state = State {
            page: Page::Home,
            size: (480.0, 640.0),
            look: Look {
                dark: false,
                high_contrast: false,
                text_scale: 1.0,
            },
            more_below: false,
            settings,
            found: Vec::new(),
            receivers: Vec::new(),
            chosen: None,
            searching: 0,
            undecided: 0,
            touched: false,
            search_error: None,
            ffmpeg,
            tiles: None,
            chosen_tile: None,
            pictures: Vec::new(),
            session: None,
            notice: None,
            prompt: None,
        };
        state.list();
        state
    }

    /// A second passed.
    pub fn tick(&mut self) {
        let count = |on: bool, seconds: u32| if on { seconds + 1 } else { 0 };
        if let Some(s) = &mut self.session {
            if s.phase == Phase::Connecting && self.prompt.is_none() {
                s.waiting += 1;
            }
            return;
        }
        self.searching = count(self.found.is_empty(), self.searching);
        self.undecided = count(self.chosen.is_none(), self.undecided);
        if self.undecided == PATIENCE {
            self.list();
        }
    }

    /// Whether nothing was found so far.
    pub fn is_searching(&self) -> bool {
        self.found.is_empty()
    }

    /// Whether to say what may keep receivers from being found.
    pub fn needs_help(&self) -> bool {
        self.searching >= PATIENCE
    }

    pub fn nothing_found(&self) -> &'static str {
        if self.receivers.is_empty() {
            t().nothing_found
        } else {
            t().nothing_else_found
        }
    }

    /// The title of the window, which the task bar shows.
    pub fn title(&self) -> String {
        match &self.session {
            Some(session) => format!("{} - {TITLE}", session.headline()),
            None => TITLE.to_owned(),
        }
    }

    /// Whether something waits for the user who may be elsewhere.
    pub fn wants_attention(&self) -> bool {
        matches!(self.prompt, Some(Prompt::Pin { .. })) || self.notice.is_some()
    }

    /// What a screen reader says when it changes. The keyboard is elsewhere
    /// then, or nowhere; dialogs speak for themselves.
    pub fn announcement(&self) -> Option<Announcement> {
        let (text, important) = if let Some(s) = &self.session {
            let worry = s.troubled() || s.waiting >= CONNECT_PATIENCE;
            let status = worry.then(|| format!(". {}", s.status()));
            (s.headline() + &status.unwrap_or_default(), false)
        } else if let Some(n) = &self.notice {
            (format!("{}. {}", n.title, n.hint), true)
        } else {
            let text = match self.ffmpeg {
                Ffmpeg::Missing => t().ffmpeg_needed,
                Ffmpeg::Installing => t().ffmpeg_installing,
                Ffmpeg::Failed { .. } => t().ffmpeg_failed,
                Ffmpeg::Ready if self.needs_help() => self.nothing_found(),
                Ffmpeg::Ready if self.is_searching() => t().searching,
                Ffmpeg::Ready => return None,
            };
            (text.to_owned(), false)
        };
        Some(Announcement { text, important })
    }

    /// The technical message on show, and whether the user wants to see it.
    pub fn detail(&mut self) -> Option<(&str, &mut bool)> {
        match (&mut self.notice, &mut self.ffmpeg) {
            (Some(n), _) => Some((&n.detail, &mut n.details)),
            (None, Ffmpeg::Failed { why, details }) => Some((why, details)),
            _ => None,
        }
    }

    // Receivers.

    /// Discovery's current list.
    pub fn found(&mut self, devices: Vec<Device>) {
        self.show(devices.into_iter().filter_map(Receiver::found).collect());
    }

    pub fn show(&mut self, found: Vec<Receiver>) {
        self.found = found;
        self.list();
    }

    /// Makes the list, by name. What the user chose stays chosen, even when
    /// it is away for a while: another receiver must never take its place.
    fn list(&mut self) {
        let mut list = self.found.clone();
        for a in &self.settings.added {
            let known = self.found.iter().find(|r| r.has(&a.address));
            if let Some(found) = known {
                // Chosen by its address before discovery found it.
                if self.chosen.as_ref().is_some_and(|c| c.is(&a.address)) {
                    self.chosen = Some(found.clone());
                }
            } else {
                let name = a.name.as_ref().unwrap_or(&a.address);
                list.push(Receiver::new(&a.address, name, Some(Note::Added)));
            }
        }
        if let Some(chosen) = &mut self.chosen {
            if let Some(there) = list.iter().find(|r| r.is(chosen.id())) {
                *chosen = there.clone();
            } else {
                chosen.note = Some(Note::Away);
                list.push(chosen.clone());
            }
        }
        let twins: Vec<bool> = list
            .iter()
            .map(|r| list.iter().filter(|o| o.name == r.name).count() > 1)
            .collect();
        for (r, twin) in list.iter_mut().zip(twins) {
            let address = r.device.as_ref().and_then(|d| d.addresses.first());
            if let (true, None, Some(address)) = (twin, &r.note, address) {
                r.note = Some(Note::At(address.to_string()));
            }
        }
        list.sort_by_cached_key(|r| {
            let useless = r.note == Some(Note::NeedsPassword);
            (useless, r.name.to_lowercase(), r.ids.clone())
        });
        self.receivers = list;
        if self.chosen.is_none() {
            self.chosen = self.obvious().cloned();
        }
    }

    /// The one to choose for the user: the one used last or, when that does
    /// not turn up or there is none, the only one.
    fn obvious(&self) -> Option<&Receiver> {
        let mut usable = self.receivers.iter().filter(|r| r.usable());
        let last = self.settings.receiver.as_ref();
        // One added by its address may be found by now.
        let is_last = |r: &&Receiver| last.is_some_and(|id| r.is(id) || r.has(id));
        if let Some(r) = usable.clone().find(is_last) {
            return Some(r);
        }
        let only = usable.next().filter(|_| usable.next().is_none());
        only.filter(|_| last.is_none() || self.undecided >= PATIENCE)
    }

    pub fn choose(&mut self, index: usize) {
        self.touched = true;
        if let Some(r) = self.receivers.get(index) {
            self.chosen = Some(r.clone());
        }
    }

    pub fn chosen_index(&self) -> Option<usize> {
        let chosen = self.chosen.as_ref()?;
        self.receivers.iter().position(|r| r.is(chosen.id()))
    }

    /// The receiver to send to, if anything can be sent now.
    pub fn ready(&self) -> Option<&Receiver> {
        let free = self.ffmpeg == Ffmpeg::Ready && self.session.is_none();
        self.chosen.as_ref().filter(|r| free && r.usable())
    }

    /// Takes the address the user typed, and returns it.
    pub fn accept_address(&mut self) -> Option<String> {
        let Prompt::Address { text } = self.prompt.take()? else {
            return None;
        };
        let address = address(&text)?.to_owned();
        self.add(&address);
        // Discovery may have found it already.
        let is = |r: &Receiver| r.is(&address) || r.has(&address);
        self.chosen = self.receivers.iter().find(|r| is(r)).cloned();
        Some(address)
    }

    pub fn add(&mut self, address: &str) {
        let added = &mut self.settings.added;
        if added.iter().all(|a| a.address != address) {
            added.push(Added {
                address: address.to_owned(),
                name: None,
            });
        }
        self.list();
    }

    /// What the receiver at `address` calls itself.
    pub fn name(&mut self, address: &str, name: String) {
        let mut added = self.settings.added.iter_mut();
        if let Some(a) = added.find(|a| a.address == address) {
            a.name = Some(name);
        }
        self.list();
    }

    pub fn forget(&mut self, address: &str) {
        self.settings.added.retain(|a| a.address != address);
        self.chosen = self.chosen.take().filter(|c| !c.is(address));
        self.list();
    }

    // What to share.

    /// Opens the page, with nothing on it yet.
    pub fn open(&mut self, page: Page) {
        self.touched = true;
        self.page = page;
        self.tiles = None;
        self.chosen_tile = None;
        self.pictures.clear();
    }

    /// What can be shared now. The first screen is chosen when the page
    /// opens. Never later: when the chosen window is closed, the user has to
    /// say what to show instead.
    pub fn offer(&mut self, mut tiles: Vec<Tile>) {
        for tile in &mut tiles {
            let mut pictures = self.pictures.iter();
            let its = pictures.find(|(of, area, _)| *of == tile.source && *area == tile.area);
            tile.picture = its.map(|(.., picture)| picture.clone());
        }
        self.chosen_tile = match (&self.tiles, &self.chosen_tile) {
            (None, _) => tiles.first().filter(|t| t.is_screen()).cloned(),
            (Some(_), Some(chosen)) => tiles.iter().find(|t| t.is(chosen)).cloned(),
            (Some(_), None) => None,
        };
        self.tiles = Some(tiles);
    }

    pub fn picture(&mut self, of: &Shareable, picture: Arc<[u8]>) {
        let (source, area) = (of.source(), area(of));
        let mut tiles = self.tiles.iter_mut().flatten();
        if let Some(tile) = tiles.find(|t| t.source == *source && t.area == area) {
            tile.picture = Some(picture.clone());
        }
        self.pictures.push((source.clone(), area, picture));
    }

    pub fn choose_tile(&mut self, source: &ScreenSource) {
        let mut tiles = self.tiles.iter().flatten();
        self.chosen_tile = tiles.find(|t| t.source == *source).cloned();
    }

    // Sessions.

    /// Shows a session that sends `what` to `to`; the caller starts it with
    /// what this returns.
    pub fn begin(&mut self, what: What, to: Receiver) -> (Job, Options, bool) {
        use crabplay_core::Encoder;

        self.open(Page::Home);
        self.notice = None;
        self.chosen = Some(to.clone());
        self.settings.receiver = Some(to.id().to_owned());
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
                // Without a word while the dialog was open: too late.
                let late = matches!(self.prompt, Some(Prompt::Pin { .. }));
                self.prompt = None;
                let Some(Session { what, to, .. }) = self.session.take() else {
                    return;
                };
                let error = |f: &Failure| f.reason != Reason::ReceiverLeft;
                let error = failure.as_ref().is_none_or(error);
                let ((title, hint), detail) = match failure {
                    Some(f) => (explain(f.reason, &to.name), f.detail),
                    None if late => {
                        let texts = (t().pin_late.to_owned(), t().pin_late_hint);
                        (texts, String::new())
                    }
                    None => return,
                };
                self.notice = Some(Notice {
                    title,
                    hint,
                    detail,
                    error,
                    what,
                    to,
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
                    again: std::mem::take(&mut session.answered),
                    answer,
                });
            }
            Msg::Paired => session.answered = false,
            Msg::NoSound | Msg::Asks | Msg::Playback(_) | Msg::Behind(_) => {}
        }
    }

    /// Sends the PIN the user typed. A wrong one makes the session ask again.
    pub fn answer_pin(&mut self) {
        if let Some(Prompt::Pin { text, answer, .. }) = self.prompt.take() {
            let _ = answer.send(text);
            if let Some(session) = &mut self.session {
                session.answered = true;
            }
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
        Receiver::new(&format!("id of {name}"), name, None)
    }

    fn state(names: &[&str], last: Option<&str>) -> State {
        let settings = Settings {
            receiver: last.map(|n| receiver(n).id().to_owned()),
            ..Settings::default()
        };
        let mut s = State::new(settings, Ffmpeg::Ready);
        s.show(names.iter().map(|n| receiver(n)).collect());
        s
    }

    fn chosen(s: &State) -> Option<&str> {
        s.chosen.as_ref().map(|r| r.name.as_str())
    }

    fn listed(s: &State) -> Vec<&str> {
        s.receivers.iter().map(|r| r.name.as_str()).collect()
    }

    fn wait(s: &mut State) {
        (0..PATIENCE).for_each(|_| s.tick());
    }

    #[test]
    fn chooses_only_what_is_obvious() {
        assert_eq!(chosen(&state(&["Attic", "Bedroom"], None)), None);
        assert_eq!(chosen(&state(&["Attic"], None)), Some("Attic"));
        let s = state(&["Attic", "Bedroom"], Some("Bedroom"));
        assert_eq!(chosen(&s), Some("Bedroom"));

        // The one used last gets some time to turn up.
        let mut s = state(&["Bedroom"], Some("Living Room"));
        assert_eq!(chosen(&s), None);
        wait(&mut s);
        assert_eq!(chosen(&s), Some("Bedroom"));
        // Now it is too late.
        s.show(vec![receiver("Bedroom"), receiver("Living Room")]);
        assert_eq!(chosen(&s), Some("Bedroom"));
    }

    #[test]
    fn no_other_receiver_takes_the_place_of_the_chosen_one() {
        let mut s = state(&["Kitchen", "Bedroom"], Some("Bedroom"));
        s.choose(1);
        assert_eq!(s.ready().unwrap().name, "Kitchen");
        // It does not answer for a while.
        s.show(vec![receiver("Bedroom")]);
        assert_eq!(listed(&s), ["Bedroom", "Kitchen"]);
        assert_eq!(s.receivers[1].note, Some(Note::Away));
        assert_eq!(chosen(&s), Some("Kitchen"));
        assert!(s.ready().is_none());
        wait(&mut s);
        assert_eq!(chosen(&s), Some("Kitchen"));
        s.show(vec![receiver("Bedroom"), receiver("Kitchen")]);
        assert_eq!(s.ready().unwrap().name, "Kitchen");
        // Its place in the list goes when another one is chosen.
        s.choose(0);
        s.show(vec![receiver("Bedroom")]);
        assert_eq!(listed(&s), ["Bedroom"]);
    }

    #[test]
    fn receivers_of_the_same_name_are_not_mixed_up() {
        let twin = |id: &str| Receiver::new(id, "TV", None);
        let mut s = State::new(Settings::default(), Ffmpeg::Ready);
        s.show(vec![twin("b"), twin("a")]);
        s.choose(1);
        assert_eq!(s.ready().unwrap().id(), "b");
        s.show(vec![twin("a"), twin("b")]);
        assert_eq!((s.ready().unwrap().id(), s.chosen_index()), ("b", Some(1)));
        s.show(vec![twin("a")]);
        assert!(s.ready().is_none());
    }

    #[test]
    fn a_receiver_is_found_by_what_it_was_remembered_by() {
        // An older version saved the device id.
        let ids = ["airplay:Bedroom", "cast:123", "AA:BB:CC:00:00:0A"];
        for last in ids {
            let mut bedroom = receiver("Bedroom");
            bedroom.ids = ids.map(str::to_owned).to_vec();
            let settings = Settings {
                receiver: Some(last.to_owned()),
                ..Settings::default()
            };
            let mut s = State::new(settings, Ffmpeg::Ready);
            s.show(vec![receiver("Attic"), bedroom]);
            assert_eq!(chosen(&s), Some("Bedroom"), "{last}");
            // It is chosen as well when that id is no longer the best one.
            s.receivers[1].ids.insert(0, "airplay:New".into());
            s.show(s.receivers.clone());
            assert_eq!(s.chosen.as_ref().unwrap().id(), "airplay:New");
        }
    }

    #[test]
    fn receivers_that_cannot_work_are_not_chosen() {
        let mut s = State::new(Settings::default(), Ffmpeg::Ready);
        let locked = Receiver::new("1", "Attic", Some(Note::NeedsPassword));
        s.show(vec![locked.clone()]);
        assert!(s.chosen.is_none());
        s.show(vec![locked, receiver("Bedroom")]);
        assert_eq!(listed(&s), ["Bedroom", "Attic"]);
        assert_eq!(chosen(&s), Some("Bedroom"));
        s.choose(1);
        assert!(s.ready().is_none());
    }

    #[test]
    fn an_added_receiver_does_not_end_the_search() {
        let mut s = State::new(Settings::default(), Ffmpeg::Ready);
        s.prompt = Some(Prompt::Address {
            text: " 10.0.0.7 ".into(),
        });
        assert!(s.prompt.as_ref().unwrap().complete());
        assert_eq!(s.accept_address().as_deref(), Some("10.0.0.7"));
        assert_eq!(s.ready().unwrap().name, "10.0.0.7");
        assert!(s.is_searching());
        wait(&mut s);
        assert!(s.needs_help());
        s.name("10.0.0.7", "Office".into());
        assert_eq!(chosen(&s), Some("Office"));
        assert_eq!(s.receivers[0].note, Some(Note::Added));
        s.add("10.0.0.7");
        assert_eq!(s.settings.added.len(), 1);
        s.forget("10.0.0.7");
        assert!(s.receivers.is_empty() && s.settings.added.is_empty() && s.chosen.is_none());
    }

    #[test]
    fn addresses() {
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
        assert_eq!(ip("192.168.1.20:7000"), ip("192.168.1.20"));
    }

    #[test]
    fn help_comes_after_a_while_and_goes_with_the_first_receiver() {
        let mut s = State::new(Settings::default(), Ffmpeg::Ready);
        s.tick();
        assert!(!s.needs_help());
        wait(&mut s);
        assert!(s.needs_help());
        s.show(vec![receiver("TV")]);
        s.tick();
        assert!(!s.needs_help());
    }

    fn failure(reason: Reason) -> Msg {
        Msg::Ended(Some(Failure {
            reason,
            title: String::new(),
            hint: String::new(),
            detail: "d".into(),
        }))
    }

    fn says(s: &State) -> String {
        s.announcement().map_or(String::new(), |a| a.text)
    }

    #[test]
    fn a_session_from_start_to_failure() {
        let mut s = state(&["TV"], None);
        let what = What::Video("/films/Holiday.mp4".into());
        let tv = s.ready().unwrap().clone();
        let (_, _, sound) = s.begin(what.clone(), tv);
        assert!(sound);
        assert!(s.ready().is_none(), "one at a time");
        assert_eq!(s.settings.receiver.as_deref(), Some("id of TV"));
        assert_eq!(says(&s), "Connecting to TV");
        assert_eq!(s.title(), "Connecting to TV - CrabPlay");
        s.handle(Msg::Playing);
        assert_eq!(says(&s), "Playing on TV");
        s.handle(Msg::Reconnecting);
        assert!(says(&s).starts_with("Reconnecting to TV. The connection was lost."));
        s.handle(failure(Reason::NoAnswer));
        assert!(s.session.is_none());
        assert_eq!(s.title(), "CrabPlay");
        let said = s.announcement().unwrap();
        assert!(said.important && said.text.starts_with("TV isn't responding. Make sure"));
        // Trying again clears it.
        let n = s.notice.take().unwrap();
        assert!(n.what == what && n.error && n.detail == "d");
        s.begin(n.what, n.to);
        assert!(s.notice.is_none());
        s.handle(failure(Reason::ReceiverLeft));
        assert!(!s.notice.as_ref().unwrap().error);
    }

    fn ask(s: &mut State) -> mpsc::Receiver<String> {
        let (answer, pin) = mpsc::channel();
        s.handle(Msg::Pin("TV".into(), answer));
        pin
    }

    #[test]
    fn a_wrong_pin_is_asked_for_again() {
        let mut s = state(&["TV"], None);
        let tv = s.ready().unwrap().clone();
        s.begin(What::Video("a.mp4".into()), tv);
        let again = |s: &State| matches!(s.prompt, Some(Prompt::Pin { again: true, .. }));

        let pin = ask(&mut s);
        assert!(!again(&s));
        let prompt = s.prompt.as_mut().unwrap();
        assert!(!prompt.complete());
        prompt.edit("12 34a56");
        s.answer_pin();
        assert_eq!(pin.recv().unwrap(), "123456");
        assert!(s.prompt.is_none());

        let pin = ask(&mut s);
        assert!(again(&s));
        s.prompt = None;
        assert!(pin.recv().is_err(), "closing it gives up");
    }

    #[test]
    fn a_pin_that_never_comes_is_explained() {
        let mut s = state(&["TV"], None);
        let tv = s.ready().unwrap().clone();
        s.begin(What::Video("a.mp4".into()), tv);
        let _pin = ask(&mut s);
        s.handle(Msg::Ended(None));
        assert!(s.prompt.is_none());
        assert_eq!(s.notice.unwrap().title, t().pin_late);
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
        let _pin = ask(&mut s);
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

    fn screen(n: u32) -> Shareable {
        Shareable::Screen {
            source: ScreenSource::Display(n),
            x: 1920 * n as i32,
            y: 0,
            width: 1920,
            height: 1080,
        }
    }

    fn window(id: u64, title: &str) -> Shareable {
        Shareable::Window {
            source: ScreenSource::WindowId(id),
            title: title.into(),
        }
    }

    /// Without a window of its own.
    fn all(found: &[Shareable]) -> Vec<Tile> {
        tiles(found, &ScreenSource::Main)
    }

    #[test]
    fn what_can_be_shared() {
        let found = [
            screen(1),
            window(1, "Mail"),
            window(2, TITLE),
            window(3, "Mail"),
        ];
        let titles: Vec<_> = tiles(&found, &ScreenSource::WindowId(2))
            .into_iter()
            .map(|t| t.title)
            .collect();
        assert_eq!(titles, ["Entire screen", "Mail", "Mail"]);
        let titles: Vec<_> = all(&[screen(1), screen(2)])
            .into_iter()
            .map(|t| t.title)
            .collect();
        assert_eq!(titles, ["Screen 1", "Screen 2"]);
    }

    #[test]
    fn nothing_else_is_shared_than_what_was_chosen() {
        let mail = ScreenSource::WindowId(7);
        let title = |s: &State| s.chosen_tile.as_ref().map(|t| t.title.clone());
        let mut s = State::new(Settings::default(), Ffmpeg::Ready);
        s.open(Page::Share);
        s.offer(all(&[screen(1), window(7, "Mail")]));
        assert_eq!(title(&s).as_deref(), Some("Entire screen"));
        s.choose_tile(&mail);
        s.picture(&window(7, "Mail"), [1, 2].into());
        // Another title, but the same window.
        s.offer(all(&[screen(1), window(8, "Mail"), window(7, "Mail (3)")]));
        assert_eq!(title(&s).as_deref(), Some("Mail (3)"));
        assert!(s.chosen_tile.as_ref().unwrap().picture.is_some());
        // It was closed: the user has to say what now.
        s.offer(all(&[screen(1), window(8, "Mail")]));
        assert_eq!(title(&s), None);
        s.offer(all(&[screen(1), window(7, "Mail")]));
        assert_eq!(title(&s), None);

        // The first of two screens was unplugged: the other one is now 1.
        let mut s = State::new(Settings::default(), Ffmpeg::Ready);
        s.offer(all(&[screen(1), screen(2)]));
        let mut left = screen(1);
        if let Shareable::Screen { x, .. } = &mut left {
            *x = 0;
        }
        s.offer(all(&[left]));
        assert_eq!(title(&s), None);
    }

    #[test]
    fn a_window_that_comes_back_still_has_its_picture() {
        let has = |s: &State| -> Vec<bool> {
            let tiles = s.tiles.iter().flatten();
            tiles.map(|t| t.picture.is_some()).collect()
        };
        let mut s = State::new(Settings::default(), Ffmpeg::Ready);
        s.open(Page::Share);
        let mail = window(7, "Mail");
        s.offer(all(&[screen(1), mail.clone()]));
        s.picture(&screen(1), [1].into());
        s.picture(&mail, [2].into());
        // Minimized, and restored.
        s.offer(all(&[screen(1)]));
        s.offer(all(&[screen(1), mail.clone()]));
        assert_eq!(has(&s), [true, true]);
        // Another screen is the first one now: the picture is not of it.
        let mut other = screen(1);
        if let Shareable::Screen { width, .. } = &mut other {
            *width = 1280;
        }
        s.offer(all(&[other.clone(), mail]));
        assert_eq!(has(&s), [false, true]);
        s.picture(&screen(1), [1].into());
        assert_eq!(has(&s), [false, true]);
        s.picture(&other, [3].into());
        assert_eq!(has(&s), [true, true]);
    }

    #[test]
    fn a_double_click_does_not_stop_what_it_started() {
        let mut s = state(&["TV"], None);
        let tv = s.ready().unwrap().clone();
        s.begin(What::Video("a.mp4".into()), tv);
        let session = s.session.unwrap();
        assert!(session.just_started(Duration::from_secs(60)));
        assert!(!session.just_started(Duration::ZERO));
    }

    #[test]
    fn lines_grow_with_the_text() {
        let mut look = State::new(Settings::default(), Ffmpeg::Ready).look;
        assert_eq!((look.line(14.0), look.line(12.0)), (19.0, 16.0));
        look.text_scale = 2.0;
        assert_eq!((look.line(14.0), look.line(12.0)), (33.0, 31.0));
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
