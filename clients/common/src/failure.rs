use crabplay_core::events::{EndInfo, EndReason};
use crabplay_core::{Error, ErrorKind};

/// Why a session ended, for people.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// What the clients say in their own words (and languages).
    pub reason: Reason,
    /// The technical message, for a details view. Empty when nothing went
    /// wrong ([`Reason::ReceiverLeft`]).
    pub detail: String,
}

/// The cases a user can tell apart, or do something about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// The receiver ended the session: no error.
    ReceiverLeft,
    /// The receiver cannot be reached.
    NoAnswer,
    ConnectionLost,
    /// The receiver takes no PIN (now), e.g. after several wrong ones.
    PairingFailed,
    /// Nobody entered the PIN in time.
    PinMissing,
    /// The receiver has forgotten the pairing.
    PairingLost,
    /// Somebody said no at the receiver.
    Refused,
    /// The receiver cannot connect to this computer: a firewall, mostly.
    Blocked,
    /// Something else plays there by now.
    Taken,
    /// The receiver plays no such file, in none of the forms it was offered.
    NotPlayable,
    /// The receiver could not be joined by Wi-Fi Direct.
    WifiDirectFailed,
    /// The receiver lacks something.
    ReceiverUnsupported,
    /// This computer lacks something.
    ComputerUnsupported,
    /// The screen cannot be captured here.
    NoCapture,
    /// The capture of the screen broke.
    CaptureLost,
    FfmpegMissing,
    FileMissing,
    /// The file is no video.
    NoVideo,
    Other,
}

impl Reason {
    /// `None` when there is nothing to tell: the user ended it.
    fn of(e: &Error) -> Option<Reason> {
        Some(match (e.code(), e.kind()) {
            (Some("stopped" | "cancelled"), _) => return None,
            (Some("pin-missing"), _) => Reason::PinMissing,
            (Some("ffmpeg-missing"), _) => Reason::FfmpegMissing,
            (Some("input-not-found"), _) => Reason::FileMissing,
            (Some("input-no-video"), _) => Reason::NoVideo,
            (Some("capture-unavailable"), _) => Reason::NoCapture,
            (Some("capture-failed"), _) => Reason::CaptureLost,
            (Some("no-receiver" | "unreachable"), _) => Reason::NoAnswer,
            (Some("connection-lost"), _) => Reason::ConnectionLost,
            (Some("pairing-required"), _) => Reason::PairingLost,
            (Some("refused"), _) => Reason::Refused,
            (Some("blocked"), _) => Reason::Blocked,
            (Some("taken"), _) => Reason::Taken,
            (Some("not-playable"), _) => Reason::NotPlayable,
            (Some("direct-failed"), _) => Reason::WifiDirectFailed,
            (Some("fairplay-required"), _) => Reason::ReceiverUnsupported,
            (_, ErrorKind::Auth) => Reason::PairingFailed,
            // Errors of the receiver's name it.
            (_, ErrorKind::Unsupported) if e.device().is_some() => Reason::ReceiverUnsupported,
            (_, ErrorKind::Unsupported) => Reason::ComputerUnsupported,
            (_, ErrorKind::Io | ErrorKind::Closed | ErrorKind::Timeout) => Reason::ConnectionLost,
            _ => Reason::Other,
        })
    }
}

impl Failure {
    /// `None` when there is nothing to tell: the user ended it.
    pub(crate) fn of_error(e: &Error) -> Option<Failure> {
        Some(Failure {
            reason: Reason::of(e)?,
            detail: e.to_string(),
        })
    }

    /// `None` when the file is over or the user ended the session.
    pub(crate) fn of_end(end: &EndInfo) -> Option<Failure> {
        (end.reason == EndReason::ReceiversGone).then(|| Failure {
            reason: Reason::ReceiverLeft,
            detail: String::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_the_user_did_is_no_failure() {
        for code in ["stopped", "cancelled"] {
            let e = Error::new(ErrorKind::Closed, "x").with_code(code);
            assert_eq!(Failure::of_error(&e), None);
        }
    }

    #[test]
    fn keeps_the_detail() {
        let e = Error::new(ErrorKind::Io, "connect to 10.0.0.7: refused")
            .with_code("unreachable")
            .with_device("Living Room");
        let f = Failure::of_error(&e).unwrap();
        assert_eq!(f.reason, Reason::NoAnswer);
        assert!(f.detail.contains("refused"));
    }

    #[test]
    fn a_receiver_lost_while_playing_is_a_lost_connection() {
        // Whatever kind of error the last try to reconnect ended with.
        for kind in [ErrorKind::Protocol, ErrorKind::Auth, ErrorKind::Io] {
            let e = Error::new(kind, "x")
                .with_code("connection-lost")
                .with_device("Living Room");
            assert_eq!(Reason::of(&e), Some(Reason::ConnectionLost));
        }
    }

    #[test]
    fn what_the_user_can_do_something_about() {
        for (code, reason) in [
            ("pin-missing", Reason::PinMissing),
            ("refused", Reason::Refused),
            ("blocked", Reason::Blocked),
            ("taken", Reason::Taken),
            ("not-playable", Reason::NotPlayable),
            ("direct-failed", Reason::WifiDirectFailed),
        ] {
            let e = Error::unsupported("x").with_code(code).with_device("Den");
            assert_eq!(Reason::of(&e), Some(reason));
        }
    }

    #[test]
    fn the_receiver_is_blamed_only_for_what_it_lacks() {
        let reason = |e: Error| Failure::of_error(&e).unwrap().reason;
        let lacks = || Error::unsupported("no H.264");
        assert_eq!(reason(lacks()), Reason::ComputerUnsupported);
        let its = lacks().with_device("Living Room");
        assert_eq!(reason(its), Reason::ReceiverUnsupported);
        let capture = lacks().with_code("capture-unavailable");
        assert_eq!(reason(capture), Reason::NoCapture);
    }
}
