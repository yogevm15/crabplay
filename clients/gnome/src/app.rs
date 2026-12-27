//! Carries out what the user asks for: finds receivers, runs sessions, and
//! keeps the [model](crate::model) that the window draws.

use std::cell::{OnceCell, RefCell};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc;
use std::time::Duration;

use adw::prelude::*;
use crabplay_client::{Failure, Job, Msg};
use crabplay_core::{Device, Discovery, Encoder, Options, ScreenSource, Stopper};
use gtk::{gio, glib};

use crate::i18n::{self, gettext, gettext_with};
use crate::model::{
    self, explain, Home, Media, Phase, Receiver, Session, MUSIC_TYPES, VIDEO_TYPES,
};
use crate::settings::{Added, Settings};
use crate::ui::{self, dialogs, Window, ACTIONS};
use crate::APP_ID;

/// How long a search without a result is normal.
const HELP_AFTER: Duration = Duration::from_secs(8);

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
    running: RefCell<Option<Running>>,
    /// From the running session's thread.
    messages: async_channel::Sender<Msg>,
}

/// The part of a session that is not for show.
struct Running {
    stopper: Stopper,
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
            running: RefCell::default(),
            messages,
        });
        app.add_actions();
        app.connect_window();
        app.show();
        app.find_receivers();
        app.ask_names();

        let a = app.clone();
        glib::timeout_add_seconds_local(1, move || {
            a.find_receivers();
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
        for (name, keys) in ACTIONS {
            let keys: &[&str] = if keys.is_empty() { &[] } else { &[keys] };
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
        self.add_action("play-video", |app| {
            let (title, files) = (gettext("Play a Video"), gettext("Videos"));
            app.choose_file(&title, &files, &VIDEO_TYPES, Media::Video);
        });
        self.add_action("play-music", |app| {
            let (title, files) = (gettext("Play Music"), gettext("Music"));
            app.choose_file(&title, &files, &MUSIC_TYPES, Media::Music);
        });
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
        self.add_action("stop", |app| app.stop());
        self.add_action("try-again", |app| {
            let session = app.session.borrow().clone();
            if let Some(session) = session {
                app.start_on(session.media, session.receiver);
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
            app.home.borrow_mut().chosen = id.and_then(glib::Variant::get);
            app.show();
        });
        self.ui.window.add_action(&receiver);
        let remove = gio::SimpleAction::new("remove-address", text);
        let app = self.clone();
        remove.connect_activate(move |_, address| {
            let address = address.and_then(glib::Variant::get::<String>);
            app.remember(|s| s.added.retain(|a| Some(&a.address) != address.as_ref()));
            // Another one can be preselected now.
            if app.home.borrow().chosen == address {
                app.home.borrow_mut().chosen = None;
            }
            app.find_receivers();
        });
        self.ui.window.add_action(&remove);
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
            if let (Some(file), true) = (file, app.can_start()) {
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
        let selected = home.selected().map(Receiver::id).unwrap_or_default();
        self.ui
            .window
            .change_action_state("receiver", &selected.to_variant());
        for name in ["share-screen", "play-video", "play-music", "play-file"] {
            self.enable(name, self.can_start());
        }
        let phase = session.as_ref().map(|s| &s.phase);
        let stoppable = !matches!(phase, None | Some(Phase::Stopping | Phase::Over(_)));
        self.enable("stop", stoppable);
        self.enable("try-again", matches!(phase, Some(Phase::Over(_))));
        // It counts for the next session.
        self.enable("preferences", self.running.borrow().is_none());
        self.enable("add-address", phase.is_none());
        self.ui.show(&home, session.as_ref());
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
        if let Some(discovery) = &self.discovery {
            self.devices.replace(discovery.devices());
        }
        self.forget_found_addresses();
        let receivers = model::receivers(&self.devices.borrow(), &self.settings.borrow().added);
        if self.home.borrow().receivers == receivers {
            return;
        }
        let was = self.home.borrow().selected().cloned();
        self.home.borrow_mut().receivers = receivers;
        self.preselect();
        self.show();
        if let (Some(was), None) = (was, self.home.borrow().selected()) {
            self.ui
                .announce(&gettext_with("{} is no longer available", &was.name));
        }
    }

    fn preselect(&self) {
        let mut home = self.home.borrow_mut();
        let was = home.selected().cloned();
        home.preselect(self.settings.borrow().receiver.as_deref());
        if let (None, Some(now)) = (was, home.selected()) {
            self.ui.announce(&gettext_with("{} is selected", &now.name));
        }
    }

    /// The receiver that the search found at an address the user added.
    fn found_at(&self, address: &str) -> Option<Receiver> {
        let devices = self.devices.borrow();
        let mut there = devices.iter().filter(|d| is_at(d, address));
        there.find_map(Receiver::found)
    }

    /// An address the user added is of no use once its receiver is found.
    fn forget_found_addresses(&self) {
        let added = self.settings.borrow().added.clone();
        for Added { address, .. } in added {
            let Some(Receiver { name, .. }) = self.found_at(&address) else {
                continue;
            };
            let mut home = self.home.borrow_mut();
            if home.chosen.as_ref() == Some(&address) {
                home.chosen = Some(name.clone());
            }
            self.remember(|s| {
                s.added.retain(|a| a.address != address);
                if s.receiver.as_ref() == Some(&address) {
                    s.receiver = Some(name);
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
            // Before the search, which replaces it if it finds a name.
            app.home.borrow_mut().chosen = Some(address);
            app.find_receivers();
            app.show();
            app.ask_names();
        });
        dialog.present(Some(&self.ui.window));
    }

    /// Asks the receivers that the user added for their names: nobody knows
    /// a TV by its address.
    fn ask_names(self: &Rc<Self>) {
        let added = self.settings.borrow().added.clone();
        for Added { address, .. } in added.into_iter().filter(|a| a.name.is_none()) {
            let app = self.clone();
            glib::spawn_future_local(async move {
                let asked = address.clone();
                let name = gio::spawn_blocking(move || crabplay_core::receiver_name(&asked));
                // One that is off is asked again after it played something.
                let Ok(Ok(Some(name))) = name.await else {
                    return;
                };
                app.remember(|s| {
                    if let Some(added) = s.added.iter_mut().find(|a| a.address == address) {
                        added.name = Some(name);
                    }
                });
                app.find_receivers();
            });
        }
    }

    // Files.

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
        let receiver = self.home.borrow().selected().cloned();
        dialog.open(Some(&self.ui.window), gio::Cancellable::NONE, move |file| {
            // An error is the user closing the dialog.
            let path = file.ok().and_then(|f| app.path(&f));
            if let (Some(path), Some(receiver)) = (path, receiver) {
                app.start_on(media(path), receiver);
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

    fn can_start(&self) -> bool {
        self.home.borrow().selected().is_some() && self.running.borrow().is_none()
    }

    /// Sends `media` to the selected receiver.
    fn start(&self, media: Media) {
        let receiver = self.home.borrow().selected().cloned();
        if let Some(receiver) = receiver {
            self.start_on(media, receiver);
        }
    }

    fn start_on(&self, media: Media, receiver: Receiver) {
        // A file dialog can outlast the start of another session.
        if self.running.borrow().is_some() {
            return;
        }
        // It may have been found since the user chose its address.
        let found = receiver.address.as_deref().and_then(|a| self.found_at(a));
        let receiver = found.unwrap_or(receiver);
        self.home.borrow_mut().chosen = Some(receiver.id().to_owned());
        self.remember(|s| s.receiver = Some(receiver.id().to_owned()));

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
        let stopper = crabplay_client::start(
            job(&media, &settings),
            self.options(&media, &receiver, &settings),
            settings.sound,
            move |msg| {
                let _ = messages.send_blocking(msg);
            },
        );
        self.running.replace(Some(Running {
            stopper,
            inhibitor,
            pin: None,
        }));
        // Its multicasts compete with the stream for the Wi-Fi.
        if let Some(discovery) = &self.discovery {
            discovery.pause();
        }
        self.home.borrow_mut().file = None;
        let artwork = artwork(&media);
        self.session
            .replace(Some(Session::new(media, artwork, receiver)));
        self.show();
    }

    fn options(&self, media: &Media, receiver: &Receiver, settings: &Settings) -> Options {
        let devices = self.devices.borrow();
        let mut options = match devices.iter().find(|d| d.name == receiver.id()) {
            Some(device) => Options::new().to_device(device),
            // An address, or it just went away.
            None => Options::new().to(receiver.id()),
        };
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
            Msg::Pin(_, answer) => self.ask_pin(answer),
            Msg::Ended(failure) => return self.ended(failure),
            _ => {}
        }
        self.show();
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
        let Some(mut session) = self.session.take() else {
            return self.quit_if_closed();
        };
        let mut news = None;
        if let Some(failure) = failure {
            let (title, hint) = explain(failure.reason, &session.receiver.name);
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
        self.ask_names();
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

/// Whether an address the user typed is this device's.
fn is_at(device: &Device, address: &str) -> bool {
    let port = device.airplay.as_ref().map(|a| a.endpoint.port);
    device.addresses.iter().any(|ip| {
        address == ip.to_string()
            || port.is_some_and(|port| address == SocketAddr::from((*ip, port)).to_string())
    })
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
