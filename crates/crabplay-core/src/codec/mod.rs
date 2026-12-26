//! Wire formats.
//!
//! - [`bplist`]: binary property lists (AirPlay `/info`, RTSP SETUP bodies).
//! - [`tlv8`]: HAP TLV8 (AirPlay pair-setup / pair-verify).
//!
//! Every decoder works on untrusted bytes: errors, never panics.

pub mod bplist;
#[cfg(test)]
pub(crate) mod fuzz;
pub mod tlv8;
