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

pub use api::{
    discover, discover_with, play, play_audio, screen, stream, test_pattern, AudioWriter,
    ConfigFormat, Discovery, Frame, FrameBuffer, Input, Options, PairingState, PixelFormat,
    ReceiverInfo, ScreenSource, Session, SessionState, Stopper, Stream, Written, H264,
};
pub use api::{display_limits, pair, pair_with, unpair, DisplayLimits, Pairing};
pub use error::{Error, ErrorKind, Result};
pub use events::{EndInfo, Event, Paired, PinRequest, Started, Stats};
pub use net::discover::{AirPlayService, DeviceInfo as Device, Endpoint};
pub use storage::{storage_fn, Storage, StorageBackend, StorageFn};
pub use types::Encoder;
