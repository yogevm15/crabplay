//! The running app: discovery, sessions and timers around the [`State`].

use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

use crabplay_client::Msg;
use crabplay_core::{Discovery, Options, ScreenSource, Stopper};
use windows_reactor::*;

use crate::model::{self, Page, Prompt, Receiver, State, Tile, What};
use crate::settings::{self, Settings};
use crate::system::{self, FileKind, Window};
use crate::ui;

/// How long a closed window waits for its session to end (the receiver has
/// to answer) before the program quits anyway.
const CLOSE_WAIT: Duration = Duration::from_secs(5);

const VIDEO: FileKind = FileKind {
    title: "Play a video",
    name: "Videos",
    extensions: What::VIDEO,
    id: 0x5ed0a1f1_7d0c_4a6e_9a55_3f1c2b7e4d01,
};
const MUSIC: FileKind = FileKind {
    title: "Play music",
    name: "Music",
    extensions: What::AUDIO,
    id: 0x5ed0a1f1_7d0c_4a6e_9a55_3f1c2b7e4d02,
};

/// What the user did, and what happened.
pub enum Message {
    Opened(Window),
    Moved(WindowPlacement),
    Resized(WindowSize),
    Second,

    Go(Page),
    Select(usize),
    AskAddress,
    ForgetAddress,

    PlayVideo,
    PlayMusic,
    Picked(Option<What>, Receiver),
    Dropped(Vec<PathBuf>),
    Tiles(Vec<Tile>),
    Choose(ScreenSource),
    Share,

    Stop,
    Session(Msg),
    ShowDetails(bool),
    ShowFailure(bool),
    CopyFailure,
    Retry,
    Dismiss,

    Typed(String),
    Answered(bool),
    Change(fn(&mut Settings, usize), usize),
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
    start: ElementRef,
    seconds: u64,
    timer: Option<ComponentTimer>,
}

/// Runs the app until its window is closed.
pub fn run() {
    crabplay_client::log_to_stderr();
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
        self.seconds += 1;
        if self.running.is_none() {
            if let Some(discovery) = &self.discovery {
                self.state.found(discovery.devices());
            }
            // It may be put there while the app runs.
            if !self.state.ffmpeg {
                self.state.ffmpeg = crabplay_core::find_ffmpeg().is_some();
            }
        }
        if self.state.page == Page::Share && self.seconds.is_multiple_of(2) {
            self.look_for_tiles(cx);
        }
        self.state.tick();
        self.wait_a_second(cx);
    }

    /// Lists what can be shared. A preview is made once: new ones would
    /// flicker.
    fn look_for_tiles(&self, cx: &ComponentContext<Self>) {
        let known: Vec<Tile> = self.state.tiles.clone().unwrap_or_default();
        cx.spawn_background(move |_| {
            let found = crabplay_core::screen_sources();
            let mut tiles = model::tiles(&found);
            for tile in &mut tiles {
                let old = known.iter().find(|t| t.source == tile.source);
                tile.picture = match old {
                    Some(t) => t.picture.clone(),
                    None => found
                        .iter()
                        .find(|f| f.source() == &tile.source)
                        .and_then(system::preview),
                };
            }
            Message::Tiles(tiles)
        });
    }

    fn pick(&mut self, kind: FileKind, what: fn(PathBuf) -> What, cx: &ComponentContext<Self>) {
        // The list may change while the user looks for the file.
        let (Some(window), Some(to)) = (self.window, self.state.ready().cloned()) else {
            return;
        };
        self.state.settle();
        let done = cx.completion();
        std::thread::spawn(move || {
            let file = system::pick_file(window, kind);
            let _ = done.complete(Message::Picked(file.map(what), to));
        });
    }

    fn start(&mut self, what: What, to: Receiver, cx: &ComponentContext<Self>) {
        if self.running.is_some() {
            return;
        }
        let (job, options, sound) = self.state.begin(what, to);
        self.state.settings.save();
        let (over, ended) = mpsc::channel();
        let events = cx.completion();
        let stopper = crabplay_client::start(job, options, sound, move |msg| {
            if matches!(msg, Msg::Ended(_)) {
                let _ = over.send(());
            }
            let _ = events.clone().complete(Message::Session(msg));
        });
        self.running = Some(Running { stopper, ended });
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

    fn answered(&mut self, yes: bool) {
        match &self.state.prompt {
            Some(Prompt::Address { .. }) if yes => {
                self.state.accept_address();
                self.state.settings.save();
            }
            Some(Prompt::Pin { text, answer, .. }) if yes => {
                let _ = answer.send(text.clone());
                self.state.prompt = None;
            }
            Some(Prompt::Pin { .. }) => self.stop(),
            _ => self.state.prompt = None,
        }
    }
}

impl Component for App {
    type Input = ();
    type Message = Message;

    fn create(_: &(), cx: &ComponentContext<Self>) -> Self {
        let mut state = State::new(Settings::load());
        state.ffmpeg = crabplay_core::find_ffmpeg().is_some();
        let discovery = Discovery::start(&Options::new())
            .map_err(|e| state.search_error = Some(e.to_string()))
            .ok();
        let _ = cx.run_window(|w| Message::Opened(Window::new(w.as_raw())));
        let mut app = App {
            state,
            discovery,
            running: None,
            window: None,
            start: ElementRef::new(),
            seconds: 0,
            timer: None,
        };
        app.wait_a_second(cx);
        app
    }

    fn update(&mut self, message: Message, cx: &ComponentContext<Self>) {
        let state = &mut self.state;
        match message {
            Message::Opened(window) => {
                window.show_icon();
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
            Message::Resized(size) => state.width = size.width,
            Message::Second => self.second(cx),

            Message::Go(page) => {
                state.page = page;
                state.tiles = None;
                if page == Page::Share {
                    state.settle();
                    self.look_for_tiles(cx);
                }
            }
            Message::Select(index) => state.select(index),
            Message::AskAddress => {
                state.prompt = Some(Prompt::Address {
                    text: String::new(),
                });
            }
            Message::ForgetAddress => {
                state.replace_address(None);
                state.settings.save();
            }

            Message::PlayVideo => self.pick(VIDEO, What::Video, cx),
            Message::PlayMusic => self.pick(MUSIC, What::Audio, cx),
            Message::Picked(what, to) => {
                if let Some(what) = what {
                    self.start(what, to, cx);
                }
            }
            Message::Dropped(files) => {
                let to = state.ready().cloned();
                if let (Some(file), Some(to)) = (files.into_iter().next(), to) {
                    self.start(What::file(file), to, cx);
                }
            }
            Message::Tiles(tiles) => {
                if state.page == Page::Share {
                    state.offer(tiles);
                }
            }
            Message::Choose(source) => state.chosen = Some(source),
            Message::Share => {
                let what = state
                    .chosen_tile()
                    .map(|t| What::Screen(t.source.clone(), t.title.clone()));
                if let (Some(what), Some(to)) = (what, state.ready().cloned()) {
                    self.start(what, to, cx);
                }
            }

            Message::Stop => self.stop(),
            Message::Session(msg) => {
                if matches!(msg, Msg::Ended(_)) {
                    self.running = None;
                    if let Some(discovery) = &self.discovery {
                        discovery.resume();
                    }
                }
                state.handle(msg);
            }
            Message::ShowDetails(show) => {
                if let Some(session) = &mut state.session {
                    session.details = show;
                }
            }
            Message::ShowFailure(show) => {
                if let Some(notice) = &mut state.notice {
                    notice.details = show;
                }
            }
            Message::CopyFailure => {
                if let (Some(window), Some(notice)) = (self.window, &state.notice) {
                    system::copy_text(window, &notice.failure.detail);
                }
            }
            Message::Retry => {
                if let Some(notice) = state.notice.take() {
                    self.start(notice.what, notice.to, cx);
                }
            }
            Message::Dismiss => state.notice = None,

            Message::Typed(text) => {
                if let Some(prompt) = &mut state.prompt {
                    prompt.edit(&text);
                }
            }
            Message::Answered(yes) => self.answered(yes),
            Message::Change(set, value) => {
                set(&mut state.settings, value);
                state.settings.save();
            }
        }
    }

    fn view(&self, _: &(), cx: &mut ViewContext<Self>) -> View {
        cx.on_window_placement(cx.sender().callback(Message::Moved));
        cx.on_window_size(cx.sender().callback(Message::Resized));
        ui::window(&self.state, &self.start, cx)
    }
}

impl Drop for App {
    /// The window was closed.
    fn drop(&mut self) {
        self.state.settings.save();
        // The receiver has to hear that it is over, or it would keep showing
        // the last picture.
        if let Some(running) = &self.running {
            running.stopper.stop();
            let _ = running.ended.recv_timeout(CLOSE_WAIT);
        }
    }
}
