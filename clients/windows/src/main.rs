//! CrabPlay for Windows: mirror a screen or a window, play video and
//! audio files to an AirPlay receiver. egui on top of `crabplay-core`.
//!
//! Screen capture is the core's `screen()`: on Windows, ffmpeg's ddagrab
//! (the Desktop Duplication API) for a monitor and gdigrab for a window.
//! The core uses an `ffmpeg.exe` (and `ffprobe.exe`) next to this program
//! when present, else the one on PATH.
//!
//! The same program runs on Linux and macOS too (handy for development).

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crabplay_client::{Job, Msg};
use crabplay_core::{Device, Discovery, Options, ScreenSource, Stopper};
use eframe::egui;

/// How long a closed window waits for its session to end (the receiver has
/// to answer) before the program quits anyway.
const CLOSE_WAIT: Duration = Duration::from_secs(5);

#[derive(PartialEq, Clone, Copy)]
enum ShareWhat {
    Monitor,
    Window,
}

struct App {
    discovery: Option<Discovery>,
    discovery_error: Option<String>,
    devices: Vec<Device>,
    last_refresh: Option<Instant>,
    selected: Option<String>,
    // Options.
    fps60: bool,
    latency_ms: u32,
    sound: bool,
    share_what: ShareWhat,
    monitor: u32,
    window_title: String,
    // Session.
    tx: mpsc::Sender<Msg>,
    rx: mpsc::Receiver<Msg>,
    /// While a session runs.
    stopper: Option<Stopper>,
    status: String,
    stats: String,
    notice: Option<String>,
    pin: Option<PinPrompt>,
}

/// The receiver waits for the PIN it shows.
struct PinPrompt {
    receiver: String,
    text: String,
    /// Dropping it gives up.
    answer: mpsc::Sender<String>,
    /// Whether the text field got the keyboard when the prompt opened.
    focused: bool,
}

impl App {
    fn new() -> App {
        let (tx, rx) = mpsc::channel();
        let (discovery, discovery_error) = match Discovery::start(&Options::new()) {
            Ok(d) => (Some(d), None),
            Err(e) => (None, Some(e.to_string())),
        };
        App {
            discovery,
            discovery_error,
            devices: Vec::new(),
            last_refresh: None,
            selected: None,
            fps60: true,
            latency_ms: 0,
            sound: true,
            share_what: ShareWhat::Monitor,
            monitor: 1,
            window_title: String::new(),
            tx,
            rx,
            stopper: None,
            status: "Idle".into(),
            stats: String::new(),
            notice: None,
            pin: None,
        }
    }

    fn refresh(&mut self) {
        if self
            .last_refresh
            .is_some_and(|t| t.elapsed() < Duration::from_secs(1))
        {
            return;
        }
        self.last_refresh = Some(Instant::now());
        if let Some(d) = &self.discovery {
            let mut found: Vec<Device> = d
                .devices()
                .into_iter()
                .filter(|d| d.airplay.is_some())
                .collect();
            found.sort_by(|a, b| a.name.cmp(&b.name));
            self.devices = found;
            if self.selected.is_none() {
                self.selected = self.devices.first().map(|d| d.name.clone());
            }
        }
    }

    fn start(&mut self, job: Job, ctx: &egui::Context) {
        let Some(device) = self
            .devices
            .iter()
            .find(|d| Some(&d.name) == self.selected.as_ref())
        else {
            self.notice = Some("No AirPlay receiver selected".into());
            return;
        };
        self.notice = None;
        self.status = format!("Connecting to {}…", device.name);
        self.stats.clear();

        let mut options = Options::new().to_device(device);
        if matches!(job, Job::Screen(_)) {
            options = options.fps(if self.fps60 { 60 } else { 30 });
        }
        if self.latency_ms > 0 {
            options = options.latency(Duration::from_millis(self.latency_ms as u64));
        }
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        self.stopper = Some(crabplay_client::start(
            job,
            options,
            self.sound,
            move |msg| {
                let _ = tx.send(msg);
                ctx.request_repaint();
            },
        ));
        // Its multicasts compete with the stream for the Wi-Fi.
        if let Some(d) = &self.discovery {
            d.pause();
        }
    }

    fn stop(&mut self) {
        if let Some(s) = &self.stopper {
            s.stop();
            self.pin = None;
            self.status = "Stopping…".into();
            self.stats.clear();
        }
    }

    fn stopping(&self) -> bool {
        self.stopper.as_ref().is_some_and(Stopper::stopped)
    }

    fn handle(&mut self, msg: Msg) {
        match msg {
            Msg::Playing | Msg::Reconnecting | Msg::Rates(_) | Msg::Pin(..) if self.stopping() => {}
            Msg::Playing => self.status = "Playing".into(),
            Msg::Reconnecting => self.status = "Reconnecting…".into(),
            Msg::Rates(rates) => self.stats = rates.to_string(),
            Msg::NoSound => self.notice = Some("Sharing the screen without sound".into()),
            Msg::Pin(receiver, answer) => {
                self.pin = Some(PinPrompt {
                    receiver,
                    text: String::new(),
                    answer,
                    focused: false,
                })
            }
            Msg::Ended(error) => {
                self.stopper = None;
                self.pin = None;
                if let Some(d) = &self.discovery {
                    d.resume();
                }
                self.status = "Idle".into();
                self.stats.clear();
                if error.is_some() {
                    self.notice = error.map(|f| f.detail);
                }
            }
        }
    }

    fn show_pin(&mut self, ctx: &egui::Context) {
        let Some(prompt) = &mut self.pin else { return };
        let (mut pair, mut cancel) = (false, false);
        egui::Window::new("Pair with the receiver")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.label(format!("Enter the PIN shown on {}", prompt.receiver));
                let field = ui.text_edit_singleline(&mut prompt.text);
                if !prompt.focused {
                    field.request_focus();
                    prompt.focused = true;
                }
                // Enter makes the field give up the keyboard.
                let entered = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                ui.horizontal(|ui| {
                    pair = ui.button("Pair").clicked() || entered;
                    cancel = ui.button("Cancel").clicked();
                });
            });
        let pin = prompt.text.trim();
        if pair && !pin.is_empty() {
            let _ = prompt.answer.send(pin.to_owned());
            self.pin = None;
        } else if cancel {
            self.pin = None;
        } else if pair {
            prompt.focused = false;
        }
    }
}

fn pick_file(title: &str, exts: &[&str]) -> Option<PathBuf> {
    rfd::FileDialog::new()
        .set_title(title)
        .add_filter(title, exts)
        .add_filter("All files", &["*"])
        .pick_file()
}

const VIDEO_EXTS: &[&str] = &[
    "mp4", "mkv", "mov", "avi", "webm", "m4v", "ts", "wmv", "flv",
];
const AUDIO_EXTS: &[&str] = &[
    "mp3", "m4a", "aac", "flac", "wav", "ogg", "opus", "wma", "alac",
];

impl eframe::App for App {
    fn ui(&mut self, root: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = &root.ctx().clone();
        while let Ok(msg) = self.rx.try_recv() {
            self.handle(msg);
        }
        self.refresh();
        // Keep discovery fresh while idle.
        ctx.request_repaint_after(Duration::from_secs(1));

        egui::CentralPanel::default().show(root, |ui| {
            ui.heading("CrabPlay");
            ui.add_space(8.0);

            ui.group(|ui| {
                ui.set_min_width(ui.available_width());
                ui.label(egui::RichText::new("Receiver").strong());
                if let Some(e) = &self.discovery_error {
                    ui.colored_label(egui::Color32::LIGHT_RED, format!("Discovery failed: {e}"));
                } else if self.devices.is_empty() {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Looking for AirPlay receivers…");
                    });
                } else {
                    let current = self.selected.clone().unwrap_or_default();
                    egui::ComboBox::from_id_salt("receiver")
                        .width(ui.available_width() - 8.0)
                        .selected_text(current)
                        .show_ui(ui, |ui| {
                            for d in &self.devices {
                                ui.selectable_value(
                                    &mut self.selected,
                                    Some(d.name.clone()),
                                    &d.name,
                                );
                            }
                        });
                }
            });

            ui.add_space(8.0);
            ui.add_enabled_ui(self.stopper.is_none(), |ui| {
                ui.group(|ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(egui::RichText::new("Send").strong());
                    ui.horizontal(|ui| {
                        if ui.button("Video file…").clicked() {
                            if let Some(p) = pick_file("Video", VIDEO_EXTS) {
                                self.start(Job::Video(p), ctx);
                            }
                        }
                        if ui.button("Audio file…").clicked() {
                            if let Some(p) = pick_file("Audio", AUDIO_EXTS) {
                                self.start(Job::Audio(p), ctx);
                            }
                        }
                    });
                    ui.separator();
                    ui.horizontal(|ui| {
                        ui.radio_value(&mut self.share_what, ShareWhat::Monitor, "Monitor");
                        ui.add_enabled(
                            self.share_what == ShareWhat::Monitor,
                            egui::DragValue::new(&mut self.monitor).range(1..=8),
                        );
                        ui.radio_value(&mut self.share_what, ShareWhat::Window, "Window titled");
                        ui.add_enabled(
                            self.share_what == ShareWhat::Window,
                            egui::TextEdit::singleline(&mut self.window_title).desired_width(140.0),
                        );
                    });
                    if ui.button("Share screen").clicked() {
                        let source = match self.share_what {
                            ShareWhat::Monitor => ScreenSource::Display(self.monitor),
                            ShareWhat::Window => ScreenSource::Window(self.window_title.clone()),
                        };
                        if self.share_what == ShareWhat::Window
                            && self.window_title.trim().is_empty()
                        {
                            self.notice = Some("Type a part of the window's title".into());
                        } else {
                            self.start(Job::Screen(source), ctx);
                        }
                    }
                });

                ui.add_space(8.0);
                ui.group(|ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(egui::RichText::new("Options").strong());
                    ui.horizontal(|ui| {
                        ui.label("Screen frame rate:");
                        ui.radio_value(&mut self.fps60, true, "60");
                        ui.radio_value(&mut self.fps60, false, "30");
                    });
                    ui.horizontal(|ui| {
                        ui.label("Latency (ms, 0 = automatic):");
                        ui.add(
                            egui::DragValue::new(&mut self.latency_ms)
                                .range(0..=1000)
                                .speed(10),
                        );
                    });
                    // ffmpeg cannot record the computer's sound there.
                    let label = if cfg!(windows) {
                        "Send sound (files only)"
                    } else {
                        "Send sound"
                    };
                    ui.checkbox(&mut self.sound, label);
                });
            });

            ui.add_space(8.0);
            ui.group(|ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(egui::RichText::new(&self.status).strong());
                        if !self.stats.is_empty() {
                            ui.label(&self.stats);
                        }
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let running = self.stopper.is_some() && !self.stopping();
                        if ui.add_enabled(running, egui::Button::new("Stop")).clicked() {
                            self.stop();
                        }
                    });
                });
            });

            if let Some(n) = self.notice.clone() {
                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    ui.colored_label(egui::Color32::from_rgb(230, 160, 60), n);
                    if ui.small_button("Dismiss").clicked() {
                        self.notice = None;
                    }
                });
            }
        });

        self.show_pin(ctx);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        // The session has to end first, or the receiver would keep showing
        // its last picture.
        self.stop();
        let deadline = Instant::now() + CLOSE_WAIT;
        while self.stopper.is_some() {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(left) {
                Ok(msg) => self.handle(msg),
                Err(_) => return,
            }
        }
    }
}

fn main() -> eframe::Result<()> {
    crabplay_client::log_to_stderr();
    let native = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("CrabPlay")
            .with_inner_size([460.0, 560.0])
            .with_min_inner_size([380.0, 460.0]),
        ..Default::default()
    };
    eframe::run_native("CrabPlay", native, Box::new(|_cc| Ok(Box::new(App::new()))))
}
