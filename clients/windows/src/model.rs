//! What the window shows, and how that changes. No window and no network
//! here: [`State`] is told what happened.

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use crabplay_client::{clock, Failure, Job, Msg, Rates, Reason};
use crabplay_core::{Device, Kind, Options, Protocol, Remote, ScreenSource, Shareable};

use crate::player::Player;
use crate::receiver::{Note, Receiver, KINDS};
use crate::settings::{Added, Settings};
use crate::text::{t, with};

/// The name of the app.
pub const TITLE: &str = "CrabPlay";

/// How many seconds nothing is found before the window offers help, and
/// before it stops waiting for the receiver used last.
const PATIENCE: u32 = 8;

/// The same for a receiver that takes long to answer.
const CONNECT_PATIENCE: u32 = 8;

/// The same for one that has to connect to this computer. It gives up some
/// seconds later, and Windows may be asking the user whether it may.
const FIREWALL_PATIENCE: u32 = 3;

/// How long a receiver that is behind may take to show the picture. By then
/// it is known how far, or never will be.
const BEGINS: Duration = Duration::from_secs(20);

/// Nobody minds to see less than that again.
const WORTH: Duration = Duration::from_secs(10);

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
    /// What answered at the added addresses; `None`: nothing does.
    answers: Vec<(String, Option<Receiver>)>,
    /// The methods chosen since discovery looked last.
    methods: Vec<(String, Option<Protocol>)>,
    pub chosen: Option<Receiver>,
    /// Seconds without any found receiver.
    searching: u32,
    /// Seconds without a chosen one.
    undecided: u32,
    /// The user did something.
    pub touched: bool,
    /// Why there is no discovery.
    pub search_error: Option<String>,
    /// Windows did not open its own wireless displays.
    pub nearby_failed: bool,
    pub ffmpeg: Ffmpeg,
    /// What can be shared; `None` until that is known.
    pub tiles: Option<Vec<Tile>>,
    pub chosen_tile: Option<Tile>,
    /// The previews of all there was since the page opened: a window that is
    /// minimized comes back.
    pictures: Vec<(ScreenSource, Option<Area>, Arc<[u8]>)>,
    /// Replaces the pages while there is one.
    pub session: Option<Session>,
    /// The mouse button is held, maybe on the slider.
    pub mouse_down: bool,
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

    pub fn kind(&self) -> Kind {
        match self {
            What::Video(_) => Kind::Video,
            What::Audio(_) => Kind::Audio,
            What::Screen(..) => Kind::Screen,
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
    /// Where in the file it began.
    from: Duration,
    /// The method that works, once it is connected.
    method: Option<Protocol>,
    pub phase: Phase,
    pub rates: Rates,
    health: Health,
    /// Instead of the rates, for a file that the receiver plays by itself.
    pub player: Option<Player>,
    /// Controls that file.
    pub remote: Remote,
    /// How much later than usual the picture is shown.
    behind: Option<Duration>,
    pub details: bool,
    since: Instant,
    /// Seconds spent connecting.
    waiting: u32,
    /// The receiver may be asking whether to allow this.
    asks: bool,
    /// The user has entered a PIN.
    answered: bool,
}

impl Session {
    pub fn new(what: What, to: Receiver, from: Duration) -> Session {
        Session {
            what,
            to,
            from,
            method: None,
            phase: Phase::Connecting,
            rates: Rates::default(),
            health: Health::default(),
            player: None,
            remote: Remote::new(),
            behind: None,
            details: false,
            since: Instant::now(),
            waiting: 0,
            asks: false,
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
        let paused = self.player.as_ref().is_some_and(Player::paused);
        let text = match (self.phase, &self.what) {
            (Phase::Connecting, _) => t().connecting,
            (Phase::Reconnecting, _) => t().reconnecting,
            (Phase::Stopping, _) => t().stopping,
            (Phase::Playing, What::Screen(..)) => t().sharing,
            (Phase::Playing, _) if paused => t().paused,
            (Phase::Playing, _) => t().playing,
        };
        with(text, &self.to.name)
    }

    /// How it goes, or what it waits for.
    pub fn status(&self) -> String {
        let text = match self.phase {
            Phase::Connecting => match (self.asks, self.may_be_cut_off()) {
                (true, true) => t().allow_long,
                (true, false) => t().allow,
                (false, true) if self.waiting >= CONNECT_PATIENCE => t().waiting_long,
                (false, true) => t().waiting_reach,
                (false, false) => t().waiting,
            },
            Phase::Reconnecting => t().connection_lost,
            Phase::Stopping => "",
            Phase::Playing => match &self.player {
                Some(player) if player.loading() => t().loading,
                Some(_) => "",
                None if self.is_starting() => {
                    // Now is when it connects to this computer.
                    return format!("{}\n{}", t().starting, t().starting_allow);
                }
                None if self.rates.lowered => t().lowered,
                None if self.health.slow => t().slow,
                None => return self.delay().unwrap_or(t().smooth.to_owned()),
            },
        };
        with(text, &self.to.name)
    }

    /// Whether it takes long enough to connect that Windows' firewall may be
    /// why.
    fn may_be_cut_off(&self) -> bool {
        let patience = match self.to.calls_back(self.what.kind()) {
            true => FIREWALL_PATIENCE,
            false => CONNECT_PATIENCE,
        };
        self.waiting >= patience
    }

    /// Whether the picture is on its way, but not to be seen yet: receivers
    /// that speak DLNA put some seconds of it aside first.
    pub fn is_starting(&self) -> bool {
        self.player.is_none()
            && self.method == Some(Protocol::Dlna)
            && self.behind.is_none()
            && self.rates.elapsed_ms < BEGINS.as_millis() as u64
    }

    /// How far the screen is behind, when that is much. Nobody notices with a
    /// film.
    fn delay(&self) -> Option<String> {
        let by = self.behind.filter(|_| self.what.kind() == Kind::Screen)?;
        Some(match by.as_secs_f64().round() as u64 {
            seconds @ 2.. => with(t().behind, &seconds.to_string()),
            _ => t().behind_one.to_owned(),
        })
    }

    /// How far a file is that is sent as a picture, there where it is seen.
    fn seen(&self) -> Option<Duration> {
        let sent = self.rates.position?;
        Some(sent.saturating_sub(self.behind.unwrap_or_default()))
    }

    /// How far the file is, or how long the screen is shared; `None` before
    /// anything is to be seen.
    pub fn clock(&self) -> Option<String> {
        if self.is_starting() || self.rates.elapsed_ms == 0 {
            return None;
        }
        Some(self.seen().map_or_else(|| self.rates.clock(), clock))
    }

    /// Where in the file another session can go on; `None`: at the beginning.
    fn place(&self) -> Option<Duration> {
        let at = match &self.player {
            Some(player) => player.place()?,
            None if self.is_starting() => self.from,
            None => self.seen().unwrap_or(self.from),
        };
        Some(at).filter(|at| *at >= WORTH)
    }

    /// Whether the user has to do something, or to know more than that all is
    /// well.
    pub fn needs_a_look(&self) -> bool {
        match self.phase {
            Phase::Connecting => self.asks || self.may_be_cut_off(),
            Phase::Playing => self.is_starting() || self.troubled() || self.delay().is_some(),
            Phase::Reconnecting | Phase::Stopping => self.troubled(),
        }
    }

    /// The file that the receiver plays, while it can be controlled. After a
    /// loss, the receiver hears it when the connection is back.
    pub fn playing(&self) -> Option<&Player> {
        let listens = self.phase != Phase::Stopping;
        self.player.as_ref().filter(|_| listens)
    }

    fn control(&mut self, act: impl FnOnce(&mut Player, &Remote)) {
        let listens = self.phase != Phase::Stopping;
        if let Some(player) = self.player.as_mut().filter(|_| listens) {
            act(player, &self.remote);
        }
    }

    /// Whether the status is something to worry about.
    pub fn troubled(&self) -> bool {
        match self.phase {
            Phase::Playing => {
                let slow = self.rates.lowered || self.health.slow;
                slow && self.player.is_none() && !self.is_starting()
            }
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
    pub hint: String,
    /// What may help, the best first.
    pub remedies: Vec<Remedy>,
    /// The receiver cannot reach this computer.
    pub blocked: bool,
    /// The technical message, if there is one.
    pub detail: String,
    /// Something went wrong; otherwise the receiver ended it, or does not do
    /// that.
    pub error: bool,
    pub what: What,
    pub to: Receiver,
    /// Where in the file it can go on.
    pub place: Option<Duration>,
    pub details: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Remedy {
    Again,
    /// With the best method, not the one that the user chose.
    Automatic,
    AnotherFile,
}

/// Whether it may work when the receiver is reached in another way.
fn may_be_the_method(reason: Reason) -> bool {
    use Reason::{Blocked, NoAnswer, NotPlayable, PairingFailed, ReceiverUnsupported};
    matches!(
        reason,
        Blocked | NoAnswer | NotPlayable | PairingFailed | ReceiverUnsupported
    )
}

/// Whether it is the file that has to change.
fn is_the_file(reason: Reason) -> bool {
    use Reason::{FileMissing, NoVideo, NotPlayable};
    matches!(reason, FileMissing | NoVideo | NotPlayable)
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
            answers: Vec::new(),
            methods: Vec::new(),
            chosen: None,
            searching: 0,
            undecided: 0,
            touched: false,
            search_error: None,
            nearby_failed: false,
            ffmpeg,
            tiles: None,
            chosen_tile: None,
            pictures: Vec::new(),
            session: None,
            mouse_down: false,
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
            // A lost receiver has all the time to do what it was told.
            if s.phase == Phase::Playing {
                s.control(|player, remote| player.tick(self.mouse_down, remote));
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
            let status = s.needs_a_look().then(|| format!(". {}", s.status()));
            (s.headline() + &status.unwrap_or_default(), false)
        } else if let Some(n) = &self.notice {
            (format!("{}. {}", n.title, n.hint), true)
        } else {
            let text = match self.ffmpeg {
                Ffmpeg::Missing => t().ffmpeg_needed,
                Ffmpeg::Installing => t().ffmpeg_installing,
                Ffmpeg::Failed { .. } => t().ffmpeg_failed,
                Ffmpeg::Ready if self.nearby_failed => t().nearby_failed,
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
            let its = known.cloned().unwrap_or_else(|| {
                let mut answers = self.answers.iter();
                let answer = answers.find(|(address, _)| *address == a.address);
                Receiver::at(a, answer.map(|(_, r)| r))
            });
            // Chosen by its address before discovery found it, or found by
            // discovery that lost it.
            let same = |c: &Receiver| c.is(&a.address) || c.has(&a.address);
            if self.chosen.as_ref().is_some_and(same) {
                self.chosen = Some(its.clone());
            }
            if known.is_none() {
                list.push(its);
            }
        }
        if let Some(chosen) = &mut self.chosen {
            if let Some(there) = list.iter().find(|r| r.is_any(&chosen.ids)) {
                *chosen = there.clone();
            } else {
                chosen.note = Some(Note::Away);
                list.push(chosen.clone());
            }
        }
        // Until discovery says it, too.
        self.methods
            .retain(|(id, method)| list.iter().any(|r| r.is(id) && r.method != *method));
        for r in list.iter_mut().chain(&mut self.chosen) {
            if let Some((_, method)) = self.methods.iter().find(|(id, _)| r.is(id)) {
                r.choose(*method);
            }
        }
        let twins: Vec<bool> = list
            .iter()
            .map(|r| list.iter().filter(|o| o.name == r.name).count() > 1)
            .collect();
        for (r, twin) in list.iter_mut().zip(twins) {
            r.address = r.is_at().filter(|_| twin);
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

    /// The user chose how to reach the receiver called `id`.
    pub fn choose_method(&mut self, id: &str, method: Option<Protocol>) {
        self.methods.retain(|(of, _)| of != id);
        self.methods.push((id.to_owned(), method));
        self.list();
    }

    pub fn receiver(&self, id: &str) -> Option<&Receiver> {
        self.receivers.iter().find(|r| r.id() == id)
    }

    /// The one to choose for the user: the one used last or, when that does
    /// not turn up or there is none, the only one.
    fn obvious(&self) -> Option<&Receiver> {
        let mut usable = self.receivers.iter().filter(|r| r.usable());
        let last = &self.settings.receiver;
        // One added by its address may be found by now.
        let is_last = |r: &&Receiver| r.is_any(last) || last.iter().any(|id| r.has(id));
        if let Some(r) = usable.clone().find(is_last) {
            return Some(r);
        }
        let only = usable.next().filter(|_| usable.next().is_none());
        only.filter(|_| last.is_empty() || self.undecided >= PATIENCE)
    }

    pub fn choose(&mut self, index: usize) {
        self.touched = true;
        if let Some(r) = self.receivers.get(index) {
            self.chosen = Some(r.clone());
        }
    }

    pub fn chosen_index(&self) -> Option<usize> {
        let chosen = self.chosen.as_ref()?;
        self.receivers.iter().position(|r| r.id() == chosen.id())
    }

    /// The receiver to send to, if anything can be sent now.
    pub fn ready(&self) -> Option<&Receiver> {
        let free = self.ffmpeg == Ffmpeg::Ready && self.session.is_none();
        self.chosen.as_ref().filter(|r| free && r.usable())
    }

    /// The same for something of this kind.
    pub fn ready_for(&self, kind: Kind) -> Option<&Receiver> {
        self.ready().filter(|r| r.takes(kind))
    }

    /// What to begin with: the first thing that can be sent now.
    pub fn first_kind(&self) -> Option<Kind> {
        KINDS.into_iter().find(|k| self.ready_for(*k).is_some())
    }

    /// Why the chosen receiver does not take everything.
    pub fn limit(&self) -> Option<String> {
        let chosen = self.chosen.as_ref()?;
        let why = match chosen.note {
            Some(Note::Away) if !chosen.usable() => t().away_why,
            Some(Note::NeedsPassword) => t().password_why,
            _ if chosen.music_only() => t().music_only_why,
            _ => return None,
        };
        Some(with(why, &chosen.name))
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

    /// What answered at an address that was asked, if anything did.
    pub fn answered(&mut self, address: &str, answer: Option<Receiver>) {
        let mut added = self.settings.added.iter_mut();
        if let (Some(a), Some(r)) = (added.find(|a| a.address == address), &answer) {
            a.name = Some(r.name.clone());
        }
        self.answers.retain(|(of, _)| of != address);
        self.answers.push((address.to_owned(), answer));
        self.list();
    }

    /// The added addresses where nothing is known to be.
    pub fn unanswered(&self) -> Vec<String> {
        let rows = self.receivers.iter();
        rows.filter(|r| r.added && r.device.is_none())
            .map(|r| r.id().to_owned())
            .collect()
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

    /// Shows a session that sends `what` to `to`, a file from there on; the
    /// caller starts it with what this returns.
    pub fn begin(&mut self, what: What, to: Receiver, from: Duration) -> (Job, Options, bool) {
        use crabplay_core::Encoder;

        self.open(Page::Home);
        self.notice = None;
        self.chosen = Some(to.clone());
        self.settings.receiver.clone_from(&to.ids);
        let s = &self.settings;

        let mut options = to.options().start_at(from);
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
        self.session = Some(Session::new(what, to, from));
        (job, options, sound)
    }

    /// Says that `to` does not take `what`: something that was dropped.
    pub fn refuse(&mut self, what: What, to: Receiver) {
        self.touched = true;
        self.notice = Some(Notice {
            title: with(t().music_only_why, &to.name),
            hint: t().choose_tv.to_owned(),
            remedies: Vec::new(),
            blocked: false,
            detail: String::new(),
            error: false,
            what,
            to,
            place: None,
            details: false,
        });
    }

    /// What was not sent, or not to its end, with the receiver as it is by now
    /// and where to go on.
    pub fn failed(&self) -> Option<(What, Receiver, Duration)> {
        let notice = self.notice.as_ref()?;
        let mut receivers = self.receivers.iter();
        let latest = receivers.find(|r| r.is_any(&notice.to.ids));
        let to = latest.unwrap_or(&notice.to).clone();
        Some((notice.what.clone(), to, notice.place.unwrap_or_default()))
    }

    /// The kind of file to choose instead of one that failed, and where to:
    /// the user may have chosen another receiver, too.
    pub fn instead(&self) -> Option<(Kind, Receiver)> {
        let (what, to, _) = self.failed()?;
        let chosen = self.ready_for(what.kind()).cloned();
        Some((what.kind(), chosen.unwrap_or(to)))
    }

    pub fn stopping(&mut self) {
        self.prompt = None;
        if let Some(s) = &mut self.session {
            s.phase = Phase::Stopping;
        }
    }

    /// Controls the file that the receiver plays.
    pub fn control(&mut self, act: impl FnOnce(&mut Player, &Remote)) {
        if let Some(session) = &mut self.session {
            session.control(act);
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
                let Some(session) = self.session.take() else {
                    return;
                };
                let place = session.place();
                let Session { what, to, .. } = session;
                let theirs = [Reason::ReceiverLeft, Reason::Taken];
                let error = |f: &Failure| !theirs.contains(&f.reason);
                let error = failure.as_ref().is_none_or(error);
                let reason = failure.as_ref().map(|f| f.reason);
                let (title, hint) = match reason {
                    Some(reason) => explain(reason, &to.name),
                    None if late => (t().pin_late.to_owned(), t().pin_late_hint),
                    None => return,
                };
                let mut hint = hint.to_owned();
                let mut remedies = Vec::new();
                let method = to.chosen_for(what.kind());
                if let (Some(true), Some(method)) = (reason.map(may_be_the_method), method) {
                    hint = format!("{hint} {}", with(t().you_chose, &method.to_string()));
                    remedies.push(Remedy::Automatic);
                }
                if !reason.is_some_and(is_the_file) {
                    remedies.push(Remedy::Again);
                } else if remedies.is_empty() {
                    remedies.push(Remedy::AnotherFile);
                }
                self.notice = Some(Notice {
                    title,
                    hint,
                    remedies,
                    blocked: reason == Some(Reason::Blocked),
                    detail: failure.map_or(String::new(), |f| f.detail),
                    error,
                    what,
                    to,
                    place,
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
            Msg::Playback(now) => match &mut session.player {
                Some(player) => player.update(now),
                None => session.player = Some(Player::new(now)),
            },
            Msg::Behind(by) => session.behind = Some(by),
            Msg::Asks => session.asks = true,
            Msg::Pin(receiver, answer) => {
                session.asks = false;
                self.prompt = Some(Prompt::Pin {
                    receiver,
                    text: String::new(),
                    again: std::mem::take(&mut session.answered),
                    answer,
                });
            }
            Msg::Paired => session.answered = false,
            Msg::Connected(method) => session.method = Some(method),
            // The window says before that there is no sound.
            Msg::NoSound => {}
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
    use crabplay_core::{PlayState, Playback};

    use super::*;

    fn receiver(name: &str) -> Receiver {
        Receiver::new(&format!("id of {name}"), name, None)
    }

    fn state(names: &[&str], last: Option<&str>) -> State {
        let settings = Settings {
            receiver: last.map(|n| receiver(n).ids).unwrap_or_default(),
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
    fn receivers_of_the_same_name_never_look_the_same() {
        let mut s = State::new(Settings::default(), Ffmpeg::Ready);
        for (address, name) in [
            ("10.0.0.7", "TV"),
            ("10.0.0.8", "TV"),
            ("10.0.0.9", "Attic"),
        ] {
            s.add(address);
            s.answered(
                address,
                Some(Receiver::new(address, name, Some(Note::NeedsPin))),
            );
        }
        let about: Vec<_> = s.receivers.iter().filter_map(Receiver::about).collect();
        assert_eq!(
            about,
            [
                "Needs a PIN",
                "10.0.0.7 \u{b7} Needs a PIN",
                "10.0.0.8 \u{b7} Needs a PIN",
            ]
        );
        s.forget("10.0.0.8");
        assert_eq!(s.receivers[1].about().as_deref(), Some("Needs a PIN"));
    }

    #[test]
    fn a_receiver_is_found_by_what_it_was_remembered_by() {
        // An older version saved the device id.
        let ids = ["airplay:Bedroom", "cast:123", "AA:BB:CC:00:00:0A"];
        for last in ids {
            let mut bedroom = receiver("Bedroom");
            bedroom.ids = ids.map(str::to_owned).to_vec();
            let settings = Settings {
                receiver: vec![last.to_owned()],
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
    fn a_receiver_stays_itself_without_one_of_its_protocols() {
        let with = |ids: &[&str]| {
            let mut tv = receiver("TV");
            tv.ids = ids.iter().map(|id| id.to_string()).collect();
            tv
        };
        let both = with(&["airplay:TV", "cast:123", "AA:BB"]);
        let mut s = State::new(Settings::default(), Ffmpeg::Ready);
        s.show(vec![both.clone()]);
        s.begin(What::Video("a.mp4".into()), both.clone(), Duration::ZERO);
        s.handle(Msg::Ended(None));
        // AirPlay was switched off there: in this run, and in the next one.
        s.show(vec![with(&["cast:123"]), receiver("Attic")]);
        assert_eq!(s.ready().unwrap().id(), "cast:123");
        assert_eq!(s.receivers.len(), 2);
        let mut s = State::new(s.settings, Ffmpeg::Ready);
        s.show(vec![with(&["cast:123"]), receiver("Attic")]);
        assert_eq!(s.ready().unwrap().id(), "cast:123");
        // Another program on the same computer.
        s.show(vec![with(&["airplay:Other", "AA:BB"]), receiver("Attic")]);
        assert!(s.ready().is_none());
    }

    #[test]
    fn the_method_is_shown_before_discovery_knows_it() {
        let method = |s: &State| s.receiver("id of TV").unwrap().method;
        let mut s = state(&["TV"], None);
        s.choose_method("id of TV", Some(Protocol::Cast));
        assert_eq!(method(&s), Some(Protocol::Cast));
        s.show(vec![receiver("TV")]);
        assert_eq!(s.receivers[0].note, Some(Note::Using(Protocol::Cast)));
        assert_eq!(s.chosen.as_ref().unwrap().method, Some(Protocol::Cast));
        let mut tv = receiver("TV");
        tv.method = Some(Protocol::Cast);
        s.show(vec![tv]);
        // From now on it is discovery that says it: another program may have
        // chosen again.
        s.show(vec![receiver("TV")]);
        assert_eq!(method(&s), None);
    }

    #[test]
    fn a_speaker_only_gets_music() {
        let mut speaker = receiver("Shelf");
        speaker.ways = [vec![], vec![], vec![Protocol::Cast]];
        let mut s = State::new(Settings::default(), Ffmpeg::Ready);
        s.show(vec![speaker.clone()]);
        assert!(s.ready_for(Kind::Screen).is_none());
        assert!(s.ready_for(Kind::Audio).is_some());
        assert_eq!(s.first_kind(), Some(Kind::Audio));
        assert_eq!(s.limit().unwrap(), "Shelf only plays music");
        s.refuse(What::file("a.mp4".into()), speaker);
        let notice = s.notice.as_ref().unwrap();
        assert!(notice.remedies.is_empty());
        assert!(says(&s).starts_with("Shelf only plays music. Choose"));
        s.show(vec![receiver("Shelf")]);
        assert!(s.limit().is_none());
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
        assert_eq!(s.unanswered(), ["10.0.0.7"]);
        // It is off, but may be on again when something is sent.
        s.answered("10.0.0.7", None);
        assert_eq!(s.ready().unwrap().note, Some(Note::Away));
        s.answered("10.0.0.7", Some(receiver("Office")));
        assert_eq!(chosen(&s), Some("Office"));
        assert_eq!(s.receivers[0].note, None);
        assert!(s.receivers[0].added);
        s.add("10.0.0.7");
        assert_eq!(s.settings.added.len(), 1);
        // Its name is known at once in the next run.
        let next = State::new(s.settings.clone(), Ffmpeg::Ready);
        assert_eq!(listed(&next), ["Office"]);
        // Discovery finds it, too, and only it is what was used last.
        s.begin(
            What::Video("a.mp4".into()),
            s.chosen.clone().unwrap(),
            Duration::ZERO,
        );
        s.handle(Msg::Ended(None));
        assert_eq!(s.settings.receiver, ["10.0.0.7", "id of Office"]);
        let mut next = State::new(s.settings.clone(), Ffmpeg::Ready);
        next.settings.added.clear();
        next.show(vec![receiver("Attic"), receiver("Office")]);
        assert_eq!(chosen(&next), Some("Office"));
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
        let (_, _, sound) = s.begin(what.clone(), tv, Duration::ZERO);
        assert!(sound);
        assert!(s.ready().is_none(), "one at a time");
        assert_eq!(s.settings.receiver, ["id of TV"]);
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
        let n = s.notice.as_ref().unwrap();
        assert!(n.error && n.detail == "d");
        assert_eq!(n.remedies, [Remedy::Again]);
        let (again, tv, _) = s.failed().unwrap();
        assert_eq!(again, what);
        s.begin(again, tv, Duration::ZERO);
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
        s.begin(What::Video("a.mp4".into()), tv, Duration::ZERO);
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

    /// A TV that is reached by these protocols, the best first.
    fn reached_by(ways: &[Protocol]) -> Receiver {
        let mut tv = receiver("TV");
        tv.ways = [(); 3].map(|()| ways.to_vec());
        tv
    }

    fn status(s: &State) -> String {
        s.session.as_ref().unwrap().status()
    }

    fn clock(s: &State) -> Option<String> {
        s.session.as_ref().unwrap().clock()
    }

    fn sent(s: &mut State, what: What) {
        let tv = s.ready().unwrap().clone();
        s.begin(what, tv, Duration::ZERO);
    }

    #[test]
    fn a_tv_that_asks_and_one_that_is_slow() {
        let mut s = state(&["TV"], None);
        sent(&mut s, What::Video("a.mp4".into()));
        assert_eq!(status(&s), "Waiting for TV to respond");
        s.handle(Msg::Asks);
        assert_eq!(status(&s), "Allow CrabPlay on your TV");
        assert!(says(&s).ends_with("Allow CrabPlay on your TV"));
        // Windows may ask as well.
        wait(&mut s);
        assert!(status(&s).starts_with("Allow CrabPlay on your TV. If Windows asks"));
        let _pin = ask(&mut s);
        assert!(status(&s).starts_with("This can take a while. If Windows asks"));
        s.handle(Msg::Playing);
        assert_eq!(status(&s), "Running smoothly");
    }

    #[test]
    fn the_firewall_is_named_while_there_is_time_to_allow_it() {
        let screen = What::Screen(ScreenSource::Display(1), "Entire screen".into());
        for (way, what, soon) in [
            (Protocol::Dlna, What::Video("a.mp4".into()), true),
            (Protocol::Cast, What::Video("a.mp4".into()), true),
            (Protocol::Cast, screen.clone(), false),
            (Protocol::AirPlay, screen, false),
        ] {
            let mut s = State::new(Settings::default(), Ffmpeg::Ready);
            s.show(vec![reached_by(&[way])]);
            sent(&mut s, what);
            (1..FIREWALL_PATIENCE).for_each(|_| s.tick());
            assert_eq!(status(&s), "Waiting for TV to respond");
            s.tick();
            let named = status(&s).starts_with("If Windows asks");
            assert_eq!(named, soon, "{way}");
            assert_eq!(s.session.as_ref().unwrap().needs_a_look(), soon);
        }
    }

    #[test]
    fn a_picture_that_is_behind() {
        let mut s = State::new(Settings::default(), Ffmpeg::Ready);
        s.show(vec![reached_by(&[Protocol::AirPlay, Protocol::Dlna])]);
        let screen = What::Screen(ScreenSource::Display(1), "Entire screen".into());
        sent(&mut s, screen);
        // The first one did not work.
        s.handle(Msg::Connected(Protocol::Dlna));
        s.handle(Msg::Playing);
        let starting = "Starting on the TV…\nIf Windows asks, choose Allow.";
        assert_eq!(status(&s), starting);
        // Some never say how far they are.
        let after = |ms| {
            Msg::Rates(Rates {
                elapsed_ms: ms,
                fps: 30.0,
                ..Rates::default()
            })
        };
        s.handle(after(19_000));
        assert_eq!(status(&s), starting);
        assert_eq!(clock(&s), None);
        s.handle(after(20_000));
        assert_eq!(status(&s), "Running smoothly");
        assert_eq!(clock(&s).as_deref(), Some("0:20"));
        for (ms, expected) in [
            (3300, "About 3 seconds behind"),
            (1200, "About 1 second behind"),
        ] {
            s.handle(Msg::Behind(Duration::from_millis(ms)));
            assert_eq!(status(&s), expected);
        }
        assert!(!s.session.as_ref().unwrap().troubled());
    }

    #[test]
    fn a_file_that_the_receiver_plays() {
        let news = |state| {
            let mut now = Playback::default();
            (now.state, now.seekable) = (state, true);
            now.duration = Some(Duration::from_secs(600));
            Msg::Playback(now)
        };
        let mut s = state(&["TV"], None);
        sent(&mut s, What::Video("a.mp4".into()));
        s.handle(Msg::Playing);
        s.handle(news(PlayState::Buffering));
        assert_eq!(says(&s), "Playing on TV");
        assert_eq!(status(&s), "TV is loading the file");
        s.handle(news(PlayState::Paused));
        assert_eq!(says(&s), "Paused on TV");
        let position = |s: &State| {
            s.session
                .as_ref()
                .unwrap()
                .player
                .as_ref()
                .unwrap()
                .position()
        };
        s.control(|player, _| player.skip(true));
        assert_eq!(position(&s), Duration::from_secs(10));
        // What the user does now is kept until the connection is back.
        s.handle(Msg::Reconnecting);
        s.control(|player, remote| {
            player.play_or_pause(remote);
            player.skip(true);
            player.release(remote);
        });
        (0..20).for_each(|_| s.tick());
        assert_eq!(position(&s), Duration::from_secs(20));
        s.handle(Msg::Playing);
        assert_eq!(says(&s), "Playing on TV");
        s.stopping();
        s.control(|player, _| player.skip(true));
        assert_eq!(position(&s), Duration::from_secs(20));
    }

    /// A film that the receiver plays is there, in seconds.
    fn plays(state: PlayState, position: u64) -> Msg {
        let mut now = Playback::default();
        (now.state, now.seekable) = (state, true);
        now.position = Duration::from_secs(position);
        now.duration = Some(Duration::from_secs(6000));
        Msg::Playback(now)
    }

    /// A film was sent so far as a picture, in seconds.
    fn sent_until(position: u64) -> Msg {
        Msg::Rates(Rates {
            elapsed_ms: 60_000,
            fps: 30.0,
            position: Some(Duration::from_secs(position)),
            ..Rates::default()
        })
    }

    /// Where a film can go on that broke off after these.
    fn place(s: &mut State, from: u64, msgs: Vec<Msg>) -> Option<u64> {
        let tv = s.ready().unwrap().clone();
        s.begin(What::Video("a.mp4".into()), tv, Duration::from_secs(from));
        msgs.into_iter().for_each(|m| s.handle(m));
        s.handle(failure(Reason::ConnectionLost));
        s.notice.as_ref().unwrap().place.map(|at| at.as_secs())
    }

    #[test]
    fn a_film_goes_on_where_it_broke_off() {
        use PlayState::{Ended, Playing, Taken};
        let mut s = state(&["TV"], None);
        let mut place = |from, msgs| place(&mut s, from, msgs);
        assert_eq!(place(0, vec![plays(Playing, 1934)]), Some(1934));
        // Nobody minds to see that again.
        assert_eq!(place(0, vec![plays(Playing, 9)]), None);
        assert_eq!(place(1934, vec![plays(Playing, 9)]), None);
        assert_eq!(place(0, vec![plays(Ended, 6000)]), None);
        // The position is one in something else.
        let taken = vec![plays(Playing, 1934), plays(Taken, 7)];
        assert_eq!(place(0, taken), Some(1934));

        assert_eq!(place(0, vec![Msg::Playing, sent_until(1934)]), Some(1934));
        // What was sent is not yet what was seen.
        let dlna = || Msg::Connected(Protocol::Dlna);
        let behind = Msg::Behind(Duration::from_secs(4));
        let late = vec![dlna(), Msg::Playing, behind, sent_until(1934)];
        assert_eq!(place(0, late), Some(1930));
        // Nothing was seen at all.
        assert_eq!(place(1934, vec![]), Some(1934));
        let mut early = Rates::default();
        (early.elapsed_ms, early.position) = (5000, Some(Duration::from_secs(1939)));
        let early = vec![dlna(), Msg::Playing, Msg::Rates(early)];
        assert_eq!(place(1934, early), Some(1934));
    }

    #[test]
    fn a_screen_does_not_go_on_anywhere() {
        let mut s = state(&["TV"], None);
        let screen = What::Screen(ScreenSource::Display(1), "Entire screen".into());
        sent(&mut s, screen);
        s.handle(Msg::Playing);
        s.handle(Msg::Rates(Rates {
            elapsed_ms: 60_000,
            ..Rates::default()
        }));
        assert_eq!(clock(&s).as_deref(), Some("1:00"));
        s.handle(failure(Reason::ReceiverLeft));
        assert_eq!(s.notice.unwrap().place, None);
    }

    #[test]
    fn a_film_that_is_sent_as_a_picture_shows_how_far_it_is() {
        let mut s = state(&["TV"], None);
        sent(&mut s, What::Video("a.mp4".into()));
        s.handle(Msg::Playing);
        assert_eq!(clock(&s), None);
        s.handle(sent_until(1934));
        assert_eq!(clock(&s).as_deref(), Some("32:14"));
        s.handle(failure(Reason::NoAnswer));
        // One that does not get anywhere leaves that as it was.
        let (what, to, from) = s.failed().unwrap();
        assert_eq!(from, Duration::from_secs(1934));
        s.begin(what, to, from);
        s.handle(failure(Reason::NoAnswer));
        assert_eq!(s.failed().unwrap().2, from);
    }

    #[test]
    fn a_method_that_fails_has_an_alternative() {
        let mut s = State::new(Settings::default(), Ffmpeg::Ready);
        s.show(vec![reached_by(&[Protocol::AirPlay, Protocol::Dlna])]);
        s.choose_method("id of TV", Some(Protocol::Dlna));
        let screen = What::Screen(ScreenSource::Display(1), "Entire screen".into());
        sent(&mut s, screen);
        s.handle(failure(Reason::Blocked));
        let notice = s.notice.as_ref().unwrap();
        assert!(notice.blocked);
        assert_eq!(notice.remedies, [Remedy::Automatic, Remedy::Again]);
        let advice = "You chose DLNA for it. Automatic may work better.";
        assert!(notice.hint.ends_with(advice));
        // The user does that, in one way or the other.
        s.choose_method("id of TV", None);
        let (what, to, _) = s.failed().unwrap();
        s.begin(what, to, Duration::ZERO);
        s.handle(Msg::Playing);
        assert_eq!(status(&s), "Running smoothly");
        s.handle(failure(Reason::Blocked));
        let notice = s.notice.as_ref().unwrap();
        assert!(!notice.hint.contains("You chose"));
        assert_eq!(notice.remedies, [Remedy::Again]);
    }

    #[test]
    fn a_method_that_was_not_used_is_not_to_blame() {
        let mut tv = reached_by(&[Protocol::Cast]);
        // It has this one for music only.
        tv.ways[2].push(Protocol::Dlna);
        tv.method = Some(Protocol::Dlna);
        let mut s = State::new(Settings::default(), Ffmpeg::Ready);
        s.show(vec![tv]);
        sent(&mut s, What::Video("a.mp4".into()));
        s.handle(failure(Reason::NoAnswer));
        assert_eq!(s.notice.unwrap().remedies, [Remedy::Again]);
    }

    #[test]
    fn another_file_goes_where_the_user_wants_it() {
        let mut s = State::new(Settings::default(), Ffmpeg::Ready);
        s.show(vec![reached_by(&[Protocol::Cast]), receiver("Attic")]);
        s.choose(1);
        for reason in [Reason::NotPlayable, Reason::FileMissing, Reason::NoVideo] {
            sent(&mut s, What::Video("a.mp4".into()));
            s.handle(failure(reason));
            let remedies = &s.notice.as_ref().unwrap().remedies;
            assert_eq!(remedies[..], [Remedy::AnotherFile]);
        }
        let to = |s: &State| s.instead().map(|(kind, to)| (kind, to.name));
        assert_eq!(to(&s), Some((Kind::Video, "TV".into())));
        // It does not answer right now, but may when it is tried.
        s.show(vec![receiver("Attic")]);
        assert_eq!(to(&s), Some((Kind::Video, "TV".into())));
        s.choose(0);
        assert_eq!(to(&s), Some((Kind::Video, "Attic".into())));
        // The same file with another method is worth a try, but not twice.
        s.show(vec![reached_by(&[Protocol::Cast]), receiver("Attic")]);
        s.choose_method("id of TV", Some(Protocol::Cast));
        s.choose(1);
        sent(&mut s, What::Video("a.mp4".into()));
        s.handle(failure(Reason::NotPlayable));
        assert_eq!(s.notice.unwrap().remedies, [Remedy::Automatic]);
    }

    #[test]
    fn a_pin_that_never_comes_is_explained() {
        let mut s = state(&["TV"], None);
        let tv = s.ready().unwrap().clone();
        s.begin(What::Video("a.mp4".into()), tv, Duration::ZERO);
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
        let (_, _, sound) = s.begin(screen, tv, Duration::ZERO);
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
        s.begin(What::Video("a.mp4".into()), tv, Duration::ZERO);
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
