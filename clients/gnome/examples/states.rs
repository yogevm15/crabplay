//! Draws every state of the window into PNG files, without a network:
//!
//! ```sh
//! cargo run -p crabplay-gnome --example states -- <directory> [part of a name]
//! ```
//!
//! Light and dark, large text and narrow windows are among them. It needs a
//! display; `xvfb-run dbus-run-session` gives it one.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use crabplay_client::{Failure, Msg, Rates, Reason};
use crabplay_core::{Kind, Need, PlayState, Playback, Protocol};
use crabplay_gnome::model::{
    self, Answer, Home, Limit, Media, Nearby, Phase, Receiver, Session, Way,
};
use crabplay_gnome::settings::{Added, Settings};
use crabplay_gnome::ui::{self, dialogs, Window, ACTIONS};
use gtk::{gdk, gio, glib, gsk};

/// A picture: its name, what the window shows, and what is opened over it.
type Shot = (
    &'static str,
    Home,
    Option<Session>,
    Option<fn(&Window)>,
    Look,
);

#[derive(Clone, Copy)]
struct Look {
    size: (i32, i32),
    dark: bool,
    /// The size of text, in percent.
    text: i32,
    rtl: bool,
}

const NORMAL: Look = Look {
    size: (460, 580),
    dark: false,
    text: 100,
    rtl: false,
};
const DARK: Look = Look {
    dark: true,
    ..NORMAL
};
const NARROW: Look = Look {
    size: (360, 580),
    ..NORMAL
};
const WIDE: Look = Look {
    size: (1100, 700),
    ..NORMAL
};
/// The least the window can be.
const SMALLEST: Look = Look {
    size: (360, 294),
    ..NORMAL
};
const LARGE_TEXT: Look = Look {
    size: (460, 720),
    text: 150,
    ..NORMAL
};
const RTL: Look = Look {
    rtl: true,
    ..NORMAL
};

fn main() -> glib::ExitCode {
    let mut args = std::env::args().skip(1);
    let directory = PathBuf::from(args.next().expect("a directory for the pictures"));
    let part = args.next().unwrap_or_default();
    std::fs::create_dir_all(&directory).expect("create the directory");

    let application = adw::Application::builder()
        .application_id("io.github.crabplay.Gnome.States")
        .build();
    application.connect_activate(move |application| {
        let display = gdk::Display::default().expect("a display");
        gtk::IconTheme::for_display(&display)
            .add_search_path(concat!(env!("CARGO_MANIFEST_DIR"), "/data/icons"));
        // No shadow or frame around the pictures.
        let provider = gtk::CssProvider::new();
        provider
            .load_from_string("window { margin: 0; padding: 0; border: none; box-shadow: none; }");
        let priority = gtk::STYLE_PROVIDER_PRIORITY_USER;
        gtk::style_context_add_provider_for_display(&display, &provider, priority);
        let (application, directory, part) = (application.clone(), directory.clone(), part.clone());
        let running = application.hold();
        glib::spawn_future_local(async move {
            let _running = running;
            for shot in shots().iter().filter(|s| s.0.contains(&part)) {
                draw(&application, shot, &directory).await;
            }
        });
    });
    application.run_with_args::<&str>(&[])
}

async fn draw(application: &adw::Application, shot: &Shot, directory: &Path) {
    let (name, home, session, open, look) = shot;
    let scheme = if look.dark {
        adw::ColorScheme::ForceDark
    } else {
        adw::ColorScheme::ForceLight
    };
    adw::StyleManager::default().set_color_scheme(scheme);
    let settings = gtk::Settings::default().expect("settings");
    settings.set_gtk_xft_dpi(96 * 1024 * look.text / 100);
    gtk::Widget::set_default_direction(if look.rtl {
        gtk::TextDirection::Rtl
    } else {
        gtk::TextDirection::Ltr
    });

    let ui = Window::new(application);
    allow_actions(&ui.window, home);
    let stopping = session.as_ref().is_some_and(|s| s.phase == Phase::Stopping);
    let stop = ui
        .window
        .lookup_action("stop")
        .and_downcast::<gio::SimpleAction>();
    if let (true, Some(stop)) = (stopping, stop) {
        stop.set_enabled(false);
    }
    ui.window.set_default_size(look.size.0, look.size.1);
    ui.show(home, None);
    ui.window.present();
    wait(400).await;
    if session.is_some() {
        ui.show(home, session.as_ref());
    }
    if let Some(open) = open {
        open(&ui);
    }
    wait(1200).await;
    save(&ui.window, &directory.join(format!("{name}.png")));
    println!("{name}");
    ui.window.destroy();
}

/// Buttons are only enabled with an action behind them.
fn allow_actions(window: &adw::ApplicationWindow, home: &Home) {
    for (name, _) in ACTIONS {
        let name = name.trim_start_matches("win.");
        if window.lookup_action(name).is_none() {
            let action = gio::SimpleAction::new(name, None);
            action.set_enabled(match name {
                "share-screen" => home.can_play(Kind::Screen),
                "play-video" => home.can_play(Kind::Video),
                "play-music" => home.can_play(Kind::Audio),
                "play-file" => home.file.as_ref().is_some_and(|f| home.can_play(f.kind())),
                _ => true,
            });
            window.add_action(&action);
        }
    }
    let text = Some(glib::VariantTy::STRING);
    let selected = home.chosen.as_ref().map(Receiver::id).unwrap_or_default();
    window.add_action(&gio::SimpleAction::new_stateful(
        "receiver",
        text,
        &selected.to_variant(),
    ));
    window.add_action(&gio::SimpleAction::new("remove-address", text));
    window.add_action(&gio::SimpleAction::new("choose-method", text));
    let seconds = Some(glib::VariantTy::DOUBLE);
    window.add_action(&gio::SimpleAction::new("seek", seconds));
    let nearby = home.nearby.is_some_and(|n| n != Nearby::Off);
    window.add_action(&gio::SimpleAction::new_stateful(
        "look-nearby",
        None,
        &nearby.to_variant(),
    ));
}

async fn wait(ms: u64) {
    glib::timeout_future(Duration::from_millis(ms)).await;
}

fn save(window: &adw::ApplicationWindow, file: &Path) {
    let paintable = gtk::WidgetPaintable::new(Some(window));
    let (width, height) = (window.width(), window.height());
    let snapshot = gtk::Snapshot::new();
    paintable.snapshot(&snapshot, width.into(), height.into());
    let node = snapshot.to_node().expect("something to draw");
    let renderer: gsk::Renderer = window.renderer().expect("a renderer");
    renderer
        .render_texture(node, None)
        .save_to_png(file)
        .expect("save the picture");
}

fn shots() -> Vec<Shot> {
    let mut shots: Vec<Shot> = Vec::new();
    let mut add = |name, home: &Home, session: Option<Session>, open, look| {
        shots.push((name, home.clone(), session, open, look));
    };

    let searching = Home::default();
    add("home-searching", &searching, None, None, NORMAL);
    add("home-searching-dark", &searching, None, None, DARK);
    let nothing = Home {
        help: true,
        ..Home::default()
    };
    add("home-nothing-found", &nothing, None, None, NORMAL);
    add("home-nothing-found-narrow", &nothing, None, None, NARROW);
    let nothing_nearby = Home {
        nearby: Some(Nearby::Off),
        ..nothing.clone()
    };
    add(
        "home-nothing-found-nearby",
        &nothing_nearby,
        None,
        None,
        NORMAL,
    );
    for (name, state, look) in [
        ("home-nothing-found-looking-nearby", Nearby::On, NORMAL),
        ("home-nothing-found-no-wifi", Nearby::NoWifi, NORMAL),
        ("home-nothing-found-no-wifi-dark", Nearby::NoWifi, DARK),
    ] {
        let looking = Home {
            nearby: Some(state),
            ..nothing.clone()
        };
        add(name, &looking, None, None, look);
    }
    add(
        "home-nothing-found-large-text",
        &nothing,
        None,
        None,
        LARGE_TEXT,
    );

    let one = home(&[("Living Room", false)], Some("Living Room"));
    add("home-one", &one, None, None, NORMAL);
    add("home-one-dark", &one, None, None, DARK);
    add("home-one-narrow", &one, None, None, NARROW);
    add("home-one-wide", &one, None, None, WIDE);
    let several = home(
        &[
            ("Bedroom", true),
            ("Living Room", false),
            ("Meeting Room 2 (Second Floor, Next to the Kitchen)", false),
            ("Office", true),
        ],
        Some("Living Room"),
    );
    add("home-several", &several, None, None, NORMAL);
    add("home-several-dark", &several, None, None, DARK);
    add("home-several-narrow", &several, None, None, NARROW);
    add("home-several-large-text", &several, None, None, LARGE_TEXT);
    add("home-several-rtl", &several, None, None, RTL);
    let unselected = Home {
        chosen: None,
        ..several.clone()
    };
    // One of every kind, with the methods and the hints that they have.
    let mut mixed = home(&[], None);
    mixed.receivers = vec![
        needs(tv("Bedroom", &[Protocol::AirPlay]), Need::Pin),
        speaker("Kitchen"),
        tv("Living Room", &[Protocol::AirPlay, Protocol::Dlna]),
        Receiver {
            chosen: Some(Protocol::Cast),
            ..tv("Office", &[Protocol::Cast, Protocol::Miracast])
        },
        tv("Old TV", &[Protocol::Dlna]),
    ];
    mixed.nearby = Some(Nearby::Off);
    let choose = |i: usize| Home {
        chosen: Some(mixed.receivers[i].clone()),
        ..mixed.clone()
    };
    let tall = |look| Look {
        size: (460, 760),
        ..look
    };
    add("home-mixed", &choose(2), None, None, tall(NORMAL));
    add("home-mixed-dark", &choose(2), None, None, tall(DARK));
    add("home-mixed-narrow", &choose(2), None, None, NARROW);
    add("home-mixed-wide", &choose(2), None, None, WIDE);
    add("home-mixed-large-text", &choose(2), None, None, LARGE_TEXT);
    add("home-mixed-rtl", &choose(2), None, None, tall(RTL));
    add("home-speaker", &choose(1), None, None, NORMAL);
    add("home-speaker-dark", &choose(1), None, None, DARK);
    add("home-speaker-narrow", &choose(1), None, None, NARROW);
    add("home-speaker-smallest", &choose(1), None, None, SMALLEST);
    let film_for_speaker = Home {
        file: Some(movie()),
        ..choose(1)
    };
    add("home-speaker-film", &film_for_speaker, None, None, NORMAL);
    let mut nearby = one.clone();
    nearby.help = true;
    nearby.nearby = Some(Nearby::On);
    add("home-looking-nearby", &nearby, None, None, NORMAL);
    add("home-looking-nearby-dark", &nearby, None, None, DARK);
    let no_wifi = Home {
        nearby: Some(Nearby::NoWifi),
        ..nearby.clone()
    };
    add("home-no-wifi", &no_wifi, None, None, NORMAL);
    nearby.receivers.push(needs(
        tv("Meeting Room TV", &[Protocol::Miracast]),
        Need::WifiDirect,
    ));
    add("home-nearby", &nearby, None, None, NORMAL);
    add("home-nearby-dark", &nearby, None, None, DARK);
    let mut away = several.clone();
    away.update(home(&[("Bedroom", true)], None).receivers);
    add("home-away", &away, None, None, NORMAL);
    add(
        "home-several-none-selected",
        &unselected,
        None,
        None,
        NORMAL,
    );
    let on_demand = |name: Option<&str>| Added {
        address: "192.168.1.20".into(),
        name: name.map(str::to_owned),
    };
    let mut added = one.clone();
    added.help = true;
    let known = [on_demand(Some("Living Room"))];
    added.receivers = model::receivers(&[], &known, &HashMap::new());
    added.chosen = added.receivers.first().cloned();
    add("home-added-address", &added, None, None, NORMAL);
    let mut unnamed = one.clone();
    let mut nobody = Answer::default();
    nobody.update(None);
    let answers = HashMap::from([("192.168.1.20".to_owned(), nobody)]);
    let silent = model::receivers(&[], &[on_demand(None)], &answers);
    unnamed.receivers.extend(silent);
    add("home-added-address-away", &unnamed, None, None, NORMAL);
    let settled = Home {
        help: true,
        ..several.clone()
    };
    add("home-several-help", &settled, None, None, NORMAL);
    add("home-one-smallest", &one, None, None, SMALLEST);
    add("home-several-smallest", &settled, None, None, SMALLEST);
    let small_large = Look {
        text: 150,
        ..SMALLEST
    };
    add(
        "home-several-smallest-large-text",
        &settled,
        None,
        None,
        small_large,
    );
    add(
        "home-nothing-found-smallest",
        &nothing,
        None,
        None,
        SMALLEST,
    );
    let many: Vec<String> = (1..=14).map(|n| format!("Classroom {n}")).collect();
    let many: Vec<_> = many.iter().map(|n| (n.as_str(), false)).collect();
    let many = home(&many, Some("Classroom 2"));
    add("home-many", &many, None, None, NORMAL);
    let long = "/films/Some.Very.Long.Show.Name.S01E02.The.One.With.the.Long.Title.1080p.mkv";
    let file = Home {
        file: Some(Media::Video(long.into())),
        ..several.clone()
    };
    add("home-file", &file, None, None, NORMAL);
    let early_file = Home {
        file: Some(movie()),
        ..Home::default()
    };
    add("home-file-searching", &early_file, None, None, NORMAL);
    let hint: Option<fn(&Window)> = Some(|ui| ui.drop_hint.set_reveal_child(true));
    add("home-drop", &one, None, hint, NORMAL);
    add("home-drop-none-selected", &unselected, None, hint, NORMAL);

    let session = |media, msgs: &[Msg]| {
        let mut session = Session::new(media, None, living_room());
        msgs.iter().for_each(|m| session.update(m));
        Some(session)
    };
    let good = || {
        Msg::Rates(Rates {
            elapsed_ms: 754_000,
            fps: 59.8,
            mbit_per_s: 11.6,
            dropped: 0,
            lowered: false,
            position: None,
        })
    };
    let bad = |lowered| {
        Msg::Rates(Rates {
            elapsed_ms: 3_754_000,
            fps: 31.2,
            mbit_per_s: 3.4,
            dropped: 27,
            lowered,
            position: None,
        })
    };
    // What the file manager has for a video, or an album.
    let pictured = |media, name: &str, size: (i32, i32)| {
        let mut session = session(media, &[Msg::Playing, good()]);
        if let Some(s) = &mut session {
            s.artwork = Some(picture(name, size));
        }
        session
    };
    let connecting = session(Media::Screen, &[]);
    add(
        "session-connecting-screen",
        &one,
        connecting.clone(),
        None,
        NORMAL,
    );
    add(
        "session-connecting-screen-dark",
        &one,
        connecting,
        None,
        DARK,
    );
    add(
        "session-connecting-video",
        &one,
        session(movie(), &[]),
        None,
        NORMAL,
    );
    let asking = session(movie(), &[Msg::Asks]);
    add("session-asks", &one, asking.clone(), None, NORMAL);
    add("session-asks-dark", &one, asking.clone(), None, DARK);
    add("session-asks-large-text", &one, asking, None, LARGE_TEXT);
    let playing = session(movie(), &[Msg::Playing, good()]);
    let details: Option<fn(&Window)> = Some(|ui| expand(ui.window.upcast_ref()));
    add("session-playing-video", &one, playing.clone(), None, NORMAL);
    add("session-playing-dark", &one, playing.clone(), None, DARK);
    add(
        "session-playing-details",
        &one,
        playing.clone(),
        details,
        NORMAL,
    );
    add(
        "session-playing-details-dark",
        &one,
        playing.clone(),
        details,
        DARK,
    );
    add("session-playing-wide", &one, playing.clone(), None, WIDE);
    add(
        "session-playing-narrow",
        &one,
        playing.clone(),
        None,
        NARROW,
    );
    add(
        "session-playing-large-text",
        &one,
        playing,
        details,
        LARGE_TEXT,
    );
    let video = pictured(movie(), "video", (256, 144));
    add(
        "session-playing-thumbnail",
        &one,
        video.clone(),
        None,
        NORMAL,
    );
    add("session-playing-thumbnail-dark", &one, video, details, DARK);
    // Files that the receiver plays by itself.
    let there = |state, seekable, length| {
        let mut now = Playback::default();
        now.state = state;
        now.position = Duration::from_secs(1934);
        now.duration = length;
        now.seekable = seekable;
        [Msg::Playing, Msg::Playback(now)]
    };
    let film = Some(Duration::from_secs(5796));
    let player = session(movie(), &there(PlayState::Playing, true, film));
    add("player", &one, player.clone(), None, NORMAL);
    add("player-dark", &one, player.clone(), None, DARK);
    add("player-narrow", &one, player.clone(), None, NARROW);
    add("player-wide", &one, player.clone(), None, WIDE);
    add("player-smallest", &one, player.clone(), None, SMALLEST);
    add("player-large-text", &one, player.clone(), None, LARGE_TEXT);
    add("player-rtl", &one, player, None, RTL);
    let paused = session(movie(), &there(PlayState::Paused, true, film));
    add("player-paused", &one, paused.clone(), None, NORMAL);
    add("player-paused-dark", &one, paused, None, DARK);
    let loading = session(movie(), &there(PlayState::Buffering, true, film));
    add("player-loading", &one, loading, None, NORMAL);
    let unmovable = session(movie(), &there(PlayState::Playing, false, film));
    add("player-not-seekable", &one, unmovable.clone(), None, NORMAL);
    add("player-not-seekable-dark", &one, unmovable, None, DARK);
    let endless = session(movie(), &there(PlayState::Playing, false, None));
    add("player-without-length", &one, endless, None, NORMAL);
    let mut pictured_film = session(movie(), &there(PlayState::Playing, true, film));
    if let Some(s) = &mut pictured_film {
        s.artwork = Some(picture("video", (256, 144)));
    }
    add(
        "player-thumbnail",
        &one,
        pictured_film.clone(),
        None,
        NORMAL,
    );
    add("player-thumbnail-dark", &one, pictured_film, None, DARK);
    let music = || Media::Music("/music/Nina & Friends - Blue <Live>.flac".into());
    add(
        "session-playing-music",
        &one,
        session(music(), &[Msg::Playing, good()]),
        None,
        NORMAL,
    );
    let cover = pictured(music(), "cover", (256, 256));
    add("session-playing-cover", &one, cover, None, NORMAL);
    add(
        "session-playing-smallest",
        &one,
        session(movie(), &[Msg::Playing, good()]),
        None,
        SMALLEST,
    );
    let mut song = session(
        music(),
        &there(PlayState::Playing, true, Some(Duration::from_secs(2100))),
    );
    if let Some(s) = &mut song {
        s.artwork = Some(picture("cover", (256, 256)));
        s.receiver = speaker("Kitchen");
    }
    add("player-music", &one, song, None, NORMAL);
    let behind = |by| Msg::Behind(Duration::from_millis(by));
    let late = session(Media::Screen, &[Msg::Playing, behind(3200), good()]);
    let first = Msg::Rates(Rates {
        elapsed_ms: 2_000,
        ..Rates::default()
    });
    let dlna = || Msg::Connected(Protocol::Dlna);
    let soon = session(Media::Screen, &[dlna(), Msg::Playing, first]);
    add("session-behind-soon", &one, soon.clone(), None, NORMAL);
    add("session-behind-soon-dark", &one, soon, None, DARK);
    add("session-behind", &one, late.clone(), None, NORMAL);
    add("session-behind-dark", &one, late, None, DARK);
    for (name, limit) in [
        ("session-playing-limited", Limit::Resolution),
        ("session-playing-limited-by-sound", Limit::NoSound),
    ] {
        let mut limited = session(movie(), &[Msg::Playing, behind(3200), good()]);
        if let Some(s) = &mut limited {
            s.receiver = tv("Living Room", &[Protocol::Dlna]);
            s.limit = Some(limit);
        }
        add(name, &one, limited, None, NORMAL);
    }
    let silent = session(Media::Screen, &[Msg::Playing, Msg::NoSound, good()]);
    add("session-playing-screen-silent", &one, silent, None, NORMAL);
    let slow = [Msg::Playing, bad(true)];
    let slow = session(Media::Screen, &slow);
    add("session-slow", &one, slow.clone(), None, NORMAL);
    add("session-slow-dark", &one, slow.clone(), details, DARK);
    let lossy: Vec<Msg> = std::iter::once(Msg::Playing)
        .chain((0..6).map(|_| bad(false)))
        .collect();
    add(
        "session-slow-video",
        &one,
        session(movie(), &lossy),
        None,
        NORMAL,
    );
    let lost = session(Media::Screen, &[Msg::Playing, good(), Msg::Reconnecting]);
    add("session-reconnecting", &one, lost, None, NORMAL);
    // A film that goes on where it broke off, sent as a picture.
    let goes_on = |msgs: &[Msg]| {
        let mut session = session(movie(), msgs);
        if let Some(s) = &mut session {
            s.start = Duration::from_secs(1934);
        }
        session
    };
    let sent = |seconds: u64| {
        Msg::Rates(Rates {
            elapsed_ms: seconds * 1000,
            fps: 24.0,
            mbit_per_s: 6.4,
            position: Some(Duration::from_secs(1934 + seconds)),
            ..Rates::default()
        })
    };
    let begins = goes_on(&[dlna(), Msg::Playing, sent(2)]);
    add("session-goes-on-soon", &one, begins, None, NORMAL);
    let further = goes_on(&[Msg::Playing, sent(63)]);
    add("session-goes-on", &one, further.clone(), None, NORMAL);
    add("session-goes-on-dark", &one, further.clone(), None, DARK);
    add(
        "session-goes-on-narrow",
        &one,
        further.clone(),
        None,
        NARROW,
    );
    add(
        "session-goes-on-large-text",
        &one,
        further.clone(),
        None,
        LARGE_TEXT,
    );
    let phase = |mut session: Option<Session>, phase: Phase| {
        if let Some(s) = &mut session {
            s.phase = phase;
        }
        session
    };
    let stopping = phase(slow, Phase::Stopping);
    add("session-stopping", &one, stopping, None, NORMAL);
    let cancelling = phase(session(movie(), &[]), Phase::Stopping);
    add("session-cancelling", &one, cancelling, None, NORMAL);
    let pairing = phase(session(movie(), &[]), Phase::Pairing { slow: true });
    add("session-pairing-slowly", &one, pairing, None, NORMAL);
    let pairing = phase(session(Media::Screen, &[]), Phase::Pairing { slow: true });
    add("session-pairing-slowly-screen", &one, pairing, None, NARROW);

    let end = |session, reason, detail: &str| {
        let failure = Failure {
            reason,
            title: String::new(),
            hint: String::new(),
            detail: detail.into(),
        };
        phase(session, Phase::Over(failure))
    };
    let over = |reason, detail| end(session(movie(), &[]), reason, detail);
    let failed = over(
        Reason::NoAnswer,
        "connect to 192.168.1.20:7000: No route to host (os error 113)",
    );
    add("session-failed", &one, failed.clone(), None, NORMAL);
    add("session-failed-dark", &one, failed.clone(), None, DARK);
    add(
        "session-failed-details",
        &one,
        failed.clone(),
        details,
        NORMAL,
    );
    add("session-failed-narrow", &one, failed.clone(), None, NARROW);
    add(
        "session-failed-large-text",
        &one,
        failed,
        details,
        LARGE_TEXT,
    );
    for (name, reason) in [
        ("session-refused", Reason::Refused),
        ("session-blocked", Reason::Blocked),
        ("session-taken", Reason::Taken),
        ("session-not-playable", Reason::NotPlayable),
        ("session-wifi-direct-failed", Reason::WifiDirectFailed),
    ] {
        let failed = over(reason, "the technical side of it");
        add(name, &one, failed, None, NORMAL);
    }
    let mut method = over(Reason::Blocked, "the technical side of it");
    if let Some(s) = &mut method {
        s.receiver = tv("Living Room", &[Protocol::Cast, Protocol::Dlna]);
        s.receiver.chosen = Some(Protocol::Cast);
    }
    add("session-blocked-method", &one, method.clone(), None, NORMAL);
    add(
        "session-blocked-method-dark",
        &one,
        method.clone(),
        None,
        DARK,
    );
    add(
        "session-blocked-method-narrow",
        &one,
        method.clone(),
        None,
        NARROW,
    );
    add(
        "session-blocked-method-large-text",
        &one,
        method.clone(),
        None,
        LARGE_TEXT,
    );
    add(
        "session-blocked-method-smallest",
        &one,
        method,
        None,
        SMALLEST,
    );
    let mut nearby_tv = session(Media::Screen, &[Msg::Asks]);
    if let Some(s) = &mut nearby_tv {
        s.receiver = needs(tv("Living Room", &[Protocol::Miracast]), Need::WifiDirect);
    }
    let nearby_tv = end(nearby_tv, Reason::Blocked, "the technical side of it");
    add("session-blocked-nearby", &one, nearby_tv, None, NORMAL);
    let half_way = session(movie(), &there(PlayState::Playing, true, film));
    let lost = end(half_way.clone(), Reason::ConnectionLost, "timed out");
    add("session-lost-half-way", &one, lost.clone(), None, NORMAL);
    add("session-lost-half-way-dark", &one, lost, None, DARK);
    let lost = end(further, Reason::ConnectionLost, "timed out");
    add("session-lost-picture", &one, lost, None, NORMAL);
    let left = end(half_way, Reason::ReceiverLeft, "");
    add("session-ended-half-way", &one, left, None, NORMAL);
    let left = over(Reason::ReceiverLeft, "");
    add("session-ended-by-receiver", &one, left, None, NORMAL);
    let no_capture = over(Reason::NoCapture, "no ScreenCast portal");
    add("session-no-capture", &one, no_capture, None, NORMAL);

    let connecting = || session(Media::Screen, &[]);
    let pin: Option<fn(&Window)> =
        Some(|ui| dialogs::pin("Living Room", false, drop).present(Some(&ui.window)));
    add("dialog-pin", &one, connecting(), pin, NORMAL);
    let again: Option<fn(&Window)> =
        Some(|ui| dialogs::pin("Living Room", true, drop).present(Some(&ui.window)));
    add("dialog-pin-again", &one, connecting(), again, NORMAL);
    let typed: Option<fn(&Window)> = Some(|ui| {
        let dialog = dialogs::pin("Living Room", false, drop);
        if let Some(entry) = dialog.extra_child().and_downcast::<gtk::Entry>() {
            entry.set_text("482915");
        }
        dialog.present(Some(&ui.window));
    });
    add("dialog-pin-typed-dark", &one, connecting(), typed, DARK);
    add(
        "dialog-pin-narrow-large-text",
        &one,
        connecting(),
        typed,
        Look {
            size: (360, 640),
            ..LARGE_TEXT
        },
    );
    let address: Option<fn(&Window)> = Some(|ui| dialogs::address(drop).present(Some(&ui.window)));
    add("dialog-address", &nothing, None, address, NORMAL);
    let method: Option<fn(&Window)> = Some(|ui| {
        use Protocol::*;
        let tv = tv("Living Room", &[AirPlay, Cast, Miracast, Dlna]);
        dialogs::method(&tv, |_| {}).present(Some(&ui.window));
    });
    add("dialog-method", &one, None, method, tall(NORMAL));
    add("dialog-method-dark", &one, None, method, tall(DARK));
    add("dialog-method-narrow", &one, None, method, NARROW);
    add("dialog-method-large-text", &one, None, method, LARGE_TEXT);
    let chosen: Option<fn(&Window)> = Some(|ui| show_methods(ui, Protocol::Dlna));
    add("dialog-method-chosen", &one, None, chosen, NORMAL);
    let gone: Option<fn(&Window)> = Some(|ui| show_methods(ui, Protocol::Miracast));
    add("dialog-method-gone", &one, None, gone, NORMAL);
    let options: Option<fn(&Window)> = Some(|ui| {
        let settings = Rc::new(RefCell::new(Settings::default()));
        ui::preferences(&settings).present(Some(&ui.window));
    });
    add(
        "options",
        &one,
        None,
        options,
        Look {
            size: (460, 760),
            ..NORMAL
        },
    );
    add(
        "options-dark",
        &one,
        None,
        options,
        Look {
            size: (800, 760),
            ..DARK
        },
    );
    add("options-narrow", &one, None, options, NARROW);
    add(
        "options-large-text",
        &one,
        None,
        options,
        Look {
            size: (460, 900),
            ..LARGE_TEXT
        },
    );
    let about: Option<fn(&Window)> = Some(|ui| dialogs::about().present(Some(&ui.window)));
    add("about", &one, None, about, NORMAL);
    shots
}

/// One that takes everything by `protocols`.
fn tv(name: &str, protocols: &[Protocol]) -> Receiver {
    let way = Way {
        protocols: protocols.to_vec(),
        need: None,
    };
    Receiver {
        ids: vec![name.into()],
        name: name.into(),
        screen: way.clone(),
        video: way.clone(),
        music: way,
        ..Receiver::default()
    }
}

/// Opens the choice of the method, where the user chose this one.
fn show_methods(ui: &Window, chosen: Protocol) {
    let tv = Receiver {
        chosen: Some(chosen),
        ..tv("Living Room", &[Protocol::AirPlay, Protocol::Dlna])
    };
    dialogs::method(&tv, |_| {}).present(Some(&ui.window));
}

fn speaker(name: &str) -> Receiver {
    Receiver {
        screen: Way::default(),
        video: Way::default(),
        ..tv(name, &[Protocol::Cast])
    }
}

fn needs(mut receiver: Receiver, need: Need) -> Receiver {
    receiver.screen.need = Some(need);
    receiver.video.need = Some(need);
    receiver
}

fn living_room() -> Receiver {
    tv("Living Room", &[Protocol::AirPlay])
}

/// Receivers with these names, and whether they have a PIN.
fn home(receivers: &[(&str, bool)], chosen: Option<&str>) -> Home {
    let receiver = |(name, pin): &(&str, bool)| match pin {
        true => needs(tv(name, &[Protocol::AirPlay]), Need::Pin),
        false => tv(name, &[Protocol::AirPlay]),
    };
    let receivers: Vec<Receiver> = receivers.iter().map(receiver).collect();
    Home {
        chosen: receivers.iter().find(|r| Some(r.id()) == chosen).cloned(),
        receivers,
        ..Home::default()
    }
}

/// A picture to show for a file.
fn picture(name: &str, (width, height): (i32, i32)) -> PathBuf {
    let file = std::env::temp_dir().join(format!("crabplay-states-{name}.png"));
    let mut pixels = Vec::new();
    for y in 0..height {
        for x in 0..width {
            let (x, y) = (x * 255 / width, y * 255 / height);
            pixels.extend([(40 + y / 2) as u8, (60 + x / 3) as u8, (170 - y / 3) as u8]);
        }
    }
    let format = gdk::MemoryFormat::R8g8b8;
    let bytes = glib::Bytes::from_owned(pixels);
    gdk::MemoryTexture::new(width, height, format, &bytes, width as usize * 3)
        .save_to_png(&file)
        .expect("save the picture");
    file
}

fn movie() -> Media {
    Media::Video("/films/Big Buck Bunny.mkv".into())
}

/// Opens the session's details.
fn expand(widget: &gtk::Widget) {
    if let Some(row) = widget.downcast_ref::<adw::ExpanderRow>() {
        row.set_expanded(true);
    }
    let mut child = widget.first_child();
    while let Some(c) = child {
        expand(&c);
        child = c.next_sibling();
    }
}
