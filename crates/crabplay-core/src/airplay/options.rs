//! Settings for establishing an AirPlay mirroring session.

use std::time::Duration;

use crate::types::Wish;

/// Options for a mirroring session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirrorOptions {
    /// The playout delay the user asked for, else what suits the session
    /// ([`Leads::new`](crate::airplay::policy::Leads::new)).
    pub latency_ms: Option<u32>,
    /// Whether the encode will carry audio for this receiver.
    pub audio: bool,
    /// Our name in SETUP.
    pub name: String,
    /// Allow PTP (else always NTP).
    pub ptp: bool,
    /// No answer to `POST /feedback` (sent every 2 s) for this long: the
    /// receiver is lost (`push` fails with a timeout).
    pub feedback_timeout: Duration,
    /// Plan up to the receiver's decoder maximum (`widthPixelsMax`),
    /// not only its nominal canvas: for a resolution chosen explicitly.
    pub decoder_max: bool,
}

/// Default [`MirrorOptions::feedback_timeout`]: three missed `/feedback`
/// rounds.
pub const FEEDBACK_TIMEOUT: Duration = Duration::from_secs(7);

impl From<&Wish> for MirrorOptions {
    fn from(wish: &Wish) -> MirrorOptions {
        MirrorOptions {
            latency_ms: wish.latency_ms,
            audio: wish.audio,
            // An explicit size may go past the canvas, up to the decoder.
            decoder_max: wish.explicit_size,
            ..MirrorOptions::default()
        }
    }
}

impl Default for MirrorOptions {
    fn default() -> MirrorOptions {
        MirrorOptions {
            latency_ms: None,
            audio: true,
            name: "crabplay".into(),
            ptp: true,
            feedback_timeout: FEEDBACK_TIMEOUT,
            decoder_max: false,
        }
    }
}

/// A receiver as its `/info` names it (`deviceID`, `sourceVersion`): what
/// the PTP memory keeps. A software
/// update gives it a new key, so it gets PTP again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiverKey {
    pub device_id: String,
    pub source_version: String,
}

/// Samples per ALAC frame on the wire.
pub const ALAC_FRAME_SAMPLES: u32 = 352;
