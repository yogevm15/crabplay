//! CrabPlay for GNOME: mirror the screen (through the desktop's
//! screen-sharing portal), play video files and audio files to an AirPlay
//! receiver. GTK 4 + libadwaita on top of `crabplay-core`.
//!
//! GTK runs on the main thread; whatever waits for the network runs on a
//! worker thread and talks back through a channel drained on the main loop.

mod app;
mod choices;
mod settings;

use adw::prelude::*;
use gtk::glib;

const APP_ID: &str = "io.github.crabplay.Gnome";

fn main() -> glib::ExitCode {
    crabplay_client::log_to_stderr();
    let application = adw::Application::builder().application_id(APP_ID).build();
    application.connect_activate(|application| {
        // Launched again: there is one window, which may be hidden while its
        // session ends.
        match application.windows().first() {
            Some(window) => window.present(),
            None => app::open(application),
        }
    });
    application.run()
}
