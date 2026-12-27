//! The running app: discovery, sessions and timers around the [`State`].

use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

use crabplay_client::Msg;
use crabplay_core::{Discovery, Kind, Options, Protocol, ScreenSource, Stopper};
use windows_reactor::*;

use crate::model::{self, Ffmpeg, Page, Prompt, State, What};
use crate::player::Player;
use crate::previews::{Lister, News};
use crate::receiver::Receiver;
use crate::settings::{self, Settings};
use crate::system::{self, FileKind, Window};
use crate::text::{self, Language};
use crate::ui::{self, Links};
use crate::xaml::Styles;

/// How long a closed window waits for its session to end (the receiver has
/// to answer) before the program quits anyway.
const CLOSE_WAIT: Duration = Duration::from_secs(5);

/// Seconds until the added addresses are asked again that did not answer.
const ASK_AGAIN: u32 = 15;

/// One that did is asked whether it is still there every so many times.
const ASK_SETTLED: u32 = 4;

const VIDEO: FileKind = FileKind {
    title: |t| t.play_video,
    name: |t| t.videos,
    extensions: What::VIDEO,
    id: 0x5ed0a1f1_7d0c_4a6e_9a55_3f1c2b7e4d01,
};
const MUSIC: FileKind = FileKind {
    title: |t| t.play_music,
    name: |t| t.music,
    extensions: What::AUDIO,
    id: 0x5ed0a1f1_7d0c_4a6e_9a55_3f1c2b7e4d02,
};

/// What the user did, and what happened.
pub enum Message {
    Opened(Window),
    Moved(WindowPlacement),
    Resized(WindowSize),
    Scheme(ColorScheme),
    MoreBelow(bool),
    Second,
    /// A key was pressed.
    Touched,

    Go(Page),
    Select(usize),
    AskAddress,
    /// What is at this address, if anything answered there.
    Answered(String, Option<Box<Receiver>>),
    Forget(String),
    /// How to reach the receiver with this id; `None`: the best way.
    ChooseMethod(String, Option<Protocol>),
    /// Look for receivers that are not on the network.
    Nearby,
    InstallFfmpeg,
    Installed(Result<(), String>),

    /// A file of this kind.
    Play(Kind),
    Picked(Option<What>, Receiver),
    Dropped(Vec<PathBuf>),
    Listed(News),
    ChooseTile(ScreenSource),
    Share,

    Stop,
    PlayOrPause,
    Skip {
        forward: bool,
        /// The key is held down: only [`Message::Release`] sends the receiver
        /// there.
        held: bool,
    },
    /// The slider is where the file should go on, in seconds.
    Drag(f64),
    /// A finger is on the slider, or is not any more.
    Touching(bool),
    Release,
    Session(Msg),
    ShowDetails(bool),
    ShowFailure(bool),
    CopyFailure,
    Retry,
    /// The same with the best method instead of the one the user chose.
    TryAutomatic,
    /// Another file instead of the one that failed.
    AnotherFile,
    Dismiss,

    Typed(String),
    /// The dialog was closed, with its button or without.
    Closed(bool),
    Change(fn(&mut Settings, usize), usize),
}

impl Message {
    /// Lets the user choose something of this kind to send.
    pub fn send(kind: Kind) -> Message {
        match kind {
            Kind::Screen => Message::Go(Page::Share),
            Kind::Video | Kind::Audio => Message::Play(kind),
        }
    }
}

/// The session that runs.
struct Running {
    stopper: Stopper,
    ended: mpsc::Receiver<()>,
}

struct App {
    state: State,
    discovery: Option<Discovery>,
    running: Option<Running>,
    window: Option<Window>,
    links: Links,
    styles: Option<Styles>,
    /// While the page is open that says what can be shared.
    lister: Option<Lister>,
    /// The dialog for a file is open, or will be in a moment.
    picking: bool,
    /// Seconds since addresses were asked.
    asked: u32,
    round: u32,
    timer: Option<ComponentTimer>,
}

/// Runs the app until its window is closed.
pub fn run() {
    crabplay_client::log_to_stderr();
    text::set(
        Language::of(&system::languages()),
        system::decimal_separator(),
    );
    if let Err(e) = windows_reactor::App::run_component::<App>(()) {
        eprintln!("crabplay: cannot open the window: {e}");
        std::process::exit(1);
    }
}

impl App {
    fn wait_a_second(&mut self, cx: &ComponentContext<Self>) {
        self.timer = Some(cx.set_timeout(Duration::from_secs(1), Message::Second));
    }

    fn second(&mut self, cx: &ComponentContext<Self>) {
        let state = &mut self.state;
        system::update_look(&mut state.look);
        // It may be installed while the app runs.
        if matches!(state.ffmpeg, Ffmpeg::Missing | Ffmpeg::Failed { .. }) {
            system::refresh_path();
            if crabplay_core::find_ffmpeg().is_some() {
                state.ffmpeg = Ffmpeg::Ready;
            }
        }
        if let (None, Some(discovery)) = (&self.running, &self.discovery) {
            state.found(discovery.devices());
            self.asked += 1;
        }
        state.mouse_down = system::mouse_down();
        state.tick();
        if self.asked >= ASK_AGAIN {
            self.round = (self.round + 1) % ASK_SETTLED;
            self.ask(self.state.to_ask(self.round == 0), cx);
        }
        self.wait_a_second(cx);
    }

    /// Asks these addresses who is there.
    fn ask(&mut self, addresses: Vec<String>, cx: &ComponentContext<Self>) {
        self.asked = 0;
        for address in addresses {
            cx.spawn_background(move |_| {
                let device = crabplay_core::probe(&address, &Options::new()).ok();
                let answer = device.map(|d| Box::new(Receiver::answering(d)));
                Message::Answered(address, answer)
            });
        }
    }

    fn choose_method(&mut self, id: &str, method: Option<Protocol>, cx: &ComponentContext<Self>) {
        let Some(receiver) = self.state.receiver(id) else {
            return;
        };
        let Some(device) = &receiver.device else {
            return;
        };
        if let Err(e) = crabplay_core::choose_protocol(device, method, &Options::new()) {
            eprintln!("crabplay: cannot save the method: {e}");
            return;
        }
        // Discovery notices by itself.
        let asked = receiver.added.then(|| id.to_owned());
        self.state.choose_method(id, method);
        self.ask(asked.into_iter().collect(), cx);
    }

    fn retry(&mut self, cx: &ComponentContext<Self>) {
        if let Some((what, to, from)) = self.state.failed() {
            self.start(what, to, from, cx);
        }
    }

    fn go(&mut self, page: Page, cx: &ComponentContext<Self>) {
        self.state.open(page);
        self.lister = (page == Page::Share).then(|| {
            let tell = cx.completion();
            Lister::start(move |news| {
                let _ = tell.clone().complete(Message::Listed(news));
            })
        });
    }

    /// Lets the user choose a file for `to`.
    fn pick(&mut self, kind: Kind, to: Option<Receiver>, cx: &ComponentContext<Self>) {
        let (Some(window), Some(to)) = (self.window, to) else {
            return;
        };
        let (files, what): (_, fn(PathBuf) -> What) = match kind {
            Kind::Audio => (MUSIC, What::Audio),
            Kind::Screen | Kind::Video => (VIDEO, What::Video),
        };
        // A double click asks twice.
        if std::mem::replace(&mut self.picking, true) {
            return;
        }
        let done = cx.completion();
        std::thread::spawn(move || {
            let file = system::pick_file(window, files);
            let _ = done.complete(Message::Picked(file.map(what), to));
        });
    }

    /// Sends `what` to `to`, a file from there on.
    fn start(&mut self, what: What, to: Receiver, from: Duration, cx: &ComponentContext<Self>) {
        if self.running.is_some() {
            return;
        }
        if !to.takes(what.kind()) {
            self.state.refuse(what, to);
            return;
        }
        let (job, options, sound) = self.state.begin(what, to, from);
        self.state.settings.save();
        self.lister = None;
        let (over, ended) = mpsc::channel();
        let events = cx.completion();
        let control = crabplay_client::start(job, options, sound, move |msg| {
            if matches!(msg, Msg::Ended(_)) {
                let _ = over.send(());
            }
            let _ = events.clone().complete(Message::Session(msg));
        });
        if let Some(session) = &mut self.state.session {
            session.remote = control.remote;
        }
        self.running = Some(Running {
            stopper: control.stopper,
            ended,
        });
        // Its multicasts compete with the stream for the Wi-Fi.
        if let Some(discovery) = &self.discovery {
            discovery.pause();
        }
    }

    fn stop(&mut self) {
        if let Some(running) = &self.running {
            running.stopper.stop();
            self.state.stopping();
        }
    }

    fn closed(&mut self, yes: bool, cx: &ComponentContext<Self>) {
        match &self.state.prompt {
            Some(Prompt::Address { .. }) if yes => {
                let address = self.state.accept_address();
                self.state.settings.save();
                self.ask(address.into_iter().collect(), cx);
            }
            Some(Prompt::Pin { .. }) if yes => self.state.answer_pin(),
            Some(Prompt::Pin { .. }) => self.stop(),
            _ => self.state.prompt = None,
        }
    }

    fn session(&mut self, msg: Msg, cx: &ComponentContext<Self>) {
        if matches!(msg, Msg::Ended(_)) {
            self.running = None;
            if let Some(discovery) = &self.discovery {
                discovery.resume();
            }
            self.ask(self.state.to_ask(false), cx);
        }
        self.state.handle(msg);
        // The window is often behind others by now, above all while it
        // shares them.
        if let (Some(window), true) = (self.window, self.state.wants_attention()) {
            window.call_for_attention();
        }
    }
}

impl Component for App {
    type Input = ();
    type Message = Message;

    fn create(_: &(), cx: &ComponentContext<Self>) -> Self {
        let ffmpeg = match crabplay_core::find_ffmpeg() {
            Some(_) => Ffmpeg::Ready,
            None => Ffmpeg::Missing,
        };
        let mut state = State::new(Settings::load(), ffmpeg);
        system::update_look(&mut state.look);
        let discovery = Discovery::start(&Options::new())
            .map_err(|e| state.search_error = Some(e.to_string()))
            .ok();
        let styles = Styles::new(text::right_to_left())
            .map_err(|e| eprintln!("crabplay: cannot set the styles: {e}"))
            .ok();
        let _ = cx.run_window(|w| Message::Opened(Window::new(w.as_raw())));
        let mut app = App {
            state,
            discovery,
            running: None,
            window: None,
            links: Links::new(&cx.sender()),
            styles,
            lister: None,
            picking: false,
            asked: 0,
            round: 0,
            timer: None,
        };
        app.ask(app.state.to_ask(false), cx);
        app.wait_a_second(cx);
        app
    }

    fn update(&mut self, message: Message, cx: &ComponentContext<Self>) {
        let state = &mut self.state;
        match message {
            Message::Opened(window) => {
                window.show_icon();
                if text::right_to_left() {
                    window.mirror();
                }
                self.window = Some(window);
            }
            Message::Moved(p) => {
                state.settings.place = Some(settings::Place {
                    x: p.x,
                    y: p.y,
                    width: p.width,
                    height: p.height,
                    maximized: p.maximized,
                });
            }
            Message::Resized(size) => state.size = (size.width, size.height),
            Message::Scheme(scheme) => state.look.dark = scheme == ColorScheme::Dark,
            Message::MoreBelow(more) => state.more_below = more,
            Message::Second => self.second(cx),
            Message::Touched => state.touched = true,

            Message::Go(page) => self.go(page, cx),
            Message::Select(index) => state.choose(index),
            Message::AskAddress => {
                state.touched = true;
                state.prompt = Some(Prompt::Address {
                    text: String::new(),
                });
            }
            Message::Answered(address, answer) => {
                let named = answer.is_some();
                state.answered(&address, answer.map(|r| *r));
                if named {
                    state.settings.save();
                }
            }
            Message::Forget(address) => {
                state.forget(&address);
                state.settings.save();
            }
            Message::ChooseMethod(id, method) => self.choose_method(&id, method, cx),
            Message::Nearby => {
                state.touched = true;
                state.nearby_failed = !system::open_wireless_displays();
            }
            Message::InstallFfmpeg => {
                state.touched = true;
                state.ffmpeg = Ffmpeg::Installing;
                state.notice = None;
                cx.spawn_background(|_| Message::Installed(system::install_ffmpeg()));
            }
            Message::Installed(done) => {
                state.ffmpeg = match done {
                    Ok(()) => Ffmpeg::Ready,
                    Err(why) => Ffmpeg::Failed {
                        why,
                        details: false,
                    },
                };
            }

            // The list may change while the user looks for the file.
            Message::Play(kind) => {
                let to = state.ready().cloned();
                self.pick(kind, to, cx);
            }
            Message::Picked(what, to) => {
                self.picking = false;
                if let Some(what) = what {
                    self.start(what, to, Duration::ZERO, cx);
                }
            }
            Message::Dropped(files) => {
                let to = state.ready().cloned();
                if let (Some(file), Some(to)) = (files.into_iter().next(), to) {
                    self.start(What::file(file), to, Duration::ZERO, cx);
                }
            }
            // It may come late.
            Message::Listed(_) if self.lister.is_none() => {}
            Message::Listed(News::List(found)) => {
                if let Some(window) = self.window {
                    state.offer(model::tiles(&found, &window.source()));
                }
            }
            Message::Listed(News::Picture(of, picture)) => state.picture(&of, picture),
            Message::ChooseTile(source) => state.choose_tile(&source),
            Message::Share => {
                let what = state
                    .chosen_tile
                    .as_ref()
                    .map(|t| What::Screen(t.source.clone(), t.title.clone()));
                if let (Some(what), Some(to)) = (what, state.ready().cloned()) {
                    self.start(what, to, Duration::ZERO, cx);
                }
            }

            Message::Stop => {
                let started = |s: &model::Session| s.just_started(system::double_click_time());
                if !state.session.as_ref().is_some_and(started) {
                    self.stop();
                }
            }
            Message::PlayOrPause => state.control(|player, remote| player.play_or_pause(remote)),
            Message::Skip { forward, held } => state.control(|player, remote| {
                player.skip(forward);
                if !held {
                    player.release(remote);
                }
            }),
            Message::Drag(seconds) => state.control(|player, _| {
                player.drag(Duration::try_from_secs_f64(seconds).unwrap_or_default());
            }),
            Message::Touching(on) => state.control(|player, remote| player.touch(on, remote)),
            Message::Release => state.control(Player::release),
            Message::Session(msg) => self.session(msg, cx),
            Message::ShowDetails(show) => {
                if let Some(session) = &mut state.session {
                    session.details = show;
                }
            }
            Message::ShowFailure(show) => {
                if let Some((_, details)) = state.detail() {
                    *details = show;
                }
            }
            Message::CopyFailure => {
                if let (Some(window), Some((text, _))) = (self.window, state.detail()) {
                    system::copy_text(window, text);
                }
            }
            Message::Retry => self.retry(cx),
            Message::TryAutomatic => {
                if let Some((_, to, _)) = state.failed() {
                    self.choose_method(to.id(), None, cx);
                    self.retry(cx);
                }
            }
            Message::AnotherFile => {
                if let Some((kind, to)) = state.instead() {
                    self.pick(kind, Some(to), cx);
                }
            }
            Message::Dismiss => state.notice = None,

            Message::Typed(text) => {
                if let Some(prompt) = &mut state.prompt {
                    prompt.edit(&text);
                }
            }
            Message::Closed(yes) => self.closed(yes, cx),
            Message::Change(set, value) => {
                set(&mut state.settings, value);
                state.settings.save();
            }
        }
        if let Some(styles) = &mut self.styles {
            styles.for_pin(matches!(self.state.prompt, Some(Prompt::Pin { .. })));
        }
    }

    fn view(&self, _: &(), cx: &mut ViewContext<Self>) -> View {
        cx.on_window_placement(cx.sender().callback(Message::Moved));
        ui::window(&self.state, &self.links, cx)
    }
}

impl Drop for App {
    /// The window was closed.
    fn drop(&mut self) {
        self.state.settings.save();
        let dialog = self.state.prompt.is_some();
        // The receiver has to hear that it is over, or it would keep showing
        // the last picture.
        if let Some(running) = &self.running {
            running.stopper.stop();
            // It may be waiting for the PIN.
            self.state.prompt = None;
            let _ = running.ended.recv_timeout(CLOSE_WAIT);
        }
        // WinUI crashes when it goes away with a dialog open.
        if dialog {
            std::process::exit(0);
        }
    }
}
