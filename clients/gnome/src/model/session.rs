//! A job on its way, and how it ended.

use std::path::PathBuf;
use std::time::Duration;

use crabplay_client::{clock, Failure, Msg, Rates, Reason};
use crabplay_core::{Need, PlayState, Playback, Protocol};

use super::{Media, Receiver};
use crate::i18n::{gettext, gettext_with, ngettext_with};
use crate::settings::Settings;

/// How much news of a file may ignore what the user wants: it was refused then.
const PATIENCE: u32 = 10;

/// How long a DLNA receiver may take to show the picture, in seconds. It has
/// said by then how far it is behind, or never will.
const BEGINS: u32 = 15;

/// Nobody minds to see less than that again.
const WORTH: Duration = Duration::from_secs(10);

/// From the start of a job until the user leaves its view.
#[derive(Debug, Clone, PartialEq)]
pub struct Session {
    pub media: Media,
    /// A picture of what plays: a frame of the video, the album's cover.
    pub artwork: Option<PathBuf>,
    pub receiver: Receiver,
    /// Where in the file it starts.
    pub start: Duration,
    pub phase: Phase,
    /// How the receiver is connected, once it is.
    protocol: Option<Protocol>,
    /// It got as far as playing.
    pub played: bool,
    pub rates: Option<Rates>,
    /// How it goes with a file that the receiver plays by itself.
    pub playback: Option<Playback>,
    seek: Option<Seek>,
    turn: Option<Turn>,
    /// What may be in the way of [`playback`](Session::playback).
    pub limit: Option<Limit>,
    /// The receiver may be asking its viewer whether to allow this.
    asks: bool,
    /// It did at some time.
    asked: bool,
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

/// To pause or to play on, which the receiver has not done yet.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Turn {
    pause: bool,
    /// How often it had not since.
    missed: u32,
}

/// An option that has films sent as a picture, although the receiver could
/// play them by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Limit {
    NoSound,
    /// If the film is larger.
    Resolution,
}

impl Limit {
    pub fn of(settings: &Settings) -> Option<Limit> {
        match settings {
            Settings { sound: false, .. } => Some(Limit::NoSound),
            Settings { size: Some(_), .. } => Some(Limit::Resolution),
            _ => None,
        }
    }
}

/// What to do after an end that the user did not ask for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Remedy {
    TryAgain,
    /// The same, from this place in the file.
    Continue(Duration),
    /// With the method that suits best, instead of the one that was chosen.
    TryAutomatic,
    ChooseFile,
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
            start: Duration::ZERO,
            phase: Phase::Connecting,
            protocol: None,
            played: false,
            rates: None,
            playback: None,
            seek: None,
            turn: None,
            limit: None,
            asks: false,
            asked: false,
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

    /// The picture is on its way, but the receiver does not show it yet: one
    /// that speaks DLNA puts some seconds of it aside first.
    pub fn is_starting(&self) -> bool {
        self.phase == Phase::Playing && self.playback.is_none() && !self.is_shown()
    }

    /// Whether the receiver shows the picture that it was sent.
    fn is_shown(&self) -> bool {
        self.protocol != Some(Protocol::Dlna)
            || self.behind.is_some()
            || self.network.seconds >= BEGINS
    }

    /// The protocol for this, as far as is known before it is connected.
    fn method(&self) -> Option<Protocol> {
        let expected = || self.receiver.method(self.media.kind());
        self.protocol.or_else(expected)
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
            _ if self.is_starting() => {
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
                let notes = behind
                    .into_iter()
                    .chain(silent)
                    .chain(self.missing_controls());
                notes.collect::<Vec<String>>().join("\n")
            }
        }
    }

    /// How to get pause and seek for a film that is sent as a picture.
    fn missing_controls(&self) -> Option<String> {
        // What sends the picture now may be another one.
        let method = self.receiver.method(self.media.kind());
        let could = matches!(method, Some(Protocol::Cast | Protocol::Dlna));
        // Numbers come with a picture only.
        if !could || self.rates.is_none() || !matches!(self.media, Media::Video(_)) {
            return None;
        }
        Some(match self.limit? {
            Limit::NoSound => gettext("Turn on Send Sound to pause and skip"),
            Limit::Resolution => gettext("Set Resolution to Automatic to pause and skip"),
        })
    }

    /// What the receiver does with a file that it plays by itself, or will do
    /// once it has followed.
    pub fn state(&self) -> Option<PlayState> {
        let now = self.playback?.state;
        Some(match self.turn {
            Some(Turn { pause: true, .. }) => PlayState::Paused,
            Some(_) if now == PlayState::Paused => PlayState::Playing,
            _ => now,
        })
    }

    /// Notes that the receiver is told to pause, or to play on if it is
    /// paused; returns whether it is to play.
    pub fn play_or_pause(&mut self) -> bool {
        let pause = self.state() != Some(PlayState::Paused);
        self.turn = Some(Turn { pause, missed: 0 });
        !pause
    }

    /// Where the file is, or will be once the receiver has followed.
    pub fn position(&self) -> Duration {
        if let Some(seek) = &self.seek {
            return seek.to;
        }
        let sent = self.rates.and_then(|rates| rates.position);
        match (self.playback, sent.filter(|_| self.is_shown())) {
            (Some(playback), _) => playback.position,
            (None, Some(sent)) => sent.saturating_sub(self.behind.unwrap_or_default()),
            (None, None) => self.start,
        }
    }

    /// What to count while a picture is sent: how far the file is, or how long
    /// what has no length goes on.
    pub fn clock(&self) -> String {
        match &self.rates {
            Some(rates) if rates.position.is_none() => rates.clock(),
            _ => clock(self.position()),
        }
    }

    /// Where another session goes on with the file; zero for its beginning.
    pub fn place(&self) -> Duration {
        let at = match self.playback {
            // It cannot be started anywhere else then.
            Some(p) if !p.seekable || p.state == PlayState::Ended => Duration::ZERO,
            Some(_) => self.position(),
            None => self.position().max(self.start),
        };
        if at < WORTH {
            return Duration::ZERO;
        }
        at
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
            Msg::Asks => (self.asks, self.asked) = (true, true),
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
            Msg::Playback(now) => match &mut self.playback {
                // The rest is about something else.
                Some(ours) if now.state == PlayState::Taken => ours.state = now.state,
                _ => {
                    self.playback = Some(*now);
                    self.seek.take_if(|seek| !seek.waits(now));
                    self.turn.take_if(|turn| !turn.waits(now));
                }
            },
            Msg::Behind(by) => self.behind = Some(*by),
            Msg::NoSound => self.silent = true,
            Msg::Connected(protocol) => self.protocol = Some(*protocol),
            Msg::Ended(_) => {}
        }
    }

    /// The method the user chose, if it may be the `reason` for the end.
    fn suspect(&self, reason: Reason) -> Option<Protocol> {
        let methods = [
            Reason::NoAnswer,
            Reason::PairingFailed,
            Reason::PinMissing,
            Reason::Blocked,
            Reason::NotPlayable,
            Reason::WifiDirectFailed,
            Reason::ReceiverUnsupported,
        ];
        let used = self.method();
        let choice = self.receiver.choice().filter(|c| Some(*c) == used);
        choice.filter(|_| methods.contains(&reason))
    }

    /// What helps after an end for `reason`, the best first.
    pub fn remedies(&self, reason: Reason) -> Vec<Remedy> {
        let again = match reason {
            Reason::NotPlayable | Reason::FileMissing | Reason::NoVideo => Remedy::ChooseFile,
            _ => match self.place() {
                Duration::ZERO => Remedy::TryAgain,
                place => Remedy::Continue(place),
            },
        };
        let automatic = self.suspect(reason).map(|_| Remedy::TryAutomatic);
        automatic.into_iter().chain([again]).collect()
    }

    /// Why it ended, and what to do about it.
    pub fn explain(&self, reason: Reason) -> (String, String) {
        let title = title(reason, &self.receiver.name);
        let hint = self.hint(reason);
        match self.suspect(reason) {
            Some(chosen) => {
                let method = gettext_with(
                    "You chose {} for it. Automatic may work better.",
                    &chosen.to_string(),
                );
                (title, format!("{hint}\n\n{method}"))
            }
            None => (title, hint),
        }
    }

    fn hint(&self, reason: Reason) -> String {
        match reason {
            Reason::ReceiverLeft => {
                gettext("It was stopped there, or something else is playing on it now.")
            }
            Reason::NoAnswer => gettext("Check that it is switched on and on the same network."),
            Reason::ConnectionLost => gettext("Check your network and that the TV is switched on."),
            Reason::PairingFailed => {
                gettext("After several wrong PINs, wait a few minutes before you try again.")
            }
            Reason::PinMissing | Reason::PairingLost => {
                gettext("Try again, and enter the PIN it shows.")
            }
            Reason::Refused => gettext("Try again, and allow CrabPlay when the TV asks."),
            Reason::Blocked => self.unblock(),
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
            Reason::FileMissing => gettext("It was moved or deleted."),
            Reason::NoVideo => gettext("If it is music, go back and choose Play Music."),
            Reason::Other => {
                gettext("Trying again may help. The details say what happened.")
            }
        }
    }

    /// What lets the receiver connect to this computer.
    fn unblock(&self) -> String {
        let mut steps = Vec::new();
        // Miracast receivers do not tell that nobody did.
        if self.asked {
            steps.push(gettext("Allow CrabPlay on the TV if it asks."));
        }
        // The details say so if it was another port.
        steps.push(gettext(
            "Allow CrabPlay (TCP port 7236) in the firewall of this computer, then try again.",
        ));
        if self.receiver.way(self.media.kind()).need != Some(Need::WifiDirect) {
            steps.push(gettext("Both have to be on the same network."));
        }
        steps.join(" ")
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

impl Turn {
    /// Whether the receiver has still to do it.
    fn waits(&mut self, now: &Playback) -> bool {
        self.missed += 1;
        let done = match now.state {
            PlayState::Playing => !self.pause,
            PlayState::Paused => self.pause,
            state => state != PlayState::Buffering,
        };
        !done && self.missed < PATIENCE
    }
}

fn title(reason: Reason, receiver: &str) -> String {
    match reason {
        Reason::ReceiverLeft => gettext_with("{} Ended the Session", receiver),
        Reason::NoAnswer => gettext_with("{} Does Not Answer", receiver),
        Reason::ConnectionLost => gettext("Connection Lost"),
        Reason::PairingFailed => gettext("Pairing Failed"),
        Reason::PinMissing => gettext("No PIN Was Entered"),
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
    }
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
    fn nothing_is_well_before_the_tv_shows_the_picture() {
        let mut s = session();
        s.update(&Msg::Playing);
        assert!(!s.is_starting(), "it shows it at once");
        // Whatever was expected.
        s.update(&Msg::Connected(Protocol::Dlna));
        assert!(s.is_starting());
        assert!(s.note().contains("until the TV shows"));
        let mut mute = s.clone();
        s.update(&Msg::Behind(secs(3)));
        assert!(!s.is_starting());
        // One that never tells.
        for _ in 0..BEGINS {
            second(&mut mute, 0);
        }
        assert!(!mute.is_starting());
        // Nor when the receiver has the whole file.
        let mut film = Session::new(Media::Video("/films/a.mkv".into()), None, s.receiver);
        film.update(&Msg::Connected(Protocol::Dlna));
        film.update(&Msg::Playing);
        film.update(&at(1));
        assert!(!film.is_starting());
    }

    #[test]
    fn says_how_far_the_picture_is_behind() {
        let mut s = session();
        s.update(&Msg::Connected(Protocol::Dlna));
        s.update(&Msg::Playing);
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
        let mut s = session();
        s.receiver = receiver("TV", &[Protocol::Cast, Protocol::Dlna]);
        let hint = |s: &Session, reason| s.explain(reason).1;
        assert!(!hint(&s, Reason::Blocked).contains("Automatic"));
        assert_eq!(s.remedies(Reason::Blocked), [Remedy::TryAgain]);
        s.receiver.chosen = Some(Protocol::Cast);
        assert!(hint(&s, Reason::Blocked).contains("You chose Google Cast"));
        let both = [Remedy::TryAutomatic, Remedy::TryAgain];
        assert_eq!(s.remedies(Reason::Blocked), both);
        assert!(!hint(&s, Reason::ConnectionLost).contains("Automatic"));
        // It was not used for this.
        s.receiver.screen.protocols = vec![Protocol::Dlna];
        assert!(!hint(&s, Reason::Blocked).contains("Automatic"));
    }

    #[test]
    fn another_file_when_it_is_the_file() {
        for reason in [Reason::NotPlayable, Reason::FileMissing, Reason::NoVideo] {
            assert_eq!(film().remedies(reason), [Remedy::ChooseFile]);
        }
    }

    #[test]
    fn says_what_may_keep_the_receiver_away() {
        let mut s = session();
        let hint = |s: &Session| s.explain(Reason::Blocked).1;
        assert!(!hint(&s).contains("on the TV"));
        assert!(hint(&s).contains("7236"));
        assert!(hint(&s).contains("same network"));
        // It still counts once the connection was tried.
        s.receiver = receiver("TV", &[Protocol::Miracast]);
        s.update(&Msg::Asks);
        s.update(&Msg::Playing);
        assert!(hint(&s).starts_with("Allow CrabPlay on the TV"));
        s.receiver.screen.need = Some(Need::WifiDirect);
        assert!(!hint(&s).contains("same network"));
    }

    /// Before it plays.
    fn film() -> Session {
        let tv = receiver("TV", &[Protocol::Dlna]);
        Session::new(Media::Video("/films/a.mkv".into()), None, tv)
    }

    #[test]
    fn a_film_goes_on_where_it_was_lost() {
        let mut s = film();
        assert_eq!(s.place(), Duration::ZERO);
        s.update(&at(4));
        assert_eq!(s.place(), Duration::ZERO, "that is the beginning");
        s.update(&at(50));
        assert_eq!(s.place(), secs(50));
        let again = s.remedies(Reason::ConnectionLost);
        assert_eq!(again, [Remedy::Continue(secs(50))]);
        // Where something else is now does not matter.
        let mut now = Playback::default();
        now.state = PlayState::Taken;
        s.update(&Msg::Playback(now));
        assert_eq!(s.place(), secs(50));

        let mut next = film();
        next.start = s.place();
        // It fails again before it plays.
        assert_eq!(next.place(), secs(50));
        next.update(&at(52));
        assert_eq!(next.place(), secs(52));
    }

    #[test]
    fn a_film_that_cannot_go_on_begins_anew() {
        let mut s = film();
        s.start = secs(50);
        let mut now = Playback::default();
        now.state = PlayState::Playing;
        now.position = secs(20);
        s.update(&Msg::Playback(now));
        assert_eq!(s.place(), Duration::ZERO);

        s.update(&at(99));
        now.state = PlayState::Ended;
        (now.position, now.seekable) = (secs(100), true);
        s.update(&Msg::Playback(now));
        assert_eq!(s.place(), Duration::ZERO);
    }

    /// The film was sent this far as a picture, in two seconds.
    fn sent(position: Option<Duration>) -> Msg {
        Msg::Rates(Rates {
            elapsed_ms: 2000,
            position,
            ..Rates::default()
        })
    }

    #[test]
    fn a_film_sent_as_a_picture_goes_on_too() {
        let mut s = film();
        s.start = secs(50);
        s.update(&Msg::Connected(Protocol::AirPlay));
        s.update(&Msg::Playing);
        assert_eq!(s.clock(), "0:50");
        s.update(&sent(Some(secs(52))));
        assert_eq!(s.clock(), "0:52");
        s.update(&Msg::Reconnecting);
        // The TV was gone before that was noticed.
        s.update(&sent(Some(secs(51))));
        assert_eq!(s.clock(), "0:51");
        assert_eq!(s.place(), secs(51));
        // Without a length it cannot, and only the time is known.
        s = film();
        s.update(&sent(None));
        assert_eq!(s.clock(), "0:02");
        assert_eq!(s.place(), Duration::ZERO);
    }

    #[test]
    fn what_the_tv_does_not_show_yet_was_not_seen() {
        let mut s = film();
        s.start = secs(50);
        s.update(&Msg::Connected(Protocol::Dlna));
        s.update(&Msg::Playing);
        s.update(&sent(Some(secs(53))));
        assert_eq!(s.clock(), "0:50");
        let mut lost = s.clone();
        lost.update(&Msg::Reconnecting);
        assert_eq!(lost.place(), secs(50));
        s.update(&Msg::Behind(secs(3)));
        s.update(&sent(Some(secs(54))));
        assert_eq!(s.clock(), "0:51");
    }

    #[test]
    fn says_why_a_film_has_no_controls() {
        let mut s = film();
        s.update(&Msg::Playing);
        s.update(&Msg::Behind(secs(3)));
        second(&mut s, 0);
        assert_eq!(s.note(), "");
        let mut settings = Settings {
            size: Some((1280, 720)),
            ..Settings::default()
        };
        s.limit = Limit::of(&settings);
        assert!(s.note().contains("Resolution"));
        // That alone would not help.
        settings.sound = false;
        s.limit = Limit::of(&settings);
        assert!(s.note().contains("Send Sound"));
        // Nor would this.
        s.receiver = receiver("TV", &[Protocol::AirPlay]);
        assert_eq!(s.note(), "");
        assert_eq!(Limit::of(&Settings::default()), None);
    }

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    /// The receiver is at `position` of a film of 100 s.
    fn at(position: u64) -> Msg {
        let mut now = Playback::default();
        now.state = PlayState::Playing;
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
    fn pause_shows_before_the_receiver_does_it() {
        let mut s = session();
        assert_eq!(s.state(), None);
        s.update(&at(20));
        assert!(!s.play_or_pause());
        s.update(&at(21));
        assert_eq!(s.state(), Some(PlayState::Paused));
        // Pressed twice, it plays on.
        assert!(s.play_or_pause());
        assert_eq!(s.state(), Some(PlayState::Playing));
        s.play_or_pause();
        let mut paused = Playback::default();
        paused.state = PlayState::Paused;
        s.update(&Msg::Playback(paused));
        // Somebody let it play on at the TV.
        s.update(&at(22));
        assert_eq!(s.state(), Some(PlayState::Playing));
        // The receiver does not do it.
        s.play_or_pause();
        for position in 23..32 {
            s.update(&at(position));
            assert_eq!(s.state(), Some(PlayState::Paused));
        }
        s.update(&at(32));
        assert_eq!(s.state(), Some(PlayState::Playing));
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
