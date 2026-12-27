//! Google Cast: Chromecasts, TVs with it, and speakers.
//!
//! - [`channel`]: the control connection, whose messages [`proto`] reads.
//! - [`session`]: launching an app on the receiver and leaving it.
//! - [`mirror`]: a picture and sound that are made here, sent as they come.
//!   [`offer`] agrees on the streams, [`flight`] brings one of them to the
//!   receiver in the packets of [`rtp`], and [`rtcp`] is what both sides say
//!   about that. Its [`sound`] never stops.
//! - [`live`]: the same for a receiver that has no app for that.
//! - [`media`]: files, which the receiver's own player fetches from here,
//!   as they are or as [`hls`] makes them.

#[cfg(all(target_os = "linux", feature = "portal"))]
use crate::{ctx::Ctx, error::Result, net::target::Target};

mod channel;
#[cfg(test)]
pub mod fake;
#[cfg(test)]
mod fake_mirror;
mod flight;
#[cfg(feature = "ffmpeg")]
mod hls;
mod live;
mod media;
mod mirror;
mod offer;
mod proto;
mod rtcp;
mod rtp;
mod session;
mod sound;

pub use media::connect_player;
pub use mirror::connect;

/// Whether the receiver answers.
#[cfg(all(target_os = "linux", feature = "portal"))]
pub fn check(target: &Target, ctx: &Ctx) -> Result<()> {
    session::Session::connect(target, ctx).map(drop)
}
