use crabplay_core::events::EndReason;
use crabplay_core::{EndInfo, Error, ErrorKind};

/// Why a session ended, for people.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// One short sentence.
    pub title: String,
    /// What the user can do about it.
    pub hint: String,
    /// The technical message, for a details view. Empty when there is no more
    /// to tell: nothing broke.
    pub detail: String,
}

impl Failure {
    /// How a session ended that did not fail: `None` when what was sent is
    /// over or the user ended it here, but not when that came from the TV.
    pub(crate) fn of_end(end: &EndInfo) -> Option<Failure> {
        if end.reason != EndReason::ReceiversGone {
            return None;
        }
        let device = end.receivers.first().map(|r| r.stats.name.as_str());
        Some(Failure {
            title: format!("{} ended the session", device.unwrap_or("The receiver")),
            hint: "It was stopped there, or something else is playing on it now.".to_owned(),
            detail: String::new(),
        })
    }

    /// `None` when there is nothing to tell: the user ended it.
    pub(crate) fn new(e: &Error) -> Option<Failure> {
        let device = e.device().unwrap_or("The receiver").to_owned();
        let (title, hint) = match (e.code(), e.kind()) {
            (Some("stopped" | "cancelled" | "pin-missing"), _) => return None,
            (Some("ffmpeg-missing"), _) => (
                "ffmpeg is missing".to_owned(),
                "Install ffmpeg, then try again.",
            ),
            (Some("input-not-found"), _) => (
                "The file is gone".to_owned(),
                "It was moved or deleted. Choose it again.",
            ),
            (Some("no-receiver" | "unreachable"), _) => (
                format!("{device} does not answer"),
                "Check that it is on and in the same network as this computer.",
            ),
            (Some("pairing-rejected"), _) => (
                "Pairing failed".to_owned(),
                "Check the PIN and try again. After several wrong tries, wait a minute.",
            ),
            (Some("pairing-required"), _) => (
                format!("{device} wants to be paired again"),
                "Try again, and enter the PIN it shows.",
            ),
            (Some("fairplay-required"), _) | (_, ErrorKind::Unsupported) => (
                "This does not work with this receiver".to_owned(),
                "It lacks something that is needed. The details say what.",
            ),
            (_, ErrorKind::Io | ErrorKind::Closed | ErrorKind::Timeout) => (
                "The connection was lost".to_owned(),
                "Check the network and that the receiver is on, then try again.",
            ),
            _ => ("Something went wrong".to_owned(), "Try again."),
        };
        Some(Failure {
            title,
            hint: hint.to_owned(),
            detail: e.to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_the_user_did_is_no_failure() {
        for code in ["stopped", "cancelled", "pin-missing"] {
            let e = Error::new(ErrorKind::Closed, "x").with_code(code);
            assert_eq!(Failure::new(&e), None);
        }
    }

    #[test]
    fn names_the_receiver_and_keeps_the_detail() {
        let e = Error::new(ErrorKind::Io, "connect to 10.0.0.7: refused")
            .with_code("unreachable")
            .with_device("Living Room");
        let f = Failure::new(&e).unwrap();
        assert_eq!(f.title, "Living Room does not answer");
        assert!(f.detail.contains("refused"));
    }
}
