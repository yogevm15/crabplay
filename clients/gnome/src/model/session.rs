//! A job on its way, and how it ended.

use std::path::PathBuf;
use std::time::Duration;

use crabplay_client::{Failure, Msg, Rates, Reason};
use crabplay_core::{Kind, Playback, Protocol};

use super::{Media, Receiver};
use crate::i18n::{gettext, gettext_with, ngettext_with};

/// How much news of a position may ignore a seek: it was refused then.
const PATIENCE: u32 = 10;

/// From the start of a job until the user leaves its view.
#[derive(Debug, Clone, PartialEq)]
pub struct Session {
    pub media: Media,
    /// A picture of what plays: a frame of the video, the album's cover.
    pub artwork: Option<PathBuf>,
    pub receiver: Receiver,
    pub phase: Phase,
    /// It got as far as playing.
    pub played: bool,
    pub rates: Option<Rates>,
    /// How it goes with a file that the receiver plays by itself.
    pub playback: Option<Playback>,
    seek: Option<Seek>,
    /// The receiver may be asking its viewer whether to allow this.
    asks: bool,
    /// How much later than here the receiver shows the picture.
    behind: Option<Duration>,
    /// The screen is shared, but its sound could not be had.
    pub silent: bool,
    network: Network,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    Connecting,
    /// The receiver wants a PIN, or checks it. `slow`: it has done so for a
    /// while; a receiver makes the user wait after a wrong one.
    Pairing {
        slow: bool,
    },
    Playing,
    Reconnecting,
    /// The user stopped it; the receiver has to hear about it.
    Stopping,
    /// Not because of the user.
    Over(Failure),
}

/// A jump that the receiver has not made yet.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Seek {
    from: Duration,
    to: Duration,
    /// How often it was somewhere else since.
    elsewhere: u32,
}

/// How well the network carries it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Health {
    Good,
    /// It copes, with a worse picture.
    Lowered,
    /// Pictures get lost.
    Lossy,
}

impl Session {
    pub fn new(media: Media, artwork: Option<PathBuf>, receiver: Receiver) -> Session {
        Session {
            media,
            artwork,
            receiver,
            phase: Phase::Connecting,
            played: false,
            rates: None,
            playback: None,
            seek: None,
            asks: false,
            behind: None,
            silent: false,
            network: Network::default(),
        }
    }

    pub fn is_over(&self) -> bool {
        matches!(self.phase, Phase::Over(_))
    }

    pub fn health(&self) -> Health {
        if self.rates.is_some_and(|r| r.lowered) {
            Health::Lowered
        } else if self.network.slow {
            Health::Lossy
        } else {
            Health::Good
        }
    }

    /// Whether the receiver has to be allowed something now.
    pub fn asks(&self) -> bool {
        self.asks && self.phase == Phase::Connecting
    }

    /// What the user may have to know or do now, if anything.
    pub fn note(&self) -> String {
        match (&self.phase, &self.media) {
            // Miracast receivers do not tell whether they ask.
            _ if self.asks() => gettext("It may be asking now. Connecting can take a minute."),
            (Phase::Connecting, Media::Screen) => gettext(
                "If your desktop asks, choose what to share. Some TVs then take a few seconds.",
            ),
            (Phase::Connecting, _) => gettext("Some TVs take a few seconds."),
            (Phase::Pairing { slow: true }, _) => {
                gettext("After a wrong PIN, your TV may make you wait a minute.")
            }
            (Phase::Playing, Media::Screen)
                if self.behind.is_none()
                    && self.receiver.method(Kind::Screen) == Some(Protocol::Dlna) =>
            {
                gettext("It takes some seconds until the TV shows the picture")
            }
            _ => {
                let silent = self
                    .silent
                    .then(|| gettext("This computer’s sound could not be captured."));
                // Nobody notices with a film.
                let behind = self.behind.filter(|_| self.media == Media::Screen);
                let behind = behind.map(|by| {
                    let seconds = by.as_secs_f64().round().max(1.0) as u32;
                    ngettext_with("About {} second behind", "About {} seconds behind", seconds)
                });
                let notes: Vec<String> = behind.into_iter().chain(silent).collect();
                notes.join("\n")
            }
        }
    }

    /// Where the file is, or will be once the receiver has followed.
    pub fn position(&self) -> Duration {
        let playback = self.playback.unwrap_or_default();
        self.seek.map_or(playback.position, |seek| seek.to)
    }

    /// Notes that the receiver was told to go on from `to`; returns that place
    /// in the file.
    pub fn seek(&mut self, to: Duration) -> Duration {
        let playback = self.playback.unwrap_or_default();
        let to = playback.duration.map_or(to, |end| to.min(end));
        self.seek = Some(Seek {
            from: playback.position,
            to,
            elsewhere: 0,
        });
        to
    }

    /// Takes in how it goes; the caller deals with [`Msg::Ended`].
    pub fn update(&mut self, msg: &Msg) {
        match msg {
            _ if self.phase == Phase::Stopping => {}
            Msg::Pin(..) => {
                self.phase = Phase::Pairing { slow: false };
                self.asks = false;
            }
            Msg::Paired => self.phase = Phase::Connecting,
            Msg::Asks => self.asks = true,
            Msg::Playing => {
                self.phase = Phase::Playing;
                self.asks = false;
                self.played = true;
                self.network = Network::default();
            }
            Msg::Reconnecting => self.phase = Phase::Reconnecting,
            Msg::Rates(rates) => {
                self.rates = Some(*rates);
                self.network.update(rates);
            }
            Msg::Playback(now) => {
                self.playback = Some(*now);
                self.seek.take_if(|seek| !seek.waits(now));
            }
            Msg::Behind(by) => self.behind = Some(*by),
            Msg::NoSound => self.silent = true,
            Msg::Ended(_) => {}
        }
    }
}

impl Seek {
    /// Whether the receiver has still to make it.
    fn waits(&mut self, now: &Playback) -> bool {
        self.elsewhere += 1;
        let made = now.position.abs_diff(self.to) <= now.position.abs_diff(self.from);
        now.seekable && !made && self.elsewhere < PATIENCE
    }
}

/// Why it ended on `receiver`, and what to do about it.
pub fn explain(reason: Reason, receiver: &Receiver) -> (String, String) {
    let (title, hint) = causes(reason, &receiver.name);
    let methods = [
        Reason::NoAnswer,
        Reason::PairingFailed,
        Reason::Blocked,
        Reason::NotPlayable,
        Reason::WifiDirectFailed,
        Reason::ReceiverUnsupported,
    ];
    match receiver.choice() {
        Some(chosen) if methods.contains(&reason) => {
            let method = gettext_with(
                "You chose {} for it. Automatic may work better.",
                &chosen.to_string(),
            );
            (title, format!("{hint}\n\n{method}"))
        }
        _ => (title, hint),
    }
}

fn causes(reason: Reason, receiver: &str) -> (String, String) {
    let title = match reason {
        Reason::ReceiverLeft => gettext_with("{} Ended the Session", receiver),
        Reason::NoAnswer => gettext_with("{} Does Not Answer", receiver),
        Reason::ConnectionLost => gettext("Connection Lost"),
        Reason::PairingFailed => gettext("Pairing Failed"),
        Reason::PairingLost => gettext_with("{} Wants to Pair Again", receiver),
        Reason::Refused => gettext_with("{} Did Not Allow It", receiver),
        Reason::Blocked => gettext_with("{} Cannot Reach This Computer", receiver),
        Reason::Taken => gettext_with("Something Else Started Playing on {}", receiver),
        Reason::NotPlayable => gettext_with("{} Cannot Play This File", receiver),
        Reason::WifiDirectFailed => gettext_with("Cannot Connect to {}", receiver),
        Reason::ReceiverUnsupported => gettext_with("{} Cannot Play This", receiver),
        Reason::ComputerUnsupported => gettext("This Computer Cannot Do This"),
        Reason::NoCapture => gettext("The Screen Cannot Be Shared"),
        Reason::CaptureLost => gettext("Screen Sharing Broke Off"),
        Reason::FfmpegMissing => gettext("FFmpeg Is Missing"),
        Reason::FileMissing => gettext("The File Is Gone"),
        Reason::NoVideo => gettext("No Video in This File"),
        Reason::Other => gettext("Something Went Wrong"),
    };
    let hint = match reason {
        Reason::ReceiverLeft => {
            gettext("It was stopped there, or something else is playing on it now.")
        }
        Reason::NoAnswer => gettext("Check that it is switched on and on the same network."),
        Reason::ConnectionLost => gettext("Check your network and that the TV is switched on."),
        Reason::PairingFailed => {
            gettext("After several wrong PINs, wait a few minutes before you try again.")
        }
        Reason::PairingLost => gettext("Try again, and enter the PIN it shows."),
        Reason::Refused => gettext("Try again, and allow CrabPlay when the TV asks."),
        Reason::Blocked => {
            gettext("Allow CrabPlay in the firewall of this computer, then try again. Both have to be on the same network.")
        }
        Reason::Taken => gettext("Try again to play this there instead."),
        Reason::NotPlayable => gettext("Try another file, or another TV or speaker."),
        Reason::WifiDirectFailed => gettext(
            "Check that Wi-Fi is on here, and that the TV is near and shows its screen mirroring page. Allow this computer there if it asks.",
        ),
        Reason::ReceiverUnsupported => {
            gettext("It lacks something that is needed. The details say what.")
        }
        Reason::ComputerUnsupported => {
            gettext("Something that is needed is missing. The details say what.")
        }
        Reason::NoCapture => gettext("Your desktop does not allow it. The details say why."),
        Reason::CaptureLost => gettext("Your desktop stopped sending the picture."),
        Reason::FfmpegMissing => gettext("Install FFmpeg, then try again."),
        Reason::FileMissing => gettext("It was moved or deleted. Go back and choose it again."),
        Reason::NoVideo => gettext("If it is music, go back and choose Play Music."),
        Reason::Other => gettext("Trying again may help. The details say what happened."),
    };
    (title, hint)
}

/// Whether the network is slow, judged over some seconds: a verdict that
/// changes with every hiccup helps nobody.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Network {
    slow: bool,
    strain: u8,
    /// Seconds since it (re)connected. The first ones always lose pictures.
    seconds: u32,
}

impl Network {
    fn update(&mut self, rates: &Rates) {
        self.seconds += 1;
        // Fewer are hard to see.
        let lossy = rates.dropped as f64 > (rates.fps * 0.1).max(2.0);
        if lossy && self.seconds > 3 {
            self.strain = (self.strain + 2).min(6);
        } else {
            self.strain = self.strain.saturating_sub(1);
        }
        self.slow = self.strain >= if self.slow { 1 } else { 4 };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::tests::receiver;

    fn session() -> Session {
        let tv = receiver("TV", &[Protocol::AirPlay]);
        Session::new(Media::Screen, None, tv)
    }

    fn second(session: &mut Session, dropped: u64) {
        session.update(&Msg::Rates(Rates {
            fps: 60.0,
            dropped,
            ..Rates::default()
        }));
    }

    #[test]
    fn the_network_is_slow_only_when_it_stays_so() {
        let mut s = session();
        s.update(&Msg::Playing);
        for _ in 0..3 {
            second(&mut s, 40); // Starting up.
        }
        assert_eq!(s.health(), Health::Good);
        second(&mut s, 0);
        second(&mut s, 40);
        assert_eq!(s.health(), Health::Good, "a hiccup");
        second(&mut s, 40);
        assert_eq!(s.health(), Health::Lossy);
        second(&mut s, 0);
        assert_eq!(s.health(), Health::Lossy, "still recovering");
        for _ in 0..3 {
            second(&mut s, 0);
        }
        assert_eq!(s.health(), Health::Good);
    }

    #[test]
    fn a_right_pin_leaves_the_user_to_the_desktops_dialog() {
        let mut s = session();
        s.phase = Phase::Pairing { slow: true };
        assert!(s.note().contains("wrong PIN"));
        s.update(&Msg::Paired);
        assert!(s.note().contains("choose what to share"));
        // A file needs no such choice.
        s.media = Media::Video("/films/a.mkv".into());
        assert!(!s.note().contains("choose what to share"));
    }

    #[test]
    fn a_stopped_session_stays_stopped() {
        let mut s = session();
        s.phase = Phase::Stopping;
        s.update(&Msg::Playing);
        s.update(&Msg::Reconnecting);
        assert_eq!(s.phase, Phase::Stopping);
        assert!(!s.played);
    }

    #[test]
    fn says_what_to_do_at_the_tv() {
        let mut s = session();
        s.update(&Msg::Asks);
        assert!(s.asks());
        assert!(s.note().contains("asking"));
        s.update(&Msg::Playing);
        assert!(!s.asks());
        assert_eq!(s.note(), "");
    }

    #[test]
    fn says_how_far_the_picture_is_behind() {
        let mut s = session();
        s.receiver = receiver("TV", &[Protocol::Dlna]);
        s.update(&Msg::Playing);
        assert!(s.note().contains("until the TV shows"));
        for (ms, text) in [
            (400, "About 1 second behind"),
            (3300, "About 3 seconds behind"),
        ] {
            s.update(&Msg::Behind(Duration::from_millis(ms)));
            assert_eq!(s.note(), text);
        }
        s.update(&Msg::NoSound);
        assert_eq!(s.note().lines().count(), 2);
        s.media = Media::Video("/films/a.mkv".into());
        assert_eq!(s.note().lines().count(), 1);
    }

    #[test]
    fn a_chosen_method_may_be_the_reason() {
        let mut tv = receiver("TV", &[Protocol::Cast, Protocol::Dlna]);
        let hint = |tv: &Receiver, reason| explain(reason, tv).1;
        assert!(!hint(&tv, Reason::Blocked).contains("Automatic"));
        tv.chosen = Some(Protocol::Cast);
        assert!(hint(&tv, Reason::Blocked).contains("You chose Google Cast"));
        assert!(!hint(&tv, Reason::FileMissing).contains("Automatic"));
    }

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    /// The receiver is at `position` of a film of 100 s.
    fn at(position: u64) -> Msg {
        let mut now = Playback::default();
        now.position = secs(position);
        now.duration = Some(secs(100));
        now.seekable = true;
        Msg::Playback(now)
    }

    #[test]
    fn a_seek_shows_its_goal_until_the_receiver_is_there() {
        let mut s = session();
        s.update(&at(20));
        assert_eq!(s.seek(secs(60)), secs(60));
        // It takes its time.
        s.update(&at(21));
        assert_eq!(s.position(), secs(60));
        // The next one begins there, and stays in the film.
        assert_eq!(s.seek(s.position() + secs(70)), secs(100));
        // It goes to the next keyframe.
        s.update(&at(98));
        assert_eq!(s.position(), secs(98));
        s.update(&at(20));
        assert_eq!(s.position(), secs(20));
    }

    #[test]
    fn a_refused_seek_is_given_up() {
        let mut s = session();
        s.update(&at(50));
        s.seek(secs(10));
        for position in 51..60 {
            s.update(&at(position));
            assert_eq!(s.position(), secs(10));
        }
        s.update(&at(60));
        assert_eq!(s.position(), secs(60));

        // Or at once, when it says that it cannot.
        s.seek(secs(10));
        let mut now = Playback::default();
        now.position = secs(61);
        s.update(&Msg::Playback(now));
        assert_eq!(s.position(), secs(61));
    }
}
