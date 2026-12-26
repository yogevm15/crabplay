//! Shows one state of the app's window, with made-up receivers:
//! `crabplay-windows-states <state> [width height]`. For looking at the UI;
//! `shots.ps1` takes a picture of each.

#![cfg_attr(not(windows), allow(unused))]

#[cfg(not(windows))]
fn main() {}

#[cfg(windows)]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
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

    use crabplay_client::{Failure, Msg, Rates};
    use crabplay_core::{ScreenSource, Shareable};
    use crabplay_windows::app::Message;
    use crabplay_windows::model::{tiles, Notice, Page, Prompt, Receiver, State, What};
    use crabplay_windows::settings::{Place, Settings};
    use crabplay_windows::{system, ui};
    use windows_reactor::*;

    pub const ALL: &[&str] = &[
        "searching",
        "nothing-found",
        "one",
        "several",
        "many",
        "no-ffmpeg",
        "address",
        "added",
        "share",
        "connecting",
        "connecting-long",
        "pin",
        "playing",
        "music",
        "sharing-details",
        "slow",
        "reconnecting",
        "error",
        "error-details",
        "ended-by-receiver",
        "settings",
    ];

    pub struct Scene(State, ElementRef);

    impl Component for Scene {
        type Input = (String, Option<(i32, i32)>);
        type Message = Message;

        fn create((name, size): &Self::Input, _: &ComponentContext<Self>) -> Self {
            let mut state = state(name);
            state.settings.place = size.map(|(width, height)| Place {
                x: 20,
                y: 10,
                width,
                height,
                maximized: false,
            });
            Scene(state, ElementRef::new())
        }

        fn update(&mut self, message: Message, _: &ComponentContext<Self>) {
            if let Message::Resized(size) = message {
                self.0.width = size.width;
            }
        }

        fn view(&self, _: &Self::Input, cx: &mut ViewContext<Self>) -> View {
            cx.on_window_size(cx.sender().callback(Message::Resized));
            ui::window(&self.0, &self.1, cx)
        }
    }

    fn state(name: &str) -> State {
        let mut s = State::new(Settings::default());
        let several = [
            ("Bedroom", Some("Needs a PIN")),
            ("Kitchen", None),
            ("Living Room", None),
        ];
        let names: &[_] = match name {
            "searching" | "nothing-found" | "address" => &[],
            "one" | "no-ffmpeg" | "added" => &several[2..],
            "many" => &[
                ("Bedroom", Some("Needs a PIN")),
                (
                    "Büro im Dachgeschoss, hinten links neben dem Fenster zum Hof",
                    None,
                ),
                (
                    "Conference room 3.14",
                    Some("Has a password, which CrabPlay does not support"),
                ),
                ("Kitchen", None),
                ("Living Room", None),
                ("Projector", None),
                ("Workshop", None),
                ("غرفة الجلوس", None),
            ],
            _ => &several,
        };
        s.settings.receiver = Some("Living Room".into());
        s.show(
            names
                .iter()
                .map(|(n, note)| Receiver::new(n, *note))
                .collect(),
        );
        let video = || What::Video(r"C:\Videos\Holiday in Rome.mp4".into());
        let screen = || What::Screen(ScreenSource::Display(1), "Entire screen".into());
        let tv = Receiver::new("Living Room", None);
        let run = |s: &mut State, what: What, msgs: Vec<Msg>| {
            s.begin(what, tv.clone());
            msgs.into_iter().for_each(|m| s.handle(m));
        };
        let rates = |dropped| {
            Msg::Rates(Rates {
                elapsed_ms: 754_000,
                fps: 60.0 - dropped as f64,
                mbit_per_s: 8.14,
                dropped,
            })
        };
        let failure = Failure {
            title: "Living Room does not answer".into(),
            hint: "Check that it is on and in the same network as this computer.".into(),
            detail: "connect to 192.168.1.20:7000: A connection attempt failed because the \
                     connected party did not properly respond after a period of time (os error \
                     10060)"
                .into(),
        };
        match name {
            "nothing-found" => (0..9).for_each(|_| s.tick()),
            "no-ffmpeg" => s.ffmpeg = false,
            "address" => {
                s.prompt = Some(Prompt::Address {
                    text: "192.168.1".into(),
                });
            }
            "share" => {
                s.page = Page::Share;
                let mut found = crabplay_core::screen_sources();
                let window = |title: &str| Shareable::Window {
                    source: ScreenSource::Window(title.into()),
                    title: title.into(),
                };
                found.push(window("Quarterly report, final version 7 - Presentation"));
                found.push(window("Photos"));
                let mut offered = tiles(&found);
                for (tile, of) in offered.iter_mut().zip(&found) {
                    tile.picture = system::preview(of);
                }
                s.offer(offered);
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
            "slow" => run(&mut s, screen(), vec![Msg::Playing, rates(25), rates(31)]),
            "reconnecting" => run(
                &mut s,
                video(),
                vec![Msg::Playing, rates(0), Msg::Reconnecting],
            ),
            "error" => run(&mut s, video(), vec![Msg::Ended(Some(failure))]),
            "error-details" => {
                run(&mut s, video(), vec![Msg::Ended(Some(failure))]);
                let _: Option<()> = s.notice.as_mut().map(|n: &mut Notice| n.details = true);
            }
            "added" => s.replace_address(Some("192.168.1.20".into())),
            "ended-by-receiver" => run(
                &mut s,
                video(),
                vec![Msg::Ended(Some(Failure {
                    title: "Living Room ended the session".into(),
                    hint: "It was stopped there, or something else is playing on it now.".into(),
                    detail: String::new(),
                }))],
            ),
            "settings" => s.page = Page::Settings,
            _ => {}
        }
        s
    }
}
