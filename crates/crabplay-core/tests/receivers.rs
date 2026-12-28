//! Sessions with receivers that others have written. `receivers.sh` starts
//! them on this computer and runs these tests.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use crabplay_core::events::EndReason;
use crabplay_core::{Event, Input, Options, Protocol, Result, ScreenSource, Session, Storage};

/// Longer than any of these takes to begin to play.
const PATIENCE: Duration = Duration::from_secs(60);

fn var(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set; use receivers.sh"))
}

/// Runs a session with the receiver whose address is in `$receiver`, which
/// speaks `protocol`, until `enough` says that it plays, and ends it.
fn play(
    receiver: &str,
    protocol: Protocol,
    start: impl FnOnce(Options) -> Result<Session>,
    enough: impl Fn(&Event) -> bool,
) {
    let (heard, events) = mpsc::channel();
    let options = Options::new()
        .to(var(receiver))
        .storage(Storage::memory())
        .on_event(move |event| drop(heard.send(event.clone())));
    let session = start(options).unwrap();
    let until = Instant::now() + PATIENCE;
    loop {
        let wait = until.saturating_duration_since(Instant::now());
        match events.recv_timeout(wait) {
            Ok(event) if enough(&event) => break,
            Ok(Event::Connected(c)) => assert_eq!(c.receivers[0].protocol, protocol),
            Ok(Event::End(end)) => panic!("it ended: {end:?}"),
            Ok(_) => {}
            Err(e) => panic!("it does not play: {e}"),
        }
    }
    assert_eq!(session.stop().unwrap().reason, EndReason::Stopped);
}

/// Without sound, which not every computer has.
fn screen(options: Options) -> Result<Session> {
    crabplay_core::screen(ScreenSource::Main, options.no_audio())
}

/// By the clock of the renderer.
#[test]
#[ignore = "receivers.sh runs it"]
fn a_renderer_plays_a_file_from_the_middle() {
    let middle = Duration::from_secs(10);
    let start =
        |options: Options| crabplay_core::play(Input::path(var("FILE")), options.start_at(middle));
    play("RENDERER", Protocol::Dlna, start, |event| {
        let Event::Playback(p) = event else {
            return false;
        };
        assert!(p.position >= middle, "{p:?}");
        p.position >= middle + Duration::from_secs(3)
    });
}

#[test]
#[ignore = "receivers.sh runs it"]
fn a_renderer_shows_the_screen() {
    // How far it is behind is only known once its clock runs.
    play("RENDERER", Protocol::Dlna, screen, |event| {
        matches!(event, Event::Behind(_))
    });
}

#[test]
#[ignore = "receivers.sh runs it"]
fn an_airplay_receiver_shows_the_screen() {
    let shown = var("SHOWN");
    play("AIRPLAY", Protocol::AirPlay, screen, |event| {
        let Event::Stats(s) = event else {
            return false;
        };
        let sent = s.receivers.iter().any(|r| r.video_sent > 60);
        // It may take the pictures and show none.
        sent && std::fs::metadata(&shown).is_ok_and(|file| file.len() > 0)
    });
}
