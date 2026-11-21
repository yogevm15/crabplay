//! CrabPlay for GNOME: mirror the screen (through the desktop's
//! screen-sharing portal), play video files and audio files to an AirPlay
//! receiver. GTK 4 + libadwaita on top of `crabplay-core`.
//!
//! Threads: GTK runs on the main thread; each session runs on a worker
//! thread (the core's calls block until the receiver is connected) and
//! talks back through an async channel drained on the main loop.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc;
use std::time::Duration;

use adw::prelude::*;
use crabplay_core::{Device, Discovery, DisplayLimits, Event, Options, ScreenSource, Stopper};
use gtk::{gio, glib};

const APP_ID: &str = "io.github.crabplay.Gnome";

/// The screen-sharing frame rates; only those the selected receiver
/// takes are offered.
const FPS: &[(&str, u32)] = &[
    ("30 fps", 30),
    ("60 fps", 60),
    ("120 fps", 120),
    ("144 fps", 144),
];
/// The default of [`FPS`].
const DEFAULT_FPS: u32 = 60;

/// The resolution choices: a box the picture is scaled to fit (keeping its
/// shape); `None` leaves it to the input and the receiver (at most 1080p).
/// Only those the selected receiver takes are offered.
const SIZES: &[(&str, Option<(u32, u32)>)] = &[
    ("Automatic", None),
    ("4K", Some((3840, 2160))),
    ("1440p", Some((2560, 1440))),
    ("1080p", Some((1920, 1080))),
    ("720p", Some((1280, 720))),
    ("540p", Some((960, 540))),
];

/// What is offered for a receiver that does not say what it takes (the
/// safe mirroring default).
const DEFAULT_LIMITS: (u32, u32, u32) = (1920, 1080, 60);

/// From the worker threads to the UI.
enum Msg {
    /// A receiver asks for the PIN it shows; answer on the sender.
    Pin(String, mpsc::Sender<Option<String>>),
    /// The session runs; stop it with this.
    Started(Stopper, String),
    Stats(String),
    ScreenAudioUnavailable,
    /// The session ended (with an error message, if it failed).
    Ended(Option<String>),
    /// What a receiver takes (`None`: it does not say).
    Limits(String, Option<DisplayLimits>),
}

/// What to send.
#[derive(Clone)]
enum Job {
    Video(PathBuf),
    Audio(PathBuf),
    Screen(ScreenSource),
}

impl Job {
    fn describe(&self) -> String {
        let name = |p: &PathBuf| {
            p.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        };
        match self {
            Job::Video(p) => format!("Playing {}", name(p)),
            Job::Audio(p) => format!("Playing {}", name(p)),
            Job::Screen(_) => "Sharing the screen".to_owned(),
        }
    }
}

#[derive(Default)]
struct State {
    devices: Vec<Device>,
    stopper: Option<Stopper>,
    busy: bool,
}

struct Widgets {
    window: adw::ApplicationWindow,
    devices: gtk::StringList,
    device_row: adw::ComboRow,
    fps_row: adw::ComboRow,
    size_row: adw::ComboRow,
    latency_row: adw::SpinRow,
    sound_row: adw::SwitchRow,
    pick_row: adw::SwitchRow,
    status_row: adw::ActionRow,
    send_group: adw::PreferencesGroup,
    stop_button: gtk::Button,
    toasts: adw::ToastOverlay,
}

fn main() -> glib::ExitCode {
    let app = adw::Application::builder().application_id(APP_ID).build();
    app.connect_activate(build_ui);
    app.run()
}

fn build_ui(app: &adw::Application) {
    let (tx, rx) = async_channel::unbounded::<Msg>();
    let state = Rc::new(RefCell::new(State::default()));

    // Receiver.
    let devices = gtk::StringList::new(&[]);
    let device_row = adw::ComboRow::builder()
        .title("Receiver")
        .subtitle("Looking for AirPlay receivers…")
        .model(&devices)
        .build();
    let receiver_group = adw::PreferencesGroup::builder().title("Receiver").build();
    receiver_group.add(&device_row);

    // Send.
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
    let send_group = adw::PreferencesGroup::builder().title("Send").build();
    send_group.add(&video_row);
    send_group.add(&audio_row);
    send_group.add(&screen_row);

    // Options.
    let fps_row = adw::ComboRow::builder()
        .title("Frame rate")
        .subtitle("For screen sharing; the receiver may lower it")
        .model(&gtk::StringList::new(
            &FPS.iter().map(|(label, _)| *label).collect::<Vec<_>>(),
        ))
        .selected(FPS.iter().position(|&(_, f)| f == DEFAULT_FPS).unwrap_or(0) as u32)
        .build();
    let size_row = adw::ComboRow::builder()
        .title("Resolution")
        .subtitle("Largest picture sent; the receiver may lower it")
        .model(&gtk::StringList::new(
            &SIZES.iter().map(|(label, _)| *label).collect::<Vec<_>>(),
        ))
        .build();
    let latency_row = adw::SpinRow::with_range(0.0, 1000.0, 10.0);
    latency_row.set_title("Latency");
    latency_row.set_subtitle("Milliseconds; 0 picks automatically");
    latency_row.set_value(0.0);
    let sound_row = adw::SwitchRow::builder()
        .title("Send sound")
        .active(true)
        .build();
    let pick_row = adw::SwitchRow::builder()
        .title("Ask what to share every time")
        .subtitle("Otherwise the last screen chosen is reused")
        .build();
    let options_group = adw::PreferencesGroup::builder().title("Options").build();
    options_group.add(&fps_row);
    options_group.add(&size_row);
    options_group.add(&latency_row);
    options_group.add(&sound_row);
    options_group.add(&pick_row);

    // Status.
    let stop_button = gtk::Button::builder()
        .label("Stop")
        .valign(gtk::Align::Center)
        .sensitive(false)
        .css_classes(["destructive-action"])
        .build();
    let status_row = adw::ActionRow::builder().title("Idle").build();
    status_row.add_suffix(&stop_button);
    let status_group = adw::PreferencesGroup::builder().title("Now").build();
    status_group.add(&status_row);

    let page = adw::PreferencesPage::new();
    page.add(&receiver_group);
    page.add(&send_group);
    page.add(&status_group);
    page.add(&options_group);

    let header = adw::HeaderBar::new();
    let view = adw::ToolbarView::new();
    view.add_top_bar(&header);
    view.set_content(Some(&page));
    let toasts = adw::ToastOverlay::new();
    toasts.set_child(Some(&view));

    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("CrabPlay")
        .default_width(480)
        .default_height(720)
        .content(&toasts)
        .build();

    let w = Rc::new(Widgets {
        window: window.clone(),
        devices,
        device_row,
        fps_row,
        size_row,
        latency_row,
        sound_row,
        pick_row,
        status_row,
        send_group,
        stop_button: stop_button.clone(),
        toasts,
    });
    apply_limits(&w, None);
    update_sensitive(&w, false);

    // Discovery: the receivers found so far, refreshed every second.
    match Discovery::start(&Options::new()) {
        Ok(discovery) => {
            let discovery = Rc::new(discovery);
            let (w, state) = (w.clone(), state.clone());
            glib::timeout_add_local(Duration::from_millis(1000), move || {
                refresh_devices(&w, &state, &discovery);
                glib::ControlFlow::Continue
            });
        }
        Err(e) => w.device_row.set_subtitle(&format!("Discovery failed: {e}")),
    }

    // The choices follow the selected receiver. Deferred: the device list
    // changes the selection while it holds `state`.
    {
        let (w2, state, tx) = (w.clone(), state.clone(), tx.clone());
        w.device_row.connect_selected_notify(move |_| {
            let (w, state, tx) = (w2.clone(), state.clone(), tx.clone());
            glib::idle_add_local_once(move || probe_limits(&w, &state, &tx));
        });
    }

    // Actions.
    {
        let (w2, state, tx) = (w.clone(), state.clone(), tx.clone());
        video_row.connect_activated(move |_| {
            choose_file(&w2, "Choose a video", "video/*", {
                let (w, state, tx) = (w2.clone(), state.clone(), tx.clone());
                move |p| start(&w, &state, &tx, Job::Video(p))
            })
        });
    }
    {
        let (w2, state, tx) = (w.clone(), state.clone(), tx.clone());
        audio_row.connect_activated(move |_| {
            choose_file(&w2, "Choose an audio file", "audio/*", {
                let (w, state, tx) = (w2.clone(), state.clone(), tx.clone());
                move |p| start(&w, &state, &tx, Job::Audio(p))
            })
        });
    }
    {
        let (w2, state, tx) = (w.clone(), state.clone(), tx.clone());
        screen_row.connect_activated(move |_| {
            let source = if w2.pick_row.is_active() {
                ScreenSource::Pick
            } else {
                ScreenSource::Main
            };
            start(&w2, &state, &tx, Job::Screen(source))
        });
    }
    {
        let state = state.clone();
        stop_button.connect_clicked(move |b| {
            if let Some(s) = state.borrow().stopper.as_ref() {
                s.stop();
            }
            b.set_sensitive(false);
        });
    }

    // Messages from the sessions.
    {
        let (w, state) = (w.clone(), state.clone());
        glib::spawn_future_local(async move {
            while let Ok(msg) = rx.recv().await {
                handle(&w, &state, msg);
            }
        });
    }

    window.present();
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

fn refresh_devices(w: &Widgets, state: &Rc<RefCell<State>>, discovery: &Discovery) {
    let mut found: Vec<Device> = discovery
        .devices()
        .into_iter()
        .filter(|d| d.airplay.is_some())
        .collect();
    found.sort_by(|a, b| a.name.cmp(&b.name));
    let mut st = state.borrow_mut();
    let names = |v: &[Device]| v.iter().map(|d| d.name.clone()).collect::<Vec<_>>();
    if names(&found) == names(&st.devices) {
        return;
    }
    let selected = st
        .devices
        .get(w.device_row.selected() as usize)
        .map(|d| d.name.clone());
    let list: Vec<String> = names(&found);
    let refs: Vec<&str> = list.iter().map(String::as_str).collect();
    w.devices.splice(0, w.devices.n_items(), &refs);
    match selected.and_then(|s| list.iter().position(|n| *n == s)) {
        Some(i) => w.device_row.set_selected(i as u32),
        None if !list.is_empty() => w.device_row.set_selected(0),
        None => {}
    }
    w.device_row.set_subtitle(match found.len() {
        0 => "Looking for AirPlay receivers…",
        _ => "",
    });
    st.devices = found;
    update_sensitive(w, st.busy);
}

fn choose_file(w: &Widgets, title: &str, mime: &str, then: impl Fn(PathBuf) + 'static) {
    let filter = gtk::FileFilter::new();
    filter.add_mime_type(mime);
    filter.set_name(Some(title));
    let filters = gio::ListStore::new::<gtk::FileFilter>();
    filters.append(&filter);
    let dialog = gtk::FileDialog::builder()
        .title(title)
        .filters(&filters)
        .default_filter(&filter)
        .build();
    dialog.open(Some(&w.window), gio::Cancellable::NONE, move |res| {
        if let Ok(file) = res {
            if let Some(path) = file.path() {
                then(path);
            }
        }
    });
}

fn toast(w: &Widgets, text: &str) {
    w.toasts.add_toast(adw::Toast::new(text));
}

/// Starts `job` on the selected receiver, on a worker thread.
fn start(w: &Widgets, state: &Rc<RefCell<State>>, tx: &async_channel::Sender<Msg>, job: Job) {
    let device = {
        let st = state.borrow();
        if st.busy {
            toast(w, "Stop the current session first");
            return;
        }
        match st.devices.get(w.device_row.selected() as usize) {
            Some(d) => d.clone(),
            None => {
                toast(w, "No AirPlay receiver found yet");
                return;
            }
        }
    };
    state.borrow_mut().busy = true;
    update_sensitive(w, true);
    w.status_row
        .set_title(&format!("Connecting to {}…", device.name));
    w.status_row.set_subtitle(match job {
        Job::Screen(_) => "Answer the desktop's screen-sharing dialog",
        _ => "",
    });

    let mut options = Options::new().to_device(&device);
    if matches!(job, Job::Screen(_)) {
        let fps = FPS
            .iter()
            .find(|(l, _)| Some(*l) == selected_label(&w.fps_row).as_deref());
        options = options.fps(fps.map_or(DEFAULT_FPS, |&(_, f)| f));
    }
    if !matches!(job, Job::Audio(_)) {
        let size = SIZES
            .iter()
            .find(|(l, _)| Some(*l) == selected_label(&w.size_row).as_deref());
        if let Some(&(_, Some((width, height)))) = size {
            options = options.size(width, height);
        }
    }
    let latency = w.latency_row.value().round() as u64;
    if latency > 0 {
        options = options.latency(Duration::from_millis(latency));
    }
    if !w.sound_row.is_active() {
        options = options.no_audio();
    }
    let screen_audio_requested = matches!(job, Job::Screen(_)) && w.sound_row.is_active();
    let events = tx.clone();
    let pins = tx.clone();
    options = options
        .on_event(move |e| {
            if let Event::Started(s) = e {
                if screen_audio_requested && s.audio.is_none() {
                    let _ = events.send_blocking(Msg::ScreenAudioUnavailable);
                }
            }
            if let Event::Stats(s) = e {
                let secs = s.elapsed_ms as f64 / 1000.0;
                let fps = if secs > 0.0 {
                    s.video_frames as f64 / secs
                } else {
                    0.0
                };
                let kbps = if secs > 0.0 {
                    s.video_bytes as f64 * 8.0 / secs / 1000.0
                } else {
                    0.0
                };
                let _ = events.send_blocking(Msg::Stats(format!(
                    "{} · {:.0} fps · {:.1} Mbit/s",
                    clock(s.elapsed_ms),
                    fps,
                    kbps / 1000.0
                )));
            }
        })
        .on_pin(move |req| {
            let (back, answer) = mpsc::channel();
            pins.send_blocking(Msg::Pin(req.name.clone(), back)).ok()?;
            answer.recv_timeout(Duration::from_secs(300)).ok().flatten()
        });

    let tx = tx.clone();
    let title = job.describe();
    std::thread::spawn(move || {
        let started = match job {
            Job::Video(p) => crabplay_core::play(crabplay_core::Input::path(p), options),
            Job::Audio(p) => crabplay_core::play_audio(p, options),
            Job::Screen(s) => crabplay_core::screen(s, options),
        };
        match started {
            Ok(session) => {
                let _ = tx.send_blocking(Msg::Started(session.stopper(), title));
                let end = session.wait();
                let _ = tx.send_blocking(Msg::Ended(end.err().map(|e| e.to_string())));
            }
            Err(e) => {
                let _ = tx.send_blocking(Msg::Ended(Some(e.to_string())));
            }
        }
    });
}

fn clock(ms: u64) -> String {
    let s = ms / 1000;
    format!("{}:{:02}", s / 60, s % 60)
}

fn handle(w: &Rc<Widgets>, state: &Rc<RefCell<State>>, msg: Msg) {
    match msg {
        Msg::Started(stopper, title) => {
            state.borrow_mut().stopper = Some(stopper);
            w.status_row.set_title(&title);
            w.status_row.set_subtitle("");
            w.stop_button.set_sensitive(true);
        }
        Msg::Stats(s) => w.status_row.set_subtitle(&s),
        Msg::ScreenAudioUnavailable => toast(w, "Screen sharing started without audio"),
        Msg::Ended(err) => {
            {
                let mut st = state.borrow_mut();
                st.stopper = None;
                st.busy = false;
            }
            w.stop_button.set_sensitive(false);
            update_sensitive(w, false);
            w.status_row.set_title("Idle");
            w.status_row.set_subtitle("");
            if let Some(e) = err {
                toast(w, &e);
            }
        }
        Msg::Pin(name, back) => ask_pin(w, &name, back),
        Msg::Limits(name, limits) => {
            let selected = state
                .borrow()
                .devices
                .get(w.device_row.selected() as usize)
                .map(|d| d.name.clone());
            if selected.as_deref() == Some(name.as_str()) {
                apply_limits(w, limits);
            }
        }
    }
}

/// Sending and the receiver's choices need a selected receiver; sending
/// also waits for the running session to end.
fn update_sensitive(w: &Widgets, busy: bool) {
    let has_receiver = w.device_row.selected() < w.devices.n_items();
    w.send_group.set_sensitive(has_receiver && !busy);
    w.fps_row.set_sensitive(has_receiver);
    w.size_row.set_sensitive(has_receiver);
}

/// Offers the safe choices, then asks the selected receiver what it takes
/// (on a worker thread; the answer comes as [`Msg::Limits`]).
fn probe_limits(w: &Widgets, state: &Rc<RefCell<State>>, tx: &async_channel::Sender<Msg>) {
    let Some(device) = state
        .borrow()
        .devices
        .get(w.device_row.selected() as usize)
        .cloned()
    else {
        return;
    };
    apply_limits(w, None);
    let tx = tx.clone();
    std::thread::spawn(move || {
        let limits = crabplay_core::display_limits(&device).unwrap_or_else(|e| {
            eprintln!("crabplay: {}: {e}", device.name);
            None
        });
        let _ = tx.send_blocking(Msg::Limits(device.name, limits));
    });
}

/// Offers the frame rates and resolutions within `limits`.
fn apply_limits(w: &Widgets, limits: Option<DisplayLimits>) {
    let (max_w, max_h, max_fps) = limits.map_or(DEFAULT_LIMITS, |l| (l.width, l.height, l.fps));
    let fps: Vec<&str> = FPS
        .iter()
        .filter(|&&(_, f)| f <= max_fps)
        .map(|(l, _)| *l)
        .collect();
    let fallback = FPS
        .iter()
        .filter(|&&(_, f)| f <= max_fps.min(DEFAULT_FPS))
        .map(|(l, _)| *l)
        .next_back()
        .unwrap_or(FPS[0].0);
    // At least the lowest rate, even for a receiver that says less.
    let fps = if fps.is_empty() { vec![FPS[0].0] } else { fps };
    set_choices(&w.fps_row, &fps, fallback);
    let sizes: Vec<&str> = SIZES
        .iter()
        .filter(|(_, s)| s.is_none_or(|(sw, sh)| sw <= max_w && sh <= max_h))
        .map(|(l, _)| *l)
        .collect();
    set_choices(&w.size_row, &sizes, SIZES[0].0);
}

/// Replaces `row`'s choices with `labels`, keeping the selected one if it
/// is still there, else selecting `fallback`.
fn set_choices(row: &adw::ComboRow, labels: &[&str], fallback: &str) {
    let old = selected_label(row);
    if old.is_some() && model_labels(row) == labels {
        return;
    }
    let pick = old
        .filter(|o| labels.contains(&o.as_str()))
        .unwrap_or_else(|| fallback.to_owned());
    row.set_model(Some(&gtk::StringList::new(labels)));
    row.set_selected(labels.iter().position(|l| *l == pick).unwrap_or(0) as u32);
}

fn model_labels(row: &adw::ComboRow) -> Vec<String> {
    row.model()
        .and_downcast::<gtk::StringList>()
        .map(|m| {
            (0..m.n_items())
                .filter_map(|i| m.string(i))
                .map(Into::into)
                .collect()
        })
        .unwrap_or_default()
}

fn selected_label(row: &adw::ComboRow) -> Option<String> {
    row.selected_item()
        .and_downcast::<gtk::StringObject>()
        .map(|s| s.string().into())
}

fn ask_pin(w: &Widgets, name: &str, back: mpsc::Sender<Option<String>>) {
    let entry = gtk::Entry::builder()
        .input_purpose(gtk::InputPurpose::Digits)
        .activates_default(true)
        .build();
    let dialog = adw::AlertDialog::new(
        Some("Pair with the receiver"),
        Some(&format!("Enter the PIN shown on {name}")),
    );
    dialog.set_extra_child(Some(&entry));
    dialog.add_responses(&[("cancel", "Cancel"), ("pair", "Pair")]);
    dialog.set_response_appearance("pair", adw::ResponseAppearance::Suggested);
    dialog.set_default_response(Some("pair"));
    dialog.set_close_response("cancel");
    let back = RefCell::new(Some(back));
    dialog.connect_response(None, move |_, response| {
        if let Some(b) = back.borrow_mut().take() {
            let pin = (response == "pair").then(|| entry.text().trim().to_owned());
            let _ = b.send(pin.filter(|p| !p.is_empty()));
        }
    });
    dialog.present(Some(&w.window));
}
