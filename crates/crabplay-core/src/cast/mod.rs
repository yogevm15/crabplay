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

use std::net::SocketAddr;

use crate::ctx::Ctx;
use crate::error::Result;
use crate::net::device::Endpoint;
use crate::net::receiver::Cast;
use crate::net::target::Target;
use crate::storage::{clean, Storage};
use crate::types::Protocol;
use session::Session;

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

/// Asks the receiver at `addr` what discovery says about others.
pub fn describe(addr: SocketAddr) -> Result<Cast> {
    let target = Target::at(Protocol::Cast, addr);
    let info = Session::connect(&target, &Ctx::new(Storage::memory()))?.describe()?;
    let text = |key: &str| {
        let text = info[key].as_str().map(clean);
        text.filter(|t| !t.is_empty())
    };
    let address = || addr.ip().to_string();
    let name = text("friendlyName").unwrap_or_else(address);
    // The bits of `ca`.
    let can = info["deviceCapabilities"].as_u64().map(|can| can as u32);
    Ok(Cast::new(
        Endpoint::at(addr, name.clone()),
        text("deviceId").unwrap_or_else(address),
        name,
        text("deviceModel"),
        can,
    ))
}

/// Whether the receiver answers.
#[cfg(all(target_os = "linux", feature = "portal"))]
pub fn check(target: &Target, ctx: &Ctx) -> Result<()> {
    Session::connect(target, ctx).map(drop)
}
