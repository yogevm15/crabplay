use crabplay_core::events::{EndInfo, EndReason};
use crabplay_core::{Error, ErrorKind};

/// Why a session ended, for people.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// For clients that say it in their own words (and languages).
    pub reason: Reason,
    /// One short sentence.
    pub title: String,
    /// What the user can do about it.
    pub hint: String,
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
            (Some("stopped" | "cancelled" | "pin-missing"), _) => return None,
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

    fn title(self, device: &str) -> String {
        match self {
            Reason::ReceiverLeft => return format!("{device} ended the session"),
            Reason::NoAnswer => return format!("{device} does not answer"),
            Reason::ConnectionLost => "The connection was lost",
            Reason::PairingFailed => "Pairing failed",
            Reason::PairingLost => return format!("{device} wants to be paired again"),
            Reason::Refused => return format!("{device} did not allow it"),
            Reason::Blocked => return format!("{device} cannot reach this computer"),
            Reason::Taken => return format!("{device} plays something else"),
            Reason::NotPlayable => return format!("{device} cannot play this file"),
            Reason::WifiDirectFailed => return format!("Cannot connect to {device}"),
            Reason::ReceiverUnsupported => "This does not work with this receiver",
            Reason::ComputerUnsupported => "This computer cannot do this",
            Reason::NoCapture => "The screen cannot be shared",
            Reason::CaptureLost => "Screen sharing broke off",
            Reason::FfmpegMissing => "ffmpeg is missing",
            Reason::FileMissing => "The file is gone",
            Reason::NoVideo => "There is no video in this file",
            Reason::Other => "Something went wrong",
        }
        .to_owned()
    }

    fn hint(self) -> &'static str {
        match self {
            Reason::ReceiverLeft => "Someone stopped it there, or something else plays now.",
            Reason::NoAnswer => "Check that it is on and on the same network as this computer.",
            Reason::ConnectionLost => {
                "Check the network and that the receiver is on, then try again."
            }
            Reason::PairingFailed => {
                "After several wrong PINs, wait a few minutes, then try again."
            }
            Reason::PairingLost => "Try again, and enter the PIN it shows.",
            Reason::Refused => "Try again, and allow CrabPlay when the TV asks.",
            Reason::Blocked => {
                "Allow CrabPlay in the firewall of this computer, then try again. Both have to be \
                 on the same network."
            }
            Reason::Taken => "Try again to play this there instead.",
            Reason::NotPlayable => "Try another file, or another receiver.",
            Reason::WifiDirectFailed => {
                "Make sure that it is on, near, and shows its screen mirroring page. Allow this \
                 computer there if it asks."
            }
            Reason::ReceiverUnsupported => {
                "It lacks something that is needed. The details say what."
            }
            Reason::ComputerUnsupported => "Something it needs is missing. The details say what.",
            Reason::NoCapture => "This desktop does not let CrabPlay see it. The details say why.",
            Reason::CaptureLost => "Try again to share it anew.",
            Reason::FfmpegMissing => "Install ffmpeg, then try again.",
            Reason::FileMissing => "It was moved or deleted. Choose it again.",
            Reason::NoVideo => "If it is music, play it as music.",
            Reason::Other => "Try again.",
        }
    }
}

impl Failure {
    fn new(reason: Reason, device: Option<&str>, detail: String) -> Failure {
        Failure {
            reason,
            title: reason.title(device.unwrap_or("The receiver")),
            hint: reason.hint().to_owned(),
            detail,
        }
    }

    /// `None` when there is nothing to tell: the user ended it.
    pub(crate) fn of_error(e: &Error) -> Option<Failure> {
        Some(Failure::new(Reason::of(e)?, e.device(), e.to_string()))
    }

    /// `None` when the file is over or the user ended the session.
    pub(crate) fn of_end(end: &EndInfo) -> Option<Failure> {
        let device = end.receivers.first().map(|r| r.stats.name.as_str());
        (end.reason == EndReason::ReceiversGone)
            .then(|| Failure::new(Reason::ReceiverLeft, device, String::new()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_the_user_did_is_no_failure() {
        for code in ["stopped", "cancelled", "pin-missing"] {
            let e = Error::new(ErrorKind::Closed, "x").with_code(code);
            assert_eq!(Failure::of_error(&e), None);
        }
    }

    #[test]
    fn names_the_receiver_and_keeps_the_detail() {
        let e = Error::new(ErrorKind::Io, "connect to 10.0.0.7: refused")
            .with_code("unreachable")
            .with_device("Living Room");
        let f = Failure::of_error(&e).unwrap();
        assert_eq!(f.reason, Reason::NoAnswer);
        assert_eq!(f.title, "Living Room does not answer");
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
            ("refused", Reason::Refused),
            ("blocked", Reason::Blocked),
            ("taken", Reason::Taken),
            ("not-playable", Reason::NotPlayable),
            ("direct-failed", Reason::WifiDirectFailed),
        ] {
            let e = Error::unsupported("x").with_code(code).with_device("Den");
            let failure = Failure::of_error(&e).unwrap();
            assert_eq!(failure.reason, reason);
            assert!(failure.title.contains("Den"), "{}", failure.title);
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
