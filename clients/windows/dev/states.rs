//! Shows one state of the app's window, with made-up receivers:
//! `crabplay-windows-states <state> [width height] [rtl]`. For looking at the
//! UI; `shots.ps1` takes a picture of each.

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

    use crabplay_client::{Failure, Msg, Rates, Reason};
    use crabplay_core::{ScreenSource, Shareable};
    use crabplay_windows::app::Message;
    use crabplay_windows::model::{tiles, Ffmpeg, Note, Page, Prompt, Receiver, State, What};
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
        "no-ffmpeg",
        "installing",
        "not-installed",
        "address",
        "added",
        "added-only",
        "share",
        "share-closed",
        "connecting",
        "connecting-long",
        "pin",
        "pin-again",
        "playing",
        "music",
        "sharing-details",
        "slow",
        "lowered",
        "reconnecting",
        "error",
        "error-details",
        "ended-by-receiver",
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
            "undecided" => None,
            "many" => Some("Workshop".into()),
            _ => Some("Living Room".into()),
        };
        s.show(
            names
                .iter()
                .map(|(n, note)| receiver(n, note.clone()))
                .collect(),
        );
        let video = || What::Video(r"C:\Videos\Holiday in Rome.mp4".into());
        let screen = || What::Screen(ScreenSource::Display(1), "Entire screen".into());
        let tv = receiver("Living Room", None);
        let run = |s: &mut State, what: What, msgs: Vec<Msg>| {
            s.begin(what, tv.clone());
            msgs.into_iter().for_each(|m| s.handle(m));
        };
        let rates = |dropped| {
            Msg::Rates(Rates {
                lowered: name == "lowered",
                elapsed_ms: 754_000,
                fps: 60.0 - dropped as f64,
                mbit_per_s: 8.14,
                dropped,
            })
        };
        let failure = Failure {
            reason: Reason::NoAnswer,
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
                        s.picture(of.source(), picture);
                    }
                }
                if name == "share-closed" {
                    s.choose_tile(&ScreenSource::WindowId(3));
                    s.offer(offered().into_iter().filter(|t| t.title != "Notes").collect());
                }
            }
            "connecting" => run(&mut s, video(), vec![]),
            "connecting-long" => {
                run(&mut s, video(), vec![]);
                (0..9).for_each(|_| s.tick());
            }
            "pin" => {
                let (answer, _) = mpsc::channel();
                run(&mut s, video(), vec![Msg::Pin("Living Room".into(), answer)]);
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
            "music" => run(
                &mut s,
                What::Audio(
                    r"C:\Music\Symphony No. 9 in D minor, Op. 125 - IV. Finale, Presto - Allegro assai.flac"
                        .into(),
                ),
                vec![Msg::Playing, rates(0)],
            ),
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
            "error" => run(&mut s, video(), vec![Msg::Ended(Some(failure))]),
            "error-details" => {
                run(&mut s, video(), vec![Msg::Ended(Some(failure))]);
                s.notice.as_mut().unwrap().details = true;
            }
            "added" => s.add("192.168.1.20"),
            "added-only" => {
                s.add("192.168.1.20");
                s.name("192.168.1.20", "Office".into());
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
