//! The window and what happens in it.

use std::cell::{Cell, OnceCell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use adw::prelude::*;
use crabplay_client::{Job, Msg};
use crabplay_core::{Device, Discovery, Encoder, Options, ScreenSource, Stopper};
use gtk::{gio, glib};

use crate::choices::{self, Limits, Probes};
use crate::settings::Settings;

/// How long a closed window waits for its session to end (the receiver has
/// to answer) before the program quits anyway.
const CLOSE_WAIT: Duration = Duration::from_secs(5);

const SIGINT: i32 = 2;
const SIGTERM: i32 = 15;

/// From the worker threads to the UI.
enum Event {
    Job(Msg),
    /// What the receiver of this name at this address takes; `None` when it
    /// did not answer.
    Limits(String, (String, u16), Option<Limits>),
}

struct App {
    application: adw::Application,
    window: adw::ApplicationWindow,
    toasts: adw::ToastOverlay,
    /// The names of `devices`.
    names: gtk::StringList,
    device_row: adw::ComboRow,
    send_group: adw::PreferencesGroup,
    status_row: adw::ActionRow,
    stop_button: gtk::Button,
    fps_row: adw::ComboRow,
    size_row: adw::ComboRow,

    events: async_channel::Sender<Event>,
    settings: RefCell<Settings>,
    /// The receivers found so far, as listed.
    devices: RefCell<Vec<Device>>,
    probes: RefCell<Probes>,
    discovery: OnceCell<Discovery>,
    session: RefCell<Option<Running>>,
    /// The user chose or used the selected receiver.
    settled: Cell<bool>,
    /// The program changes the rows: that is not the user choosing.
    filling: Cell<bool>,
}

/// The session under way.
struct Running {
    stopper: Stopper,
    /// Keeps the desktop from going to sleep.
    inhibitor: u32,
    /// The PIN dialog, while it is open.
    pin: Option<adw::AlertDialog>,
}

/// Opens the window.
pub fn open(application: &adw::Application) {
    let settings = Settings::load();

    let names = gtk::StringList::new(&[]);
    let device_row = adw::ComboRow::builder()
        .title("Receiver")
        .subtitle("Looking for AirPlay receivers…")
        .use_markup(false)
        .model(&names)
        .build();
    let receiver_group = group("Receiver", &[device_row.upcast_ref()]);

    let video_row = action_row(
        "Video file",
        "Play a video to the receiver",
        "video-x-generic-symbolic",
    );
    let audio_row = action_row(
        "Audio file",
        "Play music or any audio file",
        "audio-x-generic-symbolic",
    );
    let screen_row = action_row(
        "Share screen",
        "Mirror your screen (the desktop asks which one)",
        "video-display-symbolic",
    );
    let send_group = group(
        "Send",
        &[
            video_row.upcast_ref(),
            audio_row.upcast_ref(),
            screen_row.upcast_ref(),
        ],
    );

    let stop_button = gtk::Button::builder()
        .label("Stop")
        .valign(gtk::Align::Center)
        .sensitive(false)
        .css_classes(["destructive-action"])
        .build();
    // File names and errors are not markup, and errors may be long.
    let status_row = adw::ActionRow::builder()
        .title("Idle")
        .use_markup(false)
        .subtitle_lines(0)
        .build();
    status_row.add_suffix(&stop_button);
    let status_group = group("Now", &[status_row.upcast_ref()]);

    let fps_row = adw::ComboRow::builder()
        .title("Frame rate")
        .subtitle("For screen sharing")
        .build();
    let size_row = adw::ComboRow::builder()
        .title("Resolution")
        .subtitle("Largest picture sent")
        .build();
    let latency_row = adw::SpinRow::with_range(0.0, 1000.0, 10.0);
    latency_row.set_title("Latency");
    latency_row.set_subtitle("Milliseconds; 0 picks automatically");
    latency_row.set_value(settings.latency_ms.into());
    let sound_row = switch_row("Send sound", "", settings.sound);
    let pick_row = switch_row(
        "Ask what to share every time",
        "Otherwise the last screen chosen is reused",
        settings.pick,
    );
    let hardware_row = switch_row(
        "Hardware encoding",
        "Let the graphics card compress the picture if it can",
        settings.hardware_encoding,
    );
    let options_group = group(
        "Options",
        &[
            fps_row.upcast_ref(),
            size_row.upcast_ref(),
            latency_row.upcast_ref(),
            sound_row.upcast_ref(),
            pick_row.upcast_ref(),
            hardware_row.upcast_ref(),
        ],
    );

    let page = adw::PreferencesPage::new();
    for g in [&receiver_group, &send_group, &status_group, &options_group] {
        page.add(g);
    }
    let view = adw::ToolbarView::new();
    view.add_top_bar(&adw::HeaderBar::new());
    view.set_content(Some(&page));
    let toasts = adw::ToastOverlay::new();
    toasts.set_child(Some(&view));
    let window = adw::ApplicationWindow::builder()
        .application(application)
        .title("CrabPlay")
        .default_width(480)
        .default_height(720)
        .content(&toasts)
        .build();

    let (events, incoming) = async_channel::unbounded();
    let app = Rc::new(App {
        application: application.clone(),
        window,
        toasts,
        names,
        device_row,
        send_group,
        status_row,
        stop_button,
        fps_row,
        size_row,
        events,
        settings: RefCell::new(settings),
        devices: RefCell::default(),
        probes: RefCell::default(),
        discovery: OnceCell::new(),
        settled: Cell::new(false),
        session: RefCell::default(),
        filling: Cell::new(false),
    });
    app.update_choices();

    let a = app.clone();
    video_row.connect_activated(move |_| a.choose_file("Choose a video", "video/*", Job::Video));
    let a = app.clone();
    audio_row
        .connect_activated(move |_| a.choose_file("Choose an audio file", "audio/*", Job::Audio));
    let a = app.clone();
    screen_row.connect_activated(move |_| {
        let source = if a.settings.borrow().pick {
            ScreenSource::Pick
        } else {
            ScreenSource::Main
        };
        a.start(Job::Screen(source), a.device());
    });
    let a = app.clone();
    app.stop_button.connect_clicked(move |_| a.stop());

    // Changed options.
    let a = app.clone();
    app.device_row.connect_selected_notify(move |row| {
        if !a.filling.get() {
            a.settled.set(true);
            a.remember(|s| s.receiver = label(row));
            a.update_choices();
        }
    });
    let a = app.clone();
    app.fps_row.connect_selected_notify(move |row| {
        a.remember(|s| s.fps = row_fps(row));
    });
    let a = app.clone();
    app.size_row.connect_selected_notify(move |row| {
        a.remember(|s| s.size = label(row).unwrap_or_default());
    });
    let a = app.clone();
    latency_row.connect_value_notify(move |row| {
        a.remember(|s| s.latency_ms = row.value().round() as u32);
    });
    let a = app.clone();
    sound_row.connect_active_notify(move |row| a.remember(|s| s.sound = row.is_active()));
    let a = app.clone();
    pick_row.connect_active_notify(move |row| a.remember(|s| s.pick = row.is_active()));
    let a = app.clone();
    hardware_row
        .connect_active_notify(move |row| a.remember(|s| s.hardware_encoding = row.is_active()));

    match Discovery::start(&Options::new()) {
        Ok(discovery) => {
            let _ = app.discovery.set(discovery);
            let a = app.clone();
            glib::timeout_add_seconds_local(1, move || {
                if let Some(discovery) = a.discovery.get() {
                    a.refresh_devices(discovery.devices());
                }
                glib::ControlFlow::Continue
            });
        }
        Err(e) => app
            .device_row
            .set_subtitle(&format!("Discovery failed: {e}")),
    }

    let a = app.clone();
    app.window.connect_close_request(move |_| {
        a.quit();
        glib::Propagation::Stop
    });
    for signal in [SIGINT, SIGTERM] {
        let a = app.clone();
        glib_unix::unix_signal_add_local(signal, move || {
            a.quit();
            glib::ControlFlow::Continue
        });
    }

    app.window.present();
    glib::spawn_future_local(async move {
        while let Ok(event) = incoming.recv().await {
            match event {
                Event::Job(msg) => app.handle(msg),
                Event::Limits(name, address, limits) => {
                    let mut probes = app.probes.borrow_mut();
                    probes.done(&name, &address, limits, Instant::now());
                    drop(probes);
                    app.update_choices();
                }
            }
        }
    });
}

impl App {
    /// The receiver the user selected.
    fn device(&self) -> Option<Device> {
        let devices = self.devices.borrow();
        devices.get(self.device_row.selected() as usize).cloned()
    }

    fn toast(&self, text: &str) {
        let toast = adw::Toast::new(text);
        toast.set_use_markup(false);
        self.toasts.add_toast(toast);
    }

    fn set_status(&self, title: &str, subtitle: &str) {
        self.status_row.set_title(title);
        self.status_row.set_subtitle(subtitle);
    }

    /// Keeps a choice the user made, for the next run too.
    fn remember(&self, change: impl FnOnce(&mut Settings)) {
        if self.filling.get() {
            return;
        }
        let mut settings = self.settings.borrow_mut();
        change(&mut settings);
        settings.save();
    }

    /// Changes rows without that counting as the user's choice.
    fn fill(&self, change: impl FnOnce()) {
        self.filling.set(true);
        change();
        self.filling.set(false);
    }

    // The receivers.

    fn refresh_devices(&self, mut found: Vec<Device>) {
        found.retain(|d| d.airplay.is_some());
        found.sort_by(|a, b| a.name.cmp(&b.name));
        let names: Vec<&str> = found.iter().map(|d| d.name.as_str()).collect();
        if names != labels(&self.names) {
            let shown = label(&self.device_row);
            let last = self.settings.borrow().receiver.clone();
            let index = choices::receiver(
                &names,
                shown.as_deref(),
                last.as_deref(),
                self.settled.get(),
            );
            self.fill(|| {
                self.names.splice(0, self.names.n_items(), &names);
                self.device_row.set_selected(index as u32);
            });
            self.device_row.set_subtitle(if names.is_empty() {
                "Looking for AirPlay receivers…"
            } else {
                ""
            });
        }
        // Always: a known receiver may have got another address.
        self.devices.replace(found);
        self.update_choices();
    }

    /// Shows what can be chosen for the selected receiver, and asks the
    /// receiver what it takes if that is not known.
    fn update_choices(&self) {
        let device = self.device();
        let running = self.session.borrow().is_some();
        self.send_group.set_sensitive(device.is_some() && !running);
        self.fps_row.set_sensitive(device.is_some());
        self.size_row.set_sensitive(device.is_some());

        let mut limits = Limits::default();
        if let Some(device) = device {
            limits = self.probes.borrow().limits(&device.name);
            if !running {
                self.probe(device);
            }
        }
        let settings = self.settings.borrow();
        let (rates, rate) = choices::fps(limits, settings.fps);
        let rates: Vec<String> = rates.iter().map(|f| format!("{f} fps")).collect();
        let rates: Vec<&str> = rates.iter().map(String::as_str).collect();
        let (sizes, size) = choices::sizes(limits, &settings.size);
        self.fill(|| {
            set_choices(&self.fps_row, &rates, rate);
            set_choices(&self.size_row, &sizes, size);
        });
    }

    fn probe(&self, device: Device) {
        let Some(endpoint) = device.airplay.as_ref().map(|a| &a.endpoint) else {
            return;
        };
        let address = (endpoint.address.clone(), endpoint.port);
        let mut probes = self.probes.borrow_mut();
        if !probes.due(&device.name, &address, Instant::now()) {
            return;
        }
        let events = self.events.clone();
        std::thread::spawn(move || {
            let limits = match crabplay_core::display_limits(&device) {
                Ok(Some(l)) => Some(Limits {
                    width: l.width,
                    height: l.height,
                    fps: l.fps,
                }),
                // It answers, but does not say.
                Ok(None) => Some(Limits::default()),
                Err(e) => {
                    eprintln!("crabplay: {}: {e}", device.name);
                    None
                }
            };
            let _ = events.send_blocking(Event::Limits(device.name, address, limits));
        });
    }

    // Sessions.

    fn choose_file(self: &Rc<Self>, title: &str, mime: &str, job: fn(PathBuf) -> Job) {
        let filter = gtk::FileFilter::new();
        filter.add_mime_type(mime);
        let dialog = gtk::FileDialog::builder()
            .title(title)
            .default_filter(&filter)
            .build();
        let app = self.clone();
        // The list may change while the user looks for the file.
        let device = self.device();
        self.settled.set(true);
        dialog.open(Some(&self.window), gio::Cancellable::NONE, move |file| {
            // An error is the user closing the dialog.
            let Ok(file) = file else { return };
            match file.path() {
                Some(path) => app.start(job(path), device.clone()),
                None => app.toast("Only files on this computer can be played"),
            }
        });
    }

    /// Starts `job` on `device`.
    fn start(&self, job: Job, device: Option<Device>) {
        // The rows cannot be activated without a receiver or during a
        // session, but a file dialog can outlast both.
        if self.session.borrow().is_some() {
            return self.toast("Stop the current session first");
        }
        let Some(device) = device else {
            return self.toast("No AirPlay receiver found yet");
        };
        self.settled.set(true);
        self.remember(|s| s.receiver = Some(device.name.clone()));

        let settings = self.settings.borrow().clone();
        let mut options = Options::new().to_device(&device);
        if !settings.hardware_encoding {
            options = options.encoder(Encoder::X264);
        }
        if settings.latency_ms > 0 {
            options = options.latency(Duration::from_millis(settings.latency_ms.into()));
        }
        let size = label(&self.size_row).and_then(|l| choices::pixels(&l));
        if let (Some((width, height)), false) = (size, matches!(job, Job::Audio(_))) {
            options = options.size(width, height);
        }
        // The laptop's own screen may go dark while it plays a file.
        let mut awake = gtk::ApplicationInhibitFlags::SUSPEND;
        let mut hint = "";
        if matches!(job, Job::Screen(_)) {
            options = options.fps(row_fps(&self.fps_row));
            awake |= gtk::ApplicationInhibitFlags::IDLE;
            hint = "The desktop may ask what to share";
        }

        self.set_status(&format!("Connecting to {}…", device.name), hint);
        self.stop_button.set_sensitive(true);
        let inhibitor =
            self.application
                .inhibit(Some(&self.window), awake, Some("Sending to a receiver"));
        let events = self.events.clone();
        let stopper = crabplay_client::start(job, options, settings.sound, move |msg| {
            let _ = events.send_blocking(Event::Job(msg));
        });
        self.session.replace(Some(Running {
            stopper,
            inhibitor,
            pin: None,
        }));
        // Its multicasts compete with the stream for the Wi-Fi.
        if let Some(discovery) = self.discovery.get() {
            discovery.pause();
        }
        self.update_choices();
    }

    fn handle(&self, msg: Msg) {
        match msg {
            Msg::Playing if self.stopping() => {}
            Msg::Playing => self.set_status("Playing", ""),
            Msg::Reconnecting => self.set_status("Reconnecting…", ""),
            Msg::Rates(rates) => self.status_row.set_subtitle(&rates.to_string()),
            Msg::NoSound => self.toast("Sharing the screen without sound"),
            Msg::Pin(receiver, answer) => self.ask_pin(&receiver, answer),
            Msg::Ended(error) => self.ended(error.map(|f| f.detail)),
        }
    }

    fn stopping(&self) -> bool {
        let session = self.session.borrow();
        session.as_ref().is_some_and(|s| s.stopper.stopped())
    }

    fn stop(&self) {
        let Some(session) = &mut *self.session.borrow_mut() else {
            return;
        };
        session.stopper.stop();
        close_pin(&mut session.pin);
        self.stop_button.set_sensitive(false);
        self.set_status("Stopping…", "");
    }

    fn ended(&self, error: Option<String>) {
        if let Some(mut session) = self.session.take() {
            close_pin(&mut session.pin);
            if session.inhibitor != 0 {
                self.application.uninhibit(session.inhibitor);
            }
        }
        self.stop_button.set_sensitive(false);
        if let Some(discovery) = self.discovery.get() {
            discovery.resume();
        }
        match error {
            // It stays until the next start: these can be long.
            Some(e) => self.set_status("Something went wrong", &e),
            None => self.set_status("Idle", ""),
        }
        self.update_choices();
        self.quit_if_closed();
    }

    /// Closes the window and quits once the session has ended: otherwise the
    /// receiver would keep showing its last picture.
    fn quit(self: &Rc<Self>) {
        self.stop();
        self.window.set_visible(false);
        if self.session.borrow().is_none() {
            return self.application.quit();
        }
        let app = self.clone();
        glib::timeout_add_local_once(CLOSE_WAIT, move || app.quit_if_closed());
    }

    /// Unless the user launched it again meanwhile.
    fn quit_if_closed(&self) {
        if !self.window.is_visible() {
            self.application.quit();
        }
    }

    fn ask_pin(&self, receiver: &str, answer: mpsc::Sender<String>) {
        let mut session = self.session.borrow_mut();
        // After a stop, dropping `answer` ends the pairing.
        let Some(session) = session.as_mut().filter(|s| !s.stopper.stopped()) else {
            return;
        };
        let entry = gtk::Entry::builder()
            .input_purpose(gtk::InputPurpose::Digits)
            .activates_default(true)
            .build();
        let dialog = adw::AlertDialog::new(
            Some("Pair with the receiver"),
            Some(&format!("Enter the PIN shown on {receiver}")),
        );
        dialog.set_extra_child(Some(&entry));
        dialog.set_focus(Some(&entry));
        dialog.add_responses(&[("cancel", "Cancel"), ("pair", "Pair")]);
        dialog.set_response_appearance("pair", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("pair"));
        dialog.set_close_response("cancel");
        let answer = Cell::new(Some(answer));
        dialog.connect_response(None, move |_, response| {
            // Dropped for any other response: that gives up.
            let answer = answer.take();
            let pin = entry.text().trim().to_owned();
            if let (Some(answer), "pair", false) = (answer, response, pin.is_empty()) {
                let _ = answer.send(pin);
            }
        });
        dialog.present(Some(&self.window));
        close_pin(&mut session.pin);
        session.pin = Some(dialog);
    }
}

/// Closing the dialog gives the pairing up, if it still waits.
fn close_pin(dialog: &mut Option<adw::AlertDialog>) {
    if let Some(d) = dialog.take() {
        d.force_close();
    }
}

fn group(title: &str, rows: &[&gtk::Widget]) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder().title(title).build();
    for row in rows {
        group.add(*row);
    }
    group
}

fn action_row(title: &str, subtitle: &str, icon: &str) -> adw::ActionRow {
    let row = adw::ActionRow::builder()
        .title(title)
        .subtitle(subtitle)
        .activatable(true)
        .build();
    row.add_prefix(&gtk::Image::from_icon_name(icon));
    row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
    row
}

fn switch_row(title: &str, subtitle: &str, active: bool) -> adw::SwitchRow {
    adw::SwitchRow::builder()
        .title(title)
        .subtitle(subtitle)
        .active(active)
        .build()
}

/// Shows `choices` in `row` with the one at `selected` selected. An
/// unchanged row is left alone: its list may be open.
fn set_choices(row: &adw::ComboRow, choices: &[&str], selected: usize) {
    let model = row.model().and_downcast::<gtk::StringList>();
    if model.is_none_or(|m| labels(&m) != choices) {
        row.set_model(Some(&gtk::StringList::new(choices)));
    }
    if row.selected() != selected as u32 {
        row.set_selected(selected as u32);
    }
}

fn labels(model: &gtk::StringList) -> Vec<glib::GString> {
    (0..model.n_items())
        .filter_map(|i| model.string(i))
        .collect()
}

/// The selected label.
fn label(row: &adw::ComboRow) -> Option<String> {
    let item = row.selected_item().and_downcast::<gtk::StringObject>()?;
    Some(item.string().into())
}

/// The frame rate of a label like "60 fps".
fn row_fps(row: &adw::ComboRow) -> u32 {
    label(row)
        .and_then(|l| l.split(' ').next()?.parse().ok())
        .unwrap_or(60)
}
