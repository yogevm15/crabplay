//! CrabPlay for Windows: a WinUI 3 app (windows-reactor) on `crabplay-core`.
//!
//! [`model`] is what the window shows and how that changes, [`settings`] what
//! is remembered; both are plain Rust and tested on every system. [`app`]
//! runs them: discovery, sessions, timers. [`ui`] draws them.

pub mod model;
pub mod settings;

#[cfg(windows)]
pub mod app;
#[cfg(windows)]
pub mod system;
#[cfg(windows)]
pub mod ui;
