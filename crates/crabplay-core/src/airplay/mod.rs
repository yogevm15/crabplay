//! The AirPlay mirroring sender: TXT records, pairing (HAP, legacy, the
//! optional FairPlay of the LGPL `crabplay-fairplay` crate), the encrypted
//! control channel, session setup, timing, video and audio streams, and
//! the [`sink::MirrorSink`] that ties them together.

pub mod audio;
pub mod credentials;
pub mod discovery;
pub mod events;
#[cfg(test)]
pub mod fake_mirror;
pub mod info;
pub mod keys;
pub mod legacy_pair;
pub mod mdc;
pub mod mirror;
mod options;
pub mod pair;
pub mod pairing;
pub mod policy;
pub mod secure;
pub mod session;
pub mod setup;
pub mod sink;
pub mod timing;

pub use options::MirrorOptions;
