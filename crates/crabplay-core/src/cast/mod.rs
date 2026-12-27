//! Google Cast: Chromecasts, TVs with it, and speakers.
//!
//! - [`channel`]: the control connection, whose messages [`proto`] reads.
//! - [`session`]: launching an app on the receiver and leaving it.
//! - [`media`]: files, which the receiver's own player fetches from here,
//!   as they are or as [`hls`] makes them.

mod channel;
#[cfg(test)]
mod fake;
#[cfg(feature = "ffmpeg")]
mod hls;
mod media;
mod proto;
mod session;

pub use media::connect_player;
