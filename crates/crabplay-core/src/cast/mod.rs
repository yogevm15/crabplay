//! Google Cast Streaming sender (PLAN §8).
//!
//! Owner: W8.
//!
//! - [`channel`]: TLS control channel, framing, heartbeat.
//! - [`messages`]: `tp.connection` / `tp.heartbeat` / `receiver` payloads.
//! - [`rtp`]: Cast RTP packets, frame ids, AES-CTR frame crypto.
//! - [`rtcp`]: Sender Reports, receiver feedback (ACK/NACK/PLI/logs).
//! - [`streaming`]: OFFER/ANSWER and the negotiated session.
//! - [`retransmit`]: per-stream frame history, ACK/NACK, kickstart, limits.
//! - [`sink`]: [`StreamingSink`] (the `types::Sink`) and [`connect`].
//! - `annexb`: AVCC → Annex B for H.264 frames.
//!
//! Without the `cast` feature only [`CastOptions`] is compiled.

mod options;

#[allow(unused_imports)]
pub use options::{AacFraming, CastOptions};
