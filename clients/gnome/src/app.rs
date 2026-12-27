//! Carries out what the user asks for: finds receivers, runs sessions, and
//! keeps the [model](crate::model) that the window draws.

use std::cell::{OnceCell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc;
use std::time::Duration;

use adw::prelude::*;
use crabplay_client::{Failure, Job, Msg, Rates};
use crabplay_core::{
    choose_protocol, probe, Device, Discovery, Encoder, Kind, Options, PlayState, Protocol, Remote,
    ScreenSource, Search, Stopper, WifiDirect,
};
use gtk::{gio, glib};

use crate::i18n::{self, gettext, gettext_with};
use crate::model::{
    self, Answer, Home, Limit, Media, Nearby, Phase, Receiver, Session, MUSIC_TYPES, VIDEO_TYPES,
};
use crate::mpris::Mpris;
use crate::settings::{Added, Settings};
use crate::ui::{self, dialogs, Window, ACTIONS};
use crate::APP_ID;

/// How long a search without a result is normal.
const HELP_AFTER: Duration = Duration::from_secs(8);

/// How often a receiver that did not answer at its address is asked again, in
/// seconds.
const ASK_AGAIN: u32 = 15;

/// One that did is asked whether it is still there every so many times.
const ASK_SETTLED: u32 = 4;

/// How far the buttons and keys for it move in a file.
const SKIP: Duration = Duration::from_secs(10);

/// How long a closed window waits for its session to end (the receiver has
/// to answer) before the program quits anyway.
const CLOSE_WAIT: Duration = Duration::from_secs(5);

/// How long checking a PIN takes at most when the receiver does not make the
/// user wait.
const PIN_CHECK: Duration = Duration::from_secs(5);

const NOTIFICATION: &str = "session";

const SIGINT: i32 = 2;
const SIGTERM: i32 = 15;

pub fn run() -> glib::ExitCode {
    i18n::init();
    let application = adw::Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::HANDLES_OPEN)
        .build();
    // There is one window. Launching the program again shows it, even while
    // it is hidden because its session still ends.
    let app: Rc<OnceCell<Rc<App>>> = Rc::default();
    let a = app.clone();
    application.connect_activate(move |application| {
        a.get_or_init(|| App::new(application)).ui.window.present();
    });
    application.connect_open(move |application, files, _| {
        let app = app.get_or_init(|| App::new(application));
        app.ui.window.present();
        if let Some(file) = files.first() {
            app.open_file(file);
        }
    });
    application.run()
}

struct App {
    application: adw::Application,
    ui: Window,
    settings: Rc<RefCell<Settings>>,
    home: RefCell<Home>,
    session: RefCell<Option<Session>>,

    /// All found so far.
    devices: RefCell<Vec<Device>>,
    discovery: Option<Discovery>,
    /// What answered at the addresses that the user added.
    answers: RefCell<HashMap<String, Answer>>,
    /// Methods the user just chose, by the receiver's id: the devices do not
    /// know yet.
    choices: RefCell<HashMap<String, Option<Protocol>>>,
    /// If this computer can do it.
    wifi_direct: OnceCell<WifiDirect>,
    /// Looks for receivers by Wi-Fi Direct.
    search: RefCell<Option<Search>>,

    running: RefCell<Option<Running>>,
    /// While the receiver plays a file by itself.
    mpris: RefCell<Option<Mpris>>,
    /// From the running session's thread.
    messages: async_channel::Sender<Msg>,
}

/// The part of a session that is not for show.
struct Running {
    stopper: Stopper,
    remote: Remote,
    /// Keeps the desktop from going to sleep.
    inhibitor: u32,
    /// The PIN dialog, the last one if there were several.
    pin: Option<adw::AlertDialog>,
}

impl App {
    fn new(application: &adw::Application) -> Rc<App> {
        gtk::Window::set_default_icon_name(APP_ID);
        let settings = Settings::load();
        let ui = Window::new(application);
        ui.window
            .set_default_size(settings.window.0, settings.window.1);
        ui.window.set_maximized(settings.maximized);

        let discovery = Discovery::start(&Options::new())
            .inspect_err(|e| eprintln!("crabplay: cannot search for receivers: {e}"))
            .ok();
        let (messages, incoming) = async_channel::unbounded();
        let app = Rc::new(App {
            application: application.clone(),
            ui,
            settings: Rc::new(RefCell::new(settings)),
            home: RefCell::default(),
            session: RefCell::default(),
            devices: RefCell::default(),
            discovery,
            answers: RefCell::default(),
            choices: RefCell::default(),
            wifi_direct: OnceCell::new(),
            search: RefCell::default(),
            running: RefCell::default(),
            mpris: RefCell::default(),
            messages,
        });
        app.add_actions();
        app.connect_window();
        app.show();
        app.find_receivers();
        app.ask_addresses(false);
        app.find_wifi_direct();

        let a = app.clone();
        glib::timeout_add_seconds_local(1, move || {
            a.find_receivers();
            glib::ControlFlow::Continue
        });
        let (a, mut round) = (app.clone(), 0);
        glib::timeout_add_seconds_local(ASK_AGAIN, move || {
            round = (round + 1) % ASK_SETTLED;
            a.ask_addresses(round == 0);
            glib::ControlFlow::Continue
        });
        let a = app.clone();
        glib::timeout_add_local_once(HELP_AFTER, move || {
            a.home.borrow_mut().help = true;
            a.preselect();
            a.show();
        });
        let a = app.clone();
        glib::spawn_future_local(async move {
            while let Ok(msg) = incoming.recv().await {
                a.handle(msg);
            }
        });
        for signal in [SIGINT, SIGTERM] {
            let a = app.clone();
            glib_unix::unix_signal_add_local(signal, move || {
                a.quit();
                glib::ControlFlow::Continue
            });
        }
        app
    }

    fn add_actions(self: &Rc<Self>) {
        for (name, key) in ACTIONS {
            let keys: &[&str] = if key.is_empty() { &[] } else { &[key] };
            self.application.set_accels_for_action(name, keys);
        }
        self.application
            .set_accels_for_action("app.quit", &["<Control>q"]);
        self.application
            .set_accels_for_action("window.close", &["<Control>w"]);

        let quit = gio::SimpleAction::new("quit", None);
        let app = self.clone();
        quit.connect_activate(move |_, _| app.quit());
        self.application.add_action(&quit);

        self.add_action("share-screen", |app| app.start(Media::Screen));
        self.add_action("play-video", App::choose_video);
        self.add_action("play-music", App::choose_music);
        self.add_action("play-file", |app| {
            let file = app.home.borrow().file.clone();
            if let Some(file) = file {
                app.start(file);
            }
        });
        self.add_action("discard-file", |app| {
            app.home.borrow_mut().file = None;
            app.show();
        });
        self.add_action("add-address", App::ask_address);
        self.add_action("play-pause", App::play_or_pause);
        self.add_action("skip-back", |app| {
            app.seek(app.position().saturating_sub(SKIP));
        });
        self.add_action("skip-forward", |app| app.seek(app.position() + SKIP));
        self.add_action("stop", |app| app.stop());
        self.add_action("try-again", App::try_again);
        self.add_action("try-automatic", |app| {
            let receiver = app.session.borrow().as_ref().map(|s| s.receiver.clone());
            if receiver.is_some_and(|r| app.choose_method(&r, None)) {
                app.try_again();
            }
        });
        self.add_action("choose-other-file", |app| {
            let kind = app.session.borrow().as_ref().map(|s| s.media.kind());
            match kind {
                Some(Kind::Audio) => app.choose_music(),
                _ => app.choose_video(),
            }
        });
        self.add_action("copy-details", |app| {
            if let Some(Phase::Over(failure)) = app.session.borrow().as_ref().map(|s| &s.phase) {
                app.ui.window.clipboard().set_text(&failure.detail);
                app.ui.toast(&gettext("Copied"));
            }
        });
        self.add_action("preferences", |app| {
            ui::preferences(&app.settings).present(Some(&app.ui.window));
        });
        self.add_action("about", |app| {
            dialogs::about().present(Some(&app.ui.window));
        });

        let text = Some(glib::VariantTy::STRING);
        let receiver = gio::SimpleAction::new_stateful("receiver", text, &"".to_variant());
        let app = self.clone();
        receiver.connect_activate(move |_, id| {
            let chosen = id.and_then(|id| app.receiver(id.str()?));
            app.home.borrow_mut().chosen = chosen;
            app.show();
        });
        self.ui.window.add_action(&receiver);
        let remove = gio::SimpleAction::new("remove-address", text);
        let app = self.clone();
        remove.connect_activate(move |_, address| {
            if let Some(address) = address.and_then(glib::Variant::str) {
                app.remember(|s| s.added.retain(|a| a.address != address));
                app.answers.borrow_mut().remove(address);
                app.find_receivers();
            }
        });
        self.ui.window.add_action(&remove);
        let method = gio::SimpleAction::new("choose-method", text);
        let app = self.clone();
        method.connect_activate(move |_, id| {
            if let Some(receiver) = id.and_then(|id| app.receiver(id.str()?)) {
                app.ask_method(&receiver);
            }
        });
        self.ui.window.add_action(&method);

        let seek = gio::SimpleAction::new("seek", Some(glib::VariantTy::DOUBLE));
        let app = self.clone();
        seek.connect_activate(move |_, to| {
            let to = to.and_then(glib::Variant::get);
            // Not a time if it is negative or too large.
            if let Some(Ok(to)) = to.map(Duration::try_from_secs_f64) {
                app.seek(to);
            }
        });
        self.ui.window.add_action(&seek);

        let nearby = gio::SimpleAction::new_stateful("look-nearby", None, &false.to_variant());
        let app = self.clone();
        nearby.connect_change_state(move |action, on| {
            if let Some(on) = on.and_then(glib::Variant::get::<bool>) {
                let on = app.look_nearby(on);
                action.set_state(&on.to_variant());
                app.home.borrow_mut().nearby = Some(if on { Nearby::On } else { Nearby::Off });
                if let (Some(discovery), false) = (&app.discovery, on) {
                    discovery.set_direct(Vec::new());
                }
                app.find_receivers();
                app.show();
            }
        });
        self.ui.window.add_action(&nearby);
    }

    fn add_action(self: &Rc<Self>, name: &str, run: impl Fn(&Rc<App>) + 'static) {
        let action = gio::SimpleAction::new(name, None);
        let app = self.clone();
        action.connect_activate(move |action, _| {
            // Shortcuts work behind a dialog, too. Stopping has to.
            if app.ui.window.visible_dialog().is_none() || action.name() == "stop" {
                run(&app);
            }
        });
        self.ui.window.add_action(&action);
    }

    fn connect_window(self: &Rc<Self>) {
        let app = self.clone();
        self.ui.connect_left_session(move || {
            // Also when the program went back; then it is gone already.
            app.session.borrow_mut().take_if(|s| s.is_over());
            app.show();
        });
        let app = self.clone();
        let free =
            move || app.running.borrow().is_none() && app.ui.window.visible_dialog().is_none();
        let app = self.clone();
        self.ui.connect_dropped(free, move |files| {
            let [file] = files.as_slice() else {
                app.ui.toast(&gettext("Drop one file at a time"));
                return;
            };
            app.open_file(file);
            // Unlike a file opened from elsewhere, it was dropped with the
            // receiver in view.
            let file = app.home.borrow().file.clone();
            if let Some(file) = file.filter(|file| app.can_start(file.kind())) {
                app.start(file);
            }
        });
        let app = self.clone();
        self.ui.window.connect_is_active_notify(move |window| {
            if window.is_active() {
                app.application.withdraw_notification(NOTIFICATION);
            }
        });
        let app = self.clone();
        self.ui.window.connect_close_request(move |_| {
            app.quit();
            glib::Propagation::Stop
        });
    }

    /// Draws the state, and allows the actions that make sense in it.
    fn show(&self) {
        // Copies: leaving the session's view comes back here.
        let (home, session) = (self.home.borrow().clone(), self.session.borrow().clone());
        let selected = home.chosen.as_ref().map(Receiver::id).unwrap_or_default();
        self.ui
            .window
            .change_action_state("receiver", &selected.to_variant());
        for (name, kind) in [
            ("share-screen", Some(Kind::Screen)),
            ("play-video", Some(Kind::Video)),
            ("play-music", Some(Kind::Audio)),
            ("play-file", home.file.as_ref().map(Media::kind)),
        ] {
            self.enable(name, kind.is_some_and(|kind| self.can_start(kind)));
        }
        let phase = session.as_ref().map(|s| &s.phase);
        let stoppable = !matches!(phase, None | Some(Phase::Stopping | Phase::Over(_)));
        self.enable("stop", stoppable);
        let there = matches!(phase, Some(Phase::Playing | Phase::Reconnecting));
        let playback = session.as_ref().and_then(|s| s.playback).filter(|_| there);
        self.enable("play-pause", playback.is_some());
        for name in ["seek", "skip-back", "skip-forward"] {
            self.enable(name, playback.is_some_and(|p| p.seekable));
        }
        for name in ["try-again", "try-automatic", "choose-other-file"] {
            self.enable(name, matches!(phase, Some(Phase::Over(_))));
        }
        // It counts for the next session.
        self.enable("preferences", self.running.borrow().is_none());
        self.enable("add-address", phase.is_none());
        self.ui.show(&home, session.as_ref());
        self.show_to_desktop(session.filter(|_| playback.is_some()));
    }

    /// Has the desktop's media controls show a file that the receiver plays.
    fn show_to_desktop(&self, session: Option<Session>) {
        let mut mpris = self.mpris.borrow_mut();
        match (&*mpris, session) {
            (Some(mpris), Some(session)) => mpris.show(&session),
            (None, Some(session)) => {
                *mpris = Mpris::new(&self.application, &self.ui.window, session);
            }
            (_, None) => *mpris = None,
        }
    }

    fn enable(&self, action: &str, enabled: bool) {
        let action = self.ui.window.lookup_action(action);
        if let Some(action) = action.and_downcast::<gio::SimpleAction>() {
            action.set_enabled(enabled);
        }
    }

    /// Keeps a choice for the next run, too.
    fn remember(&self, change: impl FnOnce(&mut Settings)) {
        let mut settings = self.settings.borrow_mut();
        change(&mut settings);
        settings.save();
    }

    // The receivers.

    fn find_receivers(&self) {
        let before = self.home.borrow().clone();
        if let Some(discovery) = &self.discovery {
            if let Some(search) = &*self.search.borrow() {
                discovery.set_direct(search.peers());
                self.home.borrow_mut().nearby = Some(if search.is_refused() {
                    Nearby::NoWifi
                } else {
                    Nearby::On
                });
            }
            self.devices.replace(discovery.devices());
        }
        self.forget_found_addresses();
        let added = self.settings.borrow().added.clone();
        let receivers = model::receivers(&self.devices.borrow(), &added, &self.answers.borrow());
        self.home.borrow_mut().update(receivers);
        self.choices
            .borrow_mut()
            .retain(|id, choice| !self.home.borrow_mut().choose(id, *choice));
        if *self.home.borrow() == before {
            return;
        }
        self.preselect();
        self.show();
        let away = |home: &Home| home.chosen.as_ref().is_some_and(|r| r.away);
        let home = self.home.borrow();
        if let (Some(chosen), true, false) = (&home.chosen, away(&home), away(&before)) {
            self.ui
                .announce(&gettext_with("{} is no longer available", &chosen.name));
        }
    }

    fn preselect(&self) {
        let mut home = self.home.borrow_mut();
        let chosen = home.chosen.is_some();
        home.preselect(&self.settings.borrow().receiver);
        if let (false, Some(now)) = (chosen, &home.chosen) {
            self.ui.announce(&gettext_with("{} is selected", &now.name));
        }
    }

    /// The one that an action is about, by its id.
    fn receiver(&self, id: &str) -> Option<Receiver> {
        let home = self.home.borrow();
        home.receivers.iter().find(|r| r.id() == id).cloned()
    }

    fn ask_method(self: &Rc<Self>, receiver: &Receiver) {
        let (app, asked) = (self.clone(), receiver.clone());
        let dialog = dialogs::method(receiver, move |method| {
            app.choose_method(&asked, method);
        });
        dialog.present(Some(&self.ui.window));
    }

    /// Always connects to `receiver` with `method` from now on, or with what
    /// suits best. Returns whether that is saved.
    fn choose_method(&self, receiver: &Receiver, method: Option<Protocol>) -> bool {
        let Some(device) = &receiver.device else {
            return false;
        };
        if let Err(e) = choose_protocol(device, method, &Options::new()) {
            eprintln!("crabplay: cannot save the method: {e}");
            self.ui.toast(&gettext("The choice could not be saved"));
            return false;
        }
        let id = receiver.id().to_owned();
        self.choices.borrow_mut().insert(id, method);
        self.find_receivers();
        true
    }

    /// The receiver that the search found at an address the user added.
    fn found_at(&self, address: &str) -> Option<Receiver> {
        let devices = self.devices.borrow();
        let mut there = devices.iter().filter(|d| d.is_at(address));
        there.find_map(Receiver::found)
    }

    /// An address the user added is of no use once its receiver is found.
    fn forget_found_addresses(&self) {
        let added = self.settings.borrow().added.clone();
        for Added { address, .. } in added {
            let Some(found) = self.found_at(&address) else {
                continue;
            };
            let mut home = self.home.borrow_mut();
            if home.chosen.as_ref().is_some_and(|r| r.id() == address) {
                home.chosen = Some(found.clone());
            }
            self.remember(|s| {
                s.added.retain(|a| a.address != address);
                if s.receiver.contains(&address) {
                    s.receiver = found.ids;
                }
            });
        }
    }

    fn ask_address(self: &Rc<Self>) {
        let app = self.clone();
        let dialog = dialogs::address(move |address| {
            app.remember(|s| {
                if s.added.iter().all(|a| a.address != address) {
                    s.added.push(Added {
                        address: address.clone(),
                        name: None,
                    });
                }
            });
            app.find_receivers();
            // The search may have found it, too.
            let added = app.receiver(&address).or_else(|| app.found_at(&address));
            app.home.borrow_mut().chosen = added;
            app.show();
            app.ask_addresses(false);
        });
        dialog.present(Some(&self.ui.window));
    }

    /// Asks who is at the addresses that the user added: where nobody has
    /// answered, or at `all` of them.
    fn ask_addresses(self: &Rc<Self>, all: bool) {
        if self.running.borrow().is_some() {
            return;
        }
        let added = self.settings.borrow().added.clone();
        for Added { address, name } in added {
            let settled = self.answers.borrow().get(&address).map(Answer::is_settled);
            if settled == Some(true) && !all {
                continue;
            }
            let app = self.clone();
            glib::spawn_future_local(async move {
                let asked = address.clone();
                let answer = gio::spawn_blocking(move || probe(&asked, &Options::new()));
                let device = answer.await.ok().and_then(Result::ok);
                let new = device.as_ref().and_then(|d| model::name_at(d, &address));
                if let Some(new) = new.filter(|new| name.as_deref() != Some(*new)) {
                    if name.is_none() {
                        app.ui.toast(&gettext_with("Found {}", new));
                    }
                    app.remember(|s| {
                        if let Some(added) = s.added.iter_mut().find(|a| a.address == address) {
                            added.name = Some(new.to_owned());
                        }
                    });
                }
                // Not for one that was removed meanwhile.
                if app
                    .settings
                    .borrow()
                    .added
                    .iter()
                    .any(|a| a.address == address)
                {
                    let mut answers = app.answers.borrow_mut();
                    answers.entry(address).or_default().update(device);
                }
                app.find_receivers();
            });
        }
    }

    // Wi-Fi Direct.

    fn find_wifi_direct(self: &Rc<Self>) {
        let app = self.clone();
        glib::spawn_future_local(async move {
            if let Ok(Some(wifi)) = gio::spawn_blocking(WifiDirect::find).await {
                app.wifi_direct.get_or_init(|| wifi);
                app.home.borrow_mut().nearby = Some(Nearby::Off);
                app.show();
            }
        });
    }

    /// Returns whether it looks for them now.
    fn look_nearby(&self, on: bool) -> bool {
        let wifi = self.wifi_direct.get().filter(|_| on);
        let search = wifi.map(WifiDirect::search);
        if let Some(Err(e)) = &search {
            eprintln!("crabplay: cannot look for Miracast devices: {e}");
            self.ui.toast(&gettext("The search did not start"));
        }
        self.search.replace(search.and_then(Result::ok));
        self.search.borrow().is_some()
    }

    // Files.

    fn choose_video(self: &Rc<Self>) {
        let (title, files) = (gettext("Play a Video"), gettext("Videos"));
        self.choose_file(&title, &files, &VIDEO_TYPES, Media::Video);
    }

    fn choose_music(self: &Rc<Self>) {
        let (title, files) = (gettext("Play Music"), gettext("Music"));
        self.choose_file(&title, &files, &MUSIC_TYPES, Media::Music);
    }

    /// Plays a file as what the user wants it to be, whatever its type says:
    /// a video's can be music as well.
    fn choose_file(
        self: &Rc<Self>,
        title: &str,
        files: &str,
        types: &[&str],
        media: fn(PathBuf) -> Media,
    ) {
        let filters = gio::ListStore::new::<gtk::FileFilter>();
        let known = gtk::FileFilter::new();
        known.set_name(Some(files));
        types.iter().for_each(|mime| known.add_mime_type(mime));
        filters.append(&known);
        // For those whose type the desktop does not know.
        let all = gtk::FileFilter::new();
        all.set_name(Some(&gettext("All Files")));
        all.add_pattern("*");
        filters.append(&all);
        let dialog = gtk::FileDialog::builder()
            .title(title)
            .filters(&filters)
            .build();
        let app = self.clone();
        // The list may change while the user looks for the file.
        let receiver = self.home.borrow().chosen.clone();
        dialog.open(Some(&self.ui.window), gio::Cancellable::NONE, move |file| {
            // An error is the user closing the dialog.
            let path = file.ok().and_then(|f| app.path(&f));
            if let (Some(path), Some(receiver)) = (path, receiver) {
                app.start_on(media(path), receiver, Duration::ZERO);
            }
        });
    }

    /// Offers to play a file that did not come through the app's own
    /// buttons.
    fn open_file(&self, file: &gio::File) {
        if let Some(media) = self.media(file) {
            if self.running.borrow().is_some() {
                self.ui.toast(&gettext_with(
                    "“{}” can play once this is stopped",
                    &media.title(),
                ));
            }
            self.home.borrow_mut().file = Some(media);
            // Not what went wrong before.
            self.session.borrow_mut().take_if(|s| s.is_over());
            self.show();
        }
    }

    /// Where `file` is; says so if it cannot be played from there.
    fn path(&self, file: &gio::File) -> Option<PathBuf> {
        let path = file.path();
        if path.is_none() {
            self.ui
                .toast(&gettext("Only files on this computer can be played"));
        }
        path
    }

    /// What is in `file`; says so if it cannot be played.
    fn media(&self, file: &gio::File) -> Option<Media> {
        let path = self.path(file)?;
        let mime = file
            .query_info(
                gio::FILE_ATTRIBUTE_STANDARD_CONTENT_TYPE,
                gio::FileQueryInfoFlags::NONE,
                gio::Cancellable::NONE,
            )
            .ok()
            .and_then(|info| gio::content_type_get_mime_type(&info.content_type()?))
            .unwrap_or_default();
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let media = Media::from_file(path.clone(), &mime);
        if media.is_none() {
            self.ui
                .toast(&gettext_with("“{}” is neither a video nor music", &name));
        }
        media
    }

    // Sessions.

    fn can_start(&self, kind: Kind) -> bool {
        self.home.borrow().can_play(kind) && self.running.borrow().is_none()
    }

    /// Sends `media` to the chosen receiver.
    fn start(&self, media: Media) {
        let receiver = self.home.borrow().chosen.clone();
        if let Some(receiver) = receiver {
            self.start_on(media, receiver, Duration::ZERO);
        }
    }

    /// Goes on with what ended.
    fn try_again(self: &Rc<Self>) {
        let session = self.session.borrow().clone();
        if let Some(session) = session {
            let place = session.place();
            self.start_on(session.media, session.receiver, place);
        }
    }

    /// Sends `media` to `receiver`, a file from the place `start` on.
    fn start_on(&self, media: Media, receiver: Receiver, start: Duration) {
        // A file dialog can outlast the start of another session.
        if self.running.borrow().is_some() {
            return;
        }
        // It may have been found since the user chose its address.
        let found = receiver.address.as_deref().and_then(|a| self.found_at(a));
        let receiver = found.unwrap_or_else(|| self.home.borrow().latest(receiver));
        self.home.borrow_mut().chosen = Some(receiver.clone());
        self.remember(|s| s.receiver = receiver.ids.clone());

        // The laptop's own screen may go dark while it plays a file.
        let mut awake = gtk::ApplicationInhibitFlags::SUSPEND;
        if media == Media::Screen {
            awake |= gtk::ApplicationInhibitFlags::IDLE;
        }
        let inhibitor = self.application.inhibit(
            Some(&self.ui.window),
            awake,
            Some(&gettext("Playing on a TV")),
        );
        let settings = self.settings.borrow().clone();
        let messages = self.messages.clone();
        let control = crabplay_client::start(
            job(&media, &settings),
            self.options(&media, &receiver, &settings).start_at(start),
            settings.sound,
            move |msg| {
                let _ = messages.send_blocking(msg);
            },
        );
        self.running.replace(Some(Running {
            stopper: control.stopper,
            remote: control.remote,
            inhibitor,
            pin: None,
        }));
        // Their searches compete with the stream for the Wi-Fi.
        self.look_nearby(false);
        if let Some(discovery) = &self.discovery {
            discovery.pause();
        }
        self.home.borrow_mut().file = None;
        let artwork = artwork(&media);
        let mut session = Session::new(media, artwork, receiver);
        session.start = start;
        session.limit = Limit::of(&settings);
        self.session.replace(Some(session));
        self.show();
    }

    fn options(&self, media: &Media, receiver: &Receiver, settings: &Settings) -> Options {
        let mut options = match (&receiver.address, &receiver.device) {
            (None, Some(device)) => Options::new().to_device(device),
            (address, _) => Options::new().to(address.as_ref().unwrap_or(&receiver.name)),
        };
        if let Some(wifi) = self.wifi_direct.get() {
            options = options.direct(wifi.link());
        }
        if !settings.hardware_encoding {
            options = options.encoder(Encoder::X264);
        }
        if settings.latency_ms > 0 {
            options = options.latency(Duration::from_millis(settings.latency_ms.into()));
        }
        // A music file gets a title card of its own size.
        if let (Some((width, height)), false) = (settings.size, matches!(media, Media::Music(_))) {
            options = options.size(width, height);
        }
        if *media == Media::Screen {
            options = options.fps(settings.fps);
        }
        options
    }

    fn handle(self: &Rc<Self>, msg: Msg) {
        if let Some(session) = &mut *self.session.borrow_mut() {
            session.update(&msg);
        }
        match msg {
            // At its end, another one starts where the receiver was.
            Msg::Rates(rates) if self.missed(&rates) => {
                if let Some(running) = &*self.running.borrow() {
                    running.stopper.stop();
                }
            }
            Msg::Pin(_, answer) => self.ask_pin(answer),
            Msg::Ended(failure) => return self.ended(failure),
            _ => {}
        }
        self.show();
    }

    fn missed(&self, rates: &Rates) -> bool {
        let session = self.session.borrow();
        session.as_ref().is_some_and(|s| s.missed(rates))
    }

    fn ask_pin(self: &Rc<Self>, answer: mpsc::Sender<String>) {
        let mut running = self.running.borrow_mut();
        // After a stop, dropping `answer` ends the pairing.
        let Some(running) = running.as_mut().filter(|r| !r.stopper.stopped()) else {
            return;
        };
        let session = self.session.borrow();
        let receiver = session.as_ref().map(|s| s.receiver.name.as_str());
        let again = running.pin.is_some();
        let app = self.clone();
        let dialog = dialogs::pin(receiver.unwrap_or_default(), again, move |pin| {
            let _ = answer.send(pin);
            glib::timeout_add_local_once(PIN_CHECK, move || app.checks_slowly());
        });
        dialog.present(Some(&self.ui.window));
        close_pin(&mut running.pin);
        running.pin = Some(dialog);
    }

    /// Says why, if the receiver still has not taken the PIN.
    fn checks_slowly(&self) {
        // While it asks for the next one, that is what it waits for.
        if self.ui.window.visible_dialog().is_some() {
            return;
        }
        if let Some(Session {
            phase: Phase::Pairing { slow },
            ..
        }) = &mut *self.session.borrow_mut()
        {
            *slow = true;
        }
        self.show();
    }

    fn play_or_pause(self: &Rc<Self>) {
        let playback = self.session.borrow().as_ref().and_then(|s| s.playback);
        if let (Some(running), Some(playback)) = (&*self.running.borrow(), playback) {
            // The receiver says when it has done so.
            running
                .remote
                .set_playing(playback.state == PlayState::Paused);
        }
    }

    /// Where the file is that plays.
    fn position(&self) -> Duration {
        let session = self.session.borrow();
        session.as_ref().map(Session::position).unwrap_or_default()
    }

    fn seek(&self, to: Duration) {
        if let (Some(running), Some(session)) =
            (&*self.running.borrow(), &mut *self.session.borrow_mut())
        {
            running.remote.seek(session.seek(to));
        }
        self.show();
    }

    fn stop(&self) {
        if let Some(running) = &mut *self.running.borrow_mut() {
            running.stopper.stop();
            close_pin(&mut running.pin);
        }
        if let Some(session) = &mut *self.session.borrow_mut() {
            session.phase = Phase::Stopping;
        }
        self.show();
    }

    fn ended(self: &Rc<Self>, failure: Option<Failure>) {
        if let Some(mut running) = self.running.take() {
            close_pin(&mut running.pin);
            if running.inhibitor != 0 {
                self.application.uninhibit(running.inhibitor);
            }
        }
        if let Some(discovery) = &self.discovery {
            discovery.resume();
        }
        let nearby = self.home.borrow().nearby;
        if matches!(nearby, Some(Nearby::On | Nearby::NoWifi)) {
            let window = &self.ui.window;
            window.change_action_state("look-nearby", &true.to_variant());
        }
        let Some(mut session) = self.session.take() else {
            return self.quit_if_closed();
        };
        if failure.is_none() && session.goes_on() {
            let place = session.place();
            return self.start_on(session.media, session.receiver, place);
        }
        let mut news = None;
        if let Some(failure) = failure {
            let (title, hint) = session.explain(failure.reason);
            self.notify(&title, &hint);
            session.phase = Phase::Over(failure);
            self.session.replace(Some(session));
        } else if session.played && session.phase != Phase::Stopping {
            // Played to its end, or stopped from the desktop's own controls.
            let text = match &session.media {
                Media::Screen => gettext("Screen sharing has ended"),
                file => gettext_with("“{}” has ended", &file.title()),
            };
            self.notify(&text, "");
            news = Some(text);
        }
        self.ask_addresses(false);
        self.show();
        if let Some(text) = news {
            self.ui.toast(&text);
        }
        self.quit_if_closed();
    }

    /// For a user who does something else meanwhile.
    fn notify(&self, title: &str, body: &str) {
        if !self.ui.window.is_active() {
            let notification = gio::Notification::new(title);
            if !body.is_empty() {
                notification.set_body(Some(body));
            }
            self.application
                .send_notification(Some(NOTIFICATION), &notification);
        }
    }

    // The end.

    /// Closes the window and quits once the session has ended: otherwise the
    /// receiver would keep showing its last picture.
    fn quit(self: &Rc<Self>) {
        let window = &self.ui.window;
        self.remember(|s| {
            s.window = window.default_size();
            s.maximized = window.is_maximized();
        });
        window.set_visible(false);
        if self.running.borrow().is_none() {
            return self.application.quit();
        }
        self.stop();
        let app = self.clone();
        glib::timeout_add_local_once(CLOSE_WAIT, move || app.quit_if_closed());
    }

    /// Unless the user launched it again meanwhile.
    fn quit_if_closed(&self) {
        if !self.ui.window.is_visible() {
            self.application.quit();
        }
    }
}

fn job(media: &Media, settings: &Settings) -> Job {
    match media {
        Media::Video(path) => Job::Video(path.clone()),
        Media::Music(path) => Job::Audio(path.clone()),
        Media::Screen if settings.pick && ScreenSource::can_pick() => {
            Job::Screen(ScreenSource::Pick)
        }
        Media::Screen => Job::Screen(ScreenSource::Main),
    }
}

/// The picture that the file manager shows for a file.
fn artwork(media: &Media) -> Option<PathBuf> {
    let (Media::Video(path) | Media::Music(path)) = media else {
        return None;
    };
    let thumbnail = gio::FILE_ATTRIBUTE_THUMBNAIL_PATH;
    let file = gio::File::for_path(path);
    let info = file.query_info(
        thumbnail,
        gio::FileQueryInfoFlags::NONE,
        gio::Cancellable::NONE,
    );
    info.ok()?
        .attribute_byte_string(thumbnail)
        .map(PathBuf::from)
}

/// Closing the dialog gives the pairing up, if it still waits.
fn close_pin(dialog: &mut Option<adw::AlertDialog>) {
    if let Some(dialog) = dialog.take() {
        dialog.force_close();
    }
}
