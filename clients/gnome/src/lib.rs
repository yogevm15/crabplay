//! CrabPlay for GNOME: share the screen (through the desktop's
//! screen-sharing portal), play videos and music on TVs and speakers.
//! GTK 4 + libadwaita on top of `crabplay-core`.
//!
//! [`model`] says what there is to show, [`ui`] shows it and turns clicks
//! into `win.*` actions, and [`app`] carries those out. GTK runs on the main
//! thread; whatever waits for the network runs on a worker thread and talks
//! back through a channel drained on the main loop.
//!
//! A library only so that `examples/states.rs` can show every state.

pub mod app;
mod i18n;
pub mod model;
mod mpris;
pub mod settings;
pub mod ui;

pub const APP_ID: &str = "io.github.crabplay.Gnome";
