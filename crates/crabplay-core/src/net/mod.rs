//! Finding receivers, and the transports to talk to them.

pub mod device;
pub mod direct;
pub mod discover;
pub mod dns;
pub mod http;
pub mod iface;
pub mod mdns;
#[cfg(all(target_os = "linux", feature = "portal"))]
pub mod network_manager;
pub mod probe;
pub mod receiver;
pub mod rtsp;
pub mod serve;
pub mod ssdp;
pub mod target;
pub mod tcp;
