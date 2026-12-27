//! CrabPlay for Windows: a WinUI 3 app (windows-reactor) on `crabplay-core`.
//!
//! [`model`] is what the window shows and how that changes, with the parts
//! [`receiver`] and [`player`], [`settings`] what is remembered, [`text`] what it
//! says; they are plain Rust and tested on every system. [`app`] runs them: discovery, sessions, timers. [`ui`] draws
//! them.

pub mod model;
pub mod player;
pub mod receiver;
pub mod settings;
pub mod text;

#[cfg(windows)]
pub mod app;
#[cfg(windows)]
pub mod previews;
#[cfg(windows)]
pub mod system;
#[cfg(windows)]
pub mod ui;
#[cfg(windows)]
pub mod xaml;
