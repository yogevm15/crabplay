//! Shows one state of the app's window, with made-up receivers:
//! `crabplay-windows-states <state> [width height] [rtl]`. For looking at the
//! UI; `shots.ps1` takes a picture of each. Prints some of what the user does.

#![cfg_attr(not(windows), allow(unused))]

#[cfg(not(windows))]
fn main() {}

#[cfg(windows)]
fn main() {
    use crabplay_windows::text::{self, Language, ENGLISH};

    let mut args: Vec<String> = std::env::args().skip(1).collect();
    // As long as there is no translation that is read from the right.
    let right_to_left = args.pop_if(|a| a == "rtl").is_some();
    let language = Language {
        tag: "en",
        right_to_left,
        texts: &ENGLISH,
    };
    text::set(language, ".".into());
    let state = args.first().cloned().unwrap_or_default();
    if !scene::ALL.contains(&state.as_str()) {
        eprintln!("One of: {}", scene::ALL.join(" "));
        std::process::exit(2);
    }
    let size = match &args[1..] {
        [width, height] => width.parse().ok().zip(height.parse().ok()),
        _ => None,
    };
    windows_reactor::App::run_component::<scene::Scene>((state, size)).expect("open the window");
}

#[cfg(windows)]
mod scene {
    use std::sync::mpsc;
    use std::time::Duration;

    use crabplay_client::{Failure, Msg, Rates, Reason};
    use crabplay_core::{PlayState, Playback, Protocol, ScreenSource, Shareable};
    use crabplay_windows::app::Message;
    use crabplay_windows::model::{tiles, Ffmpeg, Page, Prompt, State, What};
    use crabplay_windows::player::Player;
    use crabplay_windows::receiver::{Note, Receiver};
    use crabplay_windows::settings::{Place, Settings};
    use crabplay_windows::ui::{self, Links};
    use crabplay_windows::xaml::Styles;
    use crabplay_windows::{previews, system, text};
    use windows_reactor::*;

    pub const ALL: &[&str] = &[
        "searching",
        "nothing-found",
        "one",
        "several",
        "undecided",
        "away",
        "many",
        "notes",
        "twins",
        "speaker",
        "methods",
        "nearby-failed",
        "no-ffmpeg",
        "installing",
        "not-installed",
        "address",
        "added",
        "added-only",
        "added-away",
        "share",
        "share-closed",
        "connecting",
        "connecting-firewall",
        "connecting-long",
        "allow",
        "allow-long",
        "pin",
        "pin-again",
        "playing",
        "music",
        "player",
        "player-paused",
        "player-loading",
        "player-music",
        "player-plain",
        "player-reconnecting",
        "player-loss",
        "sharing-details",
        "sharing-soon",
        "sharing-behind",
        "slow",
        "lowered",
        "reconnecting",
        "error",
        "error-details",
        "refused",
        "blocked",
        "taken",
        "not-playable",
        "method-failed",
        "method-blocked",
        "only-music",
        "ended-by-receiver",
        "continue",
        "continue-method",
        "settings",
    ];

    pub struct Scene {
        state: State,
        links: Links,
        _styles: Styles,
    }

    impl Component for Scene {
        type Input = (String, Option<(i32, i32)>);
        type Message = Message;

        fn create((name, size): &Self::Input, cx: &ComponentContext<Self>) -> Self {
            let mut state = state(name);
            system::update_look(&mut state.look);
            state.settings.place = size.map(|(width, height)| Place {
                x: 20,
                y: 10,
                width,
                height,
                maximized: false,
            });
            let mut styles = Styles::new(text::right_to_left()).expect("set the styles");
            styles.for_pin(matches!(state.prompt, Some(Prompt::Pin { .. })));
            // For `try.ps1`: the connection is lost for a while.
            if name == "player-loss" {
                for (seconds, msg) in [(3, Msg::Reconnecting), (9, Msg::Playing)] {
                    cx.spawn_background(move |_| {
                        std::thread::sleep(Duration::from_secs(seconds));
                        Message::Session(msg)
                    });
                }
            }
            if text::right_to_left() {
                let _ = cx.run_window(|w| Message::Opened(system::Window::new(w.as_raw())));
            }
            Scene {
                state,
                links: Links::new(&cx.sender()),
                _styles: styles,
            }
        }

        fn update(&mut self, message: Message, _: &ComponentContext<Self>) {
            let state = &mut self.state;
            match message {
                Message::Opened(window) => window.mirror(),
                Message::Resized(size) => state.size = (size.width, size.height),
                Message::Scheme(scheme) => state.look.dark = scheme == ColorScheme::Dark,
                Message::MoreBelow(more) => state.more_below = more,
                // For `try.ps1`.
                Message::ChooseMethod(_, method) => println!("choose {method:?}"),
                Message::PlayOrPause => println!("play or pause"),
                Message::Skip { forward, held } => {
                    println!("skip {forward}{}", if held { " held" } else { "" });
                }
                Message::Drag(to) => {
                    let mouse_down = system::mouse_down();
                    state.control(|player, _| {
                        match (mouse_down, player.touched()) {
                            (true, _) => println!("drag with the mouse"),
                            (_, true) => println!("drag with a finger"),
                            _ => println!("drag"),
                        }
                        player.drag(Duration::from_secs_f64(to));
                    });
                }
                Message::Touching(on) => state.control(|player, remote| {
                    if player.touched() && !on {
                        println!("release");
                    }
                    player.touch(on, remote);
                }),
                Message::Session(msg) => state.handle(msg),
                Message::Release => {
                    println!("release");
                    state.control(Player::release);
                }
                _ => {}
            }
        }

        fn view(&self, _: &Self::Input, cx: &mut ViewContext<Self>) -> View {
            ui::window(&self.state, &self.links, cx)
        }
    }

    fn receiver(name: &str, note: Option<Note>) -> Receiver {
        Receiver::new(name, name, note)
    }

    /// One that takes everything by these protocols, the best first.
    fn reached_by(name: &str, ways: &[Protocol]) -> Receiver {
        let mut receiver = receiver(name, None);
        receiver.ways = [(); 3].map(|()| ways.to_vec());
        receiver
    }

    /// How a film or a piece of music plays by itself.
    fn playback(state: PlayState, seekable: bool) -> Msg {
        let mut now = Playback::default();
        now.state = state;
        now.position = Duration::from_secs(1854);
        now.duration = Some(Duration::from_secs(6723));
        now.seekable = seekable;
        Msg::Playback(now)
    }

    /// What a home may have, each with something to know.
    fn all_notes() -> Vec<Receiver> {
        use Protocol::{AirPlay, Cast, Dlna, Miracast};
        let mut speaker = receiver("Kitchen speaker", Some(Note::MusicOnly));
        speaker.ways[2] = vec![Cast, Dlna];
        let mut projector = reached_by("Projector", &[AirPlay, Miracast, Dlna]);
        projector.choose(Some(Miracast));
        let living = reached_by("Living Room", &[Cast, AirPlay, Dlna]);
        vec![
            receiver("Bedroom", Some(Note::NeedsPin)),
            receiver("Den", Some(Note::ScreenBehind)),
            speaker,
            living,
            projector,
        ]
    }

    fn state(name: &str) -> State {
        let mut s = State::new(Settings::default(), Ffmpeg::Ready);
        let several = [
            ("Bedroom", Some(Note::NeedsPin)),
            ("Kitchen", None),
            ("Living Room", None),
        ];
        let names: &[_] = match name {
            "searching" | "nothing-found" | "address" | "added-only" => &[],
            "one" | "no-ffmpeg" | "installing" | "not-installed" | "added" => &several[2..],
            "many" => &[
                ("Bedroom", Some(Note::NeedsPin)),
                (
                    "Büro im Dachgeschoss, hinten links neben dem Fenster zum Hof",
                    None,
                ),
                ("Conference room 3.14", Some(Note::NeedsPassword)),
                ("Garage", None),
                ("Kitchen", None),
                ("Living Room", None),
                ("Projector", None),
                ("Studio", None),
                ("Terrace", None),
                ("Workshop", None),
                ("غرفة الجلوس", None),
            ],
            _ => &several,
        };
        s.settings.receiver = match name {
            "undecided" => vec![],
            "many" => vec!["Workshop".into()],
            "speaker" => vec!["Kitchen speaker".into()],
            _ => vec!["Living Room".into()],
        };
        s.show(match name {
            "notes" | "speaker" | "methods" | "only-music" => all_notes(),
            _ => names
                .iter()
                .map(|(n, note)| receiver(n, note.clone()))
                .collect(),
        });
        let video = || What::Video(r"C:\Videos\Holiday in Rome.mp4".into());
        let music = || {
            What::Audio(
                r"C:\Music\Symphony No. 9 in D minor, Op. 125 - IV. Finale, Presto - Allegro assai.flac"
                    .into(),
            )
        };
        let screen = || What::Screen(ScreenSource::Display(1), "Entire screen".into());
        let tv = receiver("Living Room", None);
        let run = |s: &mut State, what: What, msgs: Vec<Msg>| {
            s.begin(what, tv.clone(), Duration::ZERO);
            msgs.into_iter().for_each(|m| s.handle(m));
        };
        let rates = |dropped| {
            Msg::Rates(Rates {
                lowered: name == "lowered",
                elapsed_ms: if name == "sharing-soon" {
                    3_000
                } else {
                    754_000
                },
                fps: 60.0 - dropped as f64,
                mbit_per_s: 8.14,
                dropped,
                // Pictures of a screen have none.
                position: match name {
                    "playing" | "reconnecting" => Some(Duration::from_secs(1934)),
                    _ => None,
                },
            })
        };
        let failure = |reason| Failure {
            reason,
            title: String::new(),
            hint: String::new(),
            detail: "connect to 192.168.1.20:7000: A connection attempt failed because the \
                     connected party did not properly respond after a period of time (os error \
                     10060)"
                .into(),
        };
        match name {
            "nothing-found" => (0..9).for_each(|_| s.tick()),
            "away" => s.show(vec![receiver("Kitchen", None)]),
            "no-ffmpeg" => s.ffmpeg = Ffmpeg::Missing,
            "installing" => s.ffmpeg = Ffmpeg::Installing,
            "not-installed" => {
                s.ffmpeg = Ffmpeg::Failed {
                    why: "winget: program not found".into(),
                    details: true,
                }
            }
            "address" => {
                s.prompt = Some(Prompt::Address {
                    text: "192.168.1".into(),
                });
            }
            "share" | "share-closed" => {
                s.page = Page::Share;
                let mut found = crabplay_core::screen_sources();
                let window = |id, title: &str| Shareable::Window {
                    source: ScreenSource::WindowId(id),
                    title: title.into(),
                };
                found.push(window(1, "Photos"));
                found.push(window(
                    2,
                    "Quarterly report, final version 7, with comments - Presentation",
                ));
                found.push(window(3, "Notes"));
                let offered = || tiles(&found, &ScreenSource::Main);
                s.offer(offered());
                for of in &found {
                    if let Some(picture) = previews::preview(of) {
                        s.picture(of, picture);
                    }
                }
                if name == "share-closed" {
                    s.choose_tile(&ScreenSource::WindowId(3));
                    s.offer(
                        offered()
                            .into_iter()
                            .filter(|t| t.title != "Notes")
                            .collect(),
                    );
                }
            }
            "connecting" => run(&mut s, video(), vec![]),
            "connecting-firewall" => {
                let to = reached_by("Living Room", &[Protocol::Cast]);
                s.begin(video(), to, Duration::ZERO);
                (0..3).for_each(|_| s.tick());
            }
            "connecting-long" => {
                run(&mut s, video(), vec![]);
                (0..9).for_each(|_| s.tick());
            }
            "allow" => run(&mut s, video(), vec![Msg::Asks]),
            "allow-long" => {
                run(&mut s, screen(), vec![Msg::Asks]);
                (0..9).for_each(|_| s.tick());
            }
            "pin" => {
                let (answer, _) = mpsc::channel();
                run(
                    &mut s,
                    video(),
                    vec![Msg::Pin("Living Room".into(), answer)],
                );
                s.prompt.as_mut().unwrap().edit("38");
            }
            "pin-again" => {
                run(&mut s, video(), vec![]);
                for _ in 0..2 {
                    s.answer_pin();
                    let (answer, _) = mpsc::channel();
                    s.handle(Msg::Pin("Living Room".into(), answer));
                }
            }
            "playing" => run(&mut s, video(), vec![Msg::Playing, rates(0)]),
            "music" => run(&mut s, music(), vec![Msg::Playing, rates(0)]),
            "player" | "player-loss" | "player-paused" | "player-loading" | "player-music"
            | "player-plain" => {
                let state = match name {
                    "player-paused" => PlayState::Paused,
                    "player-loading" => PlayState::Buffering,
                    _ => PlayState::Playing,
                };
                let what = match name {
                    "player-music" => music(),
                    _ => video(),
                };
                let news = playback(state, name != "player-plain");
                run(&mut s, what, vec![Msg::Playing, news]);
            }
            "player-reconnecting" => run(
                &mut s,
                video(),
                vec![
                    Msg::Playing,
                    playback(PlayState::Playing, true),
                    Msg::Reconnecting,
                ],
            ),
            "sharing-soon" | "sharing-behind" => {
                let to = reached_by("Living Room", &[Protocol::Dlna]);
                s.begin(screen(), to, Duration::ZERO);
                s.handle(Msg::Connected(Protocol::Dlna));
                s.handle(Msg::Playing);
                s.handle(rates(0));
                if name == "sharing-behind" {
                    s.handle(Msg::Behind(Duration::from_millis(3200)));
                }
            }
            "sharing-details" => {
                run(&mut s, screen(), vec![Msg::Playing, rates(0)]);
                s.session.as_mut().unwrap().details = true;
            }
            "slow" | "lowered" => run(&mut s, screen(), vec![Msg::Playing, rates(25), rates(31)]),
            "reconnecting" => run(
                &mut s,
                video(),
                vec![Msg::Playing, rates(0), Msg::Reconnecting],
            ),
            "error" => run(
                &mut s,
                video(),
                vec![Msg::Ended(Some(failure(Reason::NoAnswer)))],
            ),
            "error-details" => {
                run(
                    &mut s,
                    video(),
                    vec![Msg::Ended(Some(failure(Reason::NoAnswer)))],
                );
                s.notice.as_mut().unwrap().details = true;
            }
            "refused" | "blocked" | "taken" | "not-playable" | "method-failed"
            | "method-blocked" | "continue" | "continue-method" => {
                let mut to = reached_by("Living Room", &[Protocol::AirPlay, Protocol::Dlna]);
                if name.contains("method") {
                    to.choose(Some(Protocol::Dlna));
                }
                s.show(vec![receiver("Kitchen", None), to.clone()]);
                s.begin(video(), to, Duration::ZERO);
                if matches!(name, "taken" | "continue" | "continue-method") {
                    s.handle(playback(PlayState::Playing, true));
                }
                s.handle(Msg::Ended(Some(failure(match name {
                    "refused" => Reason::Refused,
                    "blocked" | "method-blocked" => Reason::Blocked,
                    "taken" => Reason::Taken,
                    "continue" => Reason::ConnectionLost,
                    "continue-method" => Reason::NoAnswer,
                    _ => Reason::NotPlayable,
                }))));
            }
            "twins" => {
                for address in ["192.168.1.31", "192.168.1.32"] {
                    s.add(address);
                    let tv = receiver("[TV] Samsung", Some(Note::ScreenBehind));
                    s.answered(address, Some(tv));
                }
            }
            "only-music" => {
                let speaker = s.receiver("Kitchen speaker").unwrap().clone();
                s.refuse(video(), speaker);
            }
            "nearby-failed" => s.nearby_failed = true,
            "added" => s.add("192.168.1.20"),
            "added-only" | "added-away" => {
                s.add("192.168.1.20");
                let answers = name == "added-only";
                let office = answers.then(|| receiver("Office", None));
                s.answered("192.168.1.20", office);
                (0..9).for_each(|_| s.tick());
            }
            "ended-by-receiver" => run(
                &mut s,
                video(),
                vec![Msg::Ended(Some(Failure {
                    reason: Reason::ReceiverLeft,
                    title: String::new(),
                    hint: String::new(),
                    detail: String::new(),
                }))],
            ),
            "settings" => s.page = Page::Settings,
            _ => {}
        }
        s
    }
}
