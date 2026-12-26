#![doc = include_str!("../README.md")]
#![warn(missing_docs)]
#[macro_use]
pub mod log;

mod airplay;
mod api;
mod codec;
mod crypto;
mod ctx;
mod error;
pub mod events;
mod media;
mod net;
mod opts;
mod session;
mod storage;
mod types;
mod util;

#[cfg(feature = "ffmpeg")]
pub use api::find_ffmpeg;
pub use api::{
    discover, discover_with, play, play_audio, screen, screen_sources, stream, test_pattern,
    AudioWriter, ConfigFormat, Discovery, Frame, FrameBuffer, Input, Options, PairingState,
    PixelFormat, ReceiverInfo, ScreenSource, Session, SessionState, Shareable, Stopper, Stream,
    Written, H264,
};
pub use api::{display_limits, pair, pair_with, receiver_name, unpair, DisplayLimits, Pairing};
pub use error::{Error, ErrorKind, Result};
pub use events::{EndInfo, Event, Paired, PinRequest, Started, Stats};
pub use net::discover::{AirPlayService, DeviceInfo as Device, Endpoint};
pub use storage::Storage;
pub use types::Encoder;
