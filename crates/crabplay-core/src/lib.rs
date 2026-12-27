#![doc = include_str!("../README.md")]
#![warn(missing_docs)]
#[macro_use]
pub mod log;

mod airplay;
mod api;
mod cast;
mod codec;
mod crypto;
mod ctx;
mod dlna;
mod error;
pub mod events;
mod media;
mod miracast;
mod net;
mod opts;
mod session;
mod storage;
mod types;
mod util;

#[cfg(feature = "ffmpeg")]
pub use api::find_ffmpeg;
pub use api::{
    choose_protocol, discover, discover_with, play, play_audio, play_item, screen, screen_sources,
    stream, test_pattern, AudioWriter, ConfigFormat, Discovery, Frame, FrameBuffer, Input, Options,
    PairingState, PixelFormat, ReceiverInfo, ScreenSource, Session, SessionState, Shareable,
    Stopper, Stream, Written, H264,
};
pub use api::{pair, pair_with, receiver_name, unpair, Pairing};
pub use error::{Error, ErrorKind, Result};
pub use events::{Behind, EndInfo, Event, Paired, Picture, PinRequest, Started, Stats};
pub use media::item::{AudioTrack, Contents, Item, VideoTrack};
pub use net::direct::{DirectGroup, DirectLink, DirectPeer};
pub use net::discover::DeviceInfo as Device;
#[cfg(all(target_os = "linux", feature = "portal"))]
pub use net::network_manager::{Search, WifiDirect};
pub use net::receiver::{Kind, Need};
pub use session::Remote;
pub use storage::Storage;
pub use types::{Encoder, PlayState, Playback, Protocol};
