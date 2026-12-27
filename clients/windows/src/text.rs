//! What the app says, in the language of the user. A translation is a file
//! like [`english`] with [`Texts`] of its own, and a line in [`LANGUAGES`].

mod english;

use std::sync::OnceLock;

pub use english::ENGLISH;

/// A language the app speaks.
#[derive(Debug, Clone, Copy)]
pub struct Language {
    /// As Windows calls it, without the region: `en`.
    pub tag: &'static str,
    pub right_to_left: bool,
    pub texts: &'static Texts,
}

/// The first one is for those who speak none of them.
const LANGUAGES: &[Language] = &[Language {
    tag: "en",
    right_to_left: false,
    texts: &ENGLISH,
}];

impl Language {
    /// The best one for who prefers these (`de-AT`), most wanted first.
    pub fn of(preferred: &[String]) -> Language {
        let speak = |wanted: &String| {
            let language = wanted.split('-').next().unwrap_or_default();
            LANGUAGES
                .iter()
                .find(|l| l.tag.eq_ignore_ascii_case(language))
        };
        *preferred.iter().find_map(speak).unwrap_or(&LANGUAGES[0])
    }
}

struct Locale {
    language: Language,
    /// Between a number and its fraction.
    decimal: String,
}

static LOCALE: OnceLock<Locale> = OnceLock::new();

/// Sets the language, once, before anything is shown.
pub fn set(language: Language, decimal: String) {
    let _ = LOCALE.set(Locale { language, decimal });
}

/// The texts to show.
pub fn t() -> &'static Texts {
    LOCALE.get().map_or(&ENGLISH, |l| l.language.texts)
}

pub fn right_to_left() -> bool {
    LOCALE.get().is_some_and(|l| l.language.right_to_left)
}

/// `text` with `value` for its `{}`.
pub fn with(text: &str, value: &str) -> String {
    text.replacen("{}", value, 1)
}

/// `value` with one decimal place, as the user writes numbers.
pub fn decimal(value: f64) -> String {
    let text = format!("{value:.1}");
    match LOCALE.get() {
        Some(l) => text.replace('.', &l.decimal),
        None => text,
    }
}

macro_rules! texts {
    ($($(#[$about:meta])* $name:ident)*) => {
        /// `{}` in them stands for a name or a number.
        #[derive(Debug)]
        pub struct Texts {
            $($(#[$about])* pub $name: &'static str,)*
        }

        #[cfg(test)]
        impl Texts {
            fn all(&self) -> Vec<(&'static str, &'static str)> {
                vec![$((stringify!($name), self.$name)),*]
            }
        }
    };
}

texts! {
    // Where to play.
    play_on
    /// The same for a file over the window. `{}`: the name of a receiver.
    drop_here
    /// The heading while none is chosen.
    choose_where
    receivers
    searching
    nothing_found
    /// The same when there are only those the user added.
    nothing_else_found
    still_looking
    tip_receiver
    tip_network
    tip_vpn
    cannot_search
    needs_pin
    /// Only to share the screen.
    screen_needs_pin
    needs_password
    music_only
    /// It takes the screen, but shows it seconds later.
    screen_behind
    /// `{}`: a protocol the user chose.
    using
    not_there_now
    remove
    /// `{}`: the name of a receiver.
    remove_named

    // How to reach a receiver.
    /// `{}`: the name of a receiver.
    how_to_connect
    more_options
    automatic_best
    automatic_about
    airplay_about
    cast_about
    miracast_about
    dlna_about
    /// For every method of a speaker.
    speaker_about

    // Windows' own wireless displays.
    nearby
    nearby_about
    nearby_failed

    // What to play. `{}`: the name of a receiver.
    music_only_why
    password_why
    away_why
    choose_tv
    share_screen
    play_video
    play_music
    videos
    music
    all_files

    // ffmpeg.
    ffmpeg_needed
    ffmpeg_why
    ffmpeg_install
    ffmpeg_installing
    ffmpeg_wait
    ffmpeg_failed
    ffmpeg_by_hand
    ffmpeg_download

    // What to share.
    what_to_share
    screens
    windows
    entire_screen
    /// `{}`: a number.
    screen_number
    sound_stays_here
    share
    /// `{}`: the name of a receiver.
    share_to

    // While it plays. `{}`: the name of a receiver.
    connecting
    waiting
    /// After a while when it has to connect to this computer.
    waiting_reach
    waiting_long
    /// The receiver may be asking whether to allow this.
    allow
    allow_long
    playing
    paused
    loading
    sharing
    reconnecting
    stopping
    smooth
    slow
    lowered
    connection_lost
    /// `{}`: a number, from 2.
    behind
    behind_one
    /// The receiver does not show the picture yet.
    starting
    /// Below that: it connects to this computer now.
    starting_allow
    position
    pause
    play
    /// With the number of seconds in [`SKIP`](crate::player::SKIP).
    skip_back
    skip_forward
    /// `{}`: a time, like `12:34`, and the one of the end.
    of_length
    video
    screen
    cancel
    stop
    details
    hide_details
    frame_rate
    /// `{}`: a number.
    fps
    data_rate
    /// `{}`: a number.
    mbps
    dropped

    // The PIN. `{}`: the name of a receiver.
    pin_title
    pin_shown
    pin_wrong
    pin_field
    pair

    // An address.
    connect_by_address
    address_where
    address_field
    add

    // Why it is over. `{}`: the name of a receiver.
    try_again
    start_again
    /// The same for a file that broke off; `{}`: a time, like `12:34`.
    continue_at
    dismiss
    copy
    firewall_settings
    /// Added when a method fails that the user chose; `{}`: a protocol.
    you_chose
    /// Buttons: with the best method instead of that one; with another file.
    try_automatic
    another_file
    receiver_left
    receiver_left_hint
    no_answer
    no_answer_hint
    connection_over
    connection_over_hint
    pairing_failed
    pairing_failed_hint
    pairing_lost
    pairing_lost_hint
    pin_late
    pin_late_hint
    refused
    refused_hint
    blocked
    blocked_hint
    taken
    taken_hint
    not_playable
    not_playable_hint
    direct_failed
    direct_failed_hint
    receiver_cannot
    receiver_cannot_hint
    computer_cannot
    computer_cannot_hint
    no_capture
    no_capture_hint
    capture_lost
    capture_lost_hint
    file_missing
    file_missing_hint
    no_video
    no_video_hint
    other
    other_hint

    // Settings.
    settings
    picture
    automatic
    resolution
    resolution_about
    frame_rate_about
    delay
    delay_about
    delay_short
    delay_long
    delay_very_long
    graphics_card
    graphics_card_about
    sound
    send_sound
    send_sound_about
    about
    website
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translations_say_everything() {
        for language in LANGUAGES {
            for ((name, text), (_, english)) in language.texts.all().iter().zip(ENGLISH.all()) {
                let gaps = |s: &str| s.matches("{}").count();
                assert!(!text.trim().is_empty(), "{} {name}", language.tag);
                assert_eq!(gaps(text), gaps(english), "{} {name}", language.tag);
            }
        }
    }

    #[test]
    fn unknown_languages_get_english() {
        let of = |tags: &[&str]| {
            let tags: Vec<String> = tags.iter().map(|t| t.to_string()).collect();
            Language::of(&tags).tag
        };
        assert_eq!(of(&["tlh", "en-GB"]), "en");
        assert_eq!(of(&["tlh"]), "en");
        assert_eq!(of(&[]), "en");
    }

    #[test]
    fn fills_in() {
        // A name with a gap of its own.
        assert_eq!(with(ENGLISH.playing, "{} TV"), "Playing on {} TV");
        assert_eq!(decimal(8.14), "8.1");
    }
}
