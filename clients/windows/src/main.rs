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

use crabplay_core::{Device, Discovery, Event, Options, ScreenSource, Stopper};
use eframe::egui;

/// From the worker threads to the UI.
enum Msg {
    Pin(String, mpsc::Sender<Option<String>>),
    Started(Stopper, String),
    Stats(String),
    Ended(Option<String>),
}

#[derive(Clone)]
enum Job {
    Video(PathBuf),
    Audio(PathBuf),
    Screen(ScreenSource),
}

#[derive(PartialEq, Clone, Copy)]
enum ShareWhat {
    Monitor,
    Window,
}

struct App {
    discovery: Option<Discovery>,
    discovery_error: Option<String>,
    devices: Vec<Device>,
    last_refresh: Instant,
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
    busy: bool,
    stopper: Option<Stopper>,
    status: String,
    stats: String,
    notice: Option<String>,
    pin: Option<(String, String, mpsc::Sender<Option<String>>)>,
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
            last_refresh: Instant::now() - Duration::from_secs(10),
            selected: None,
            fps60: true,
            latency_ms: 0,
            sound: true,
            share_what: ShareWhat::Monitor,
            monitor: 1,
            window_title: String::new(),
            tx,
            rx,
            busy: false,
            stopper: None,
            status: "Idle".into(),
            stats: String::new(),
            notice: None,
            pin: None,
        }
    }

    fn refresh(&mut self) {
        if self.last_refresh.elapsed() < Duration::from_secs(1) {
            return;
        }
        self.last_refresh = Instant::now();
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
            .cloned()
        else {
            self.notice = Some("No AirPlay receiver selected".into());
            return;
        };
        self.busy = true;
        self.status = format!("Connecting to {}…", device.name);
        self.stats.clear();

        let mut options = Options::new().to_device(&device);
        if matches!(job, Job::Screen(_)) {
            options = options.fps(if self.fps60 { 60 } else { 30 });
        }
        if self.latency_ms > 0 {
            options = options.latency(Duration::from_millis(self.latency_ms as u64));
        }
        if !self.sound {
            options = options.no_audio();
        }
        let (events, ectx) = (self.tx.clone(), ctx.clone());
        let (pins, pctx) = (self.tx.clone(), ctx.clone());
        options = options
            .on_event(move |e| {
                if let Event::Stats(s) = e {
                    let secs = s.elapsed_ms as f64 / 1000.0;
                    let fps = if secs > 0.0 {
                        s.video_frames as f64 / secs
                    } else {
                        0.0
                    };
                    let mbps = if secs > 0.0 {
                        s.video_bytes as f64 * 8.0 / secs / 1e6
                    } else {
                        0.0
                    };
                    let t = s.elapsed_ms / 1000;
                    let _ = events.send(Msg::Stats(format!(
                        "{}:{:02} · {fps:.0} fps · {mbps:.1} Mbit/s",
                        t / 60,
                        t % 60
                    )));
                    ectx.request_repaint();
                }
            })
            .on_pin(move |req| {
                let (back, answer) = mpsc::channel();
                pins.send(Msg::Pin(req.name.clone(), back)).ok()?;
                pctx.request_repaint();
                answer.recv_timeout(Duration::from_secs(300)).ok().flatten()
            });

        let title = match &job {
            Job::Video(p) | Job::Audio(p) => format!(
                "Playing {}",
                p.file_name()
                    .map(|n| n.to_string_lossy())
                    .unwrap_or_default()
            ),
            Job::Screen(_) => "Sharing the screen".into(),
        };
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let started = match job {
                Job::Video(p) => crabplay_core::play(crabplay_core::Input::path(p), options),
                Job::Audio(p) => crabplay_core::play_audio(p, options),
                Job::Screen(s) => crabplay_core::screen(s, options),
            };
            match started {
                Ok(session) => {
                    let _ = tx.send(Msg::Started(session.stopper(), title));
                    ctx.request_repaint();
                    let end = session.wait();
                    let _ = tx.send(Msg::Ended(end.err().map(|e| e.to_string())));
                }
                Err(e) => {
                    let _ = tx.send(Msg::Ended(Some(e.to_string())));
                }
            }
            ctx.request_repaint();
        });
    }

    fn drain(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Started(s, title) => {
                    self.stopper = Some(s);
                    self.status = title;
                }
                Msg::Stats(s) => self.stats = s,
                Msg::Ended(err) => {
                    self.busy = false;
                    self.stopper = None;
                    self.status = "Idle".into();
                    self.stats.clear();
                    if let Some(e) = err {
                        self.notice = Some(e);
                    }
                }
                Msg::Pin(name, back) => self.pin = Some((name, String::new(), back)),
            }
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
        self.drain();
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
            ui.add_enabled_ui(!self.busy, |ui| {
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
                    ui.checkbox(&mut self.sound, "Send sound");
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
                        if ui
                            .add_enabled(self.stopper.is_some(), egui::Button::new("Stop"))
                            .clicked()
                        {
                            if let Some(s) = &self.stopper {
                                s.stop();
                            }
                        }
                    });
                });
            });

            if let Some(n) = self.notice.clone() {
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.colored_label(egui::Color32::from_rgb(230, 160, 60), n);
                    if ui.small_button("Dismiss").clicked() {
                        self.notice = None;
                    }
                });
            }
        });

        // PIN dialog.
        let mut answer: Option<Option<String>> = None;
        if let Some((name, text, _)) = &mut self.pin {
            egui::Window::new("Pair with the receiver")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.label(format!("Enter the PIN shown on {name}"));
                    let r = ui.text_edit_singleline(text);
                    r.request_focus();
                    ui.horizontal(|ui| {
                        if ui.button("Pair").clicked()
                            || (r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)))
                        {
                            answer = Some(Some(text.trim().to_owned()));
                        }
                        if ui.button("Cancel").clicked() {
                            answer = Some(None);
                        }
                    });
                });
        }
        if let Some(a) = answer {
            if let Some((_, _, back)) = self.pin.take() {
                let _ = back.send(a.filter(|p| !p.is_empty()));
            }
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if let Some(s) = &self.stopper {
            s.stop();
        }
    }
}

fn main() -> eframe::Result<()> {
    let native = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("CrabPlay")
            .with_inner_size([460.0, 560.0])
            .with_min_inner_size([380.0, 460.0]),
        ..Default::default()
    };
    eframe::run_native("CrabPlay", native, Box::new(|_cc| Ok(Box::new(App::new()))))
}
