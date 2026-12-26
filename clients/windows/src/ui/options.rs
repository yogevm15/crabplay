//! The settings, as cards like in Windows' own.

use windows_reactor::*;

use super::parts::*;
use super::Send;
use crate::app::Message;
use crate::model::State;
use crate::settings::{index_of, Choices, Settings, DELAYS, FRAME_RATES, RESOLUTIONS};

const SOURCE: &str = "https://github.com/yogevm15/crabplay";

pub fn view(state: &State, start: &ElementRef, send: &Send) -> View {
    let s = &state.settings;
    page(column(
        4.0,
        (
            heading("Settings", 28.0).margin(Thickness::new(0.0, 0.0, 0.0, 8.0)),
            group("Picture"),
            setting(
                "Resolution",
                "Automatic is up to 1080p. A receiver never gets more than it can show.",
                choose("Resolution", RESOLUTIONS, &s.resolution, send, |s, i| {
                    s.resolution = RESOLUTIONS[i].1;
                })
                .element_ref(start),
            ),
            setting(
                "Frame rate",
                "For sharing the screen. More looks smoother and needs a faster network.",
                choose("Frame rate", FRAME_RATES, &s.frame_rate, send, |s, i| {
                    s.frame_rate = FRAME_RATES[i].1;
                }),
            ),
            setting(
                "Delay",
                "A longer one bridges a slow network, a shorter one reacts faster.",
                choose("Delay", DELAYS, &s.delay, send, |s, i| {
                    s.delay = DELAYS[i].1
                }),
            ),
            setting(
                "Use the graphics card",
                "Turn this off if the picture has faults.",
                switch(
                    "Use the graphics card",
                    s.hardware_encoding,
                    send,
                    |s, on| {
                        s.hardware_encoding = on != 0;
                    },
                ),
            ),
            group("Sound"),
            setting(
                "Send the sound of videos",
                "A shared screen is always silent: its sound stays on this computer.",
                switch("Send the sound of videos", s.sound, send, |s, on| {
                    s.sound = on != 0;
                }),
            ),
            group("About"),
            setting(
                "CrabPlay",
                env!("CARGO_PKG_VERSION"),
                HyperlinkButton::new()
                    .navigate_uri(SOURCE)
                    .expect("a valid address")
                    .content("Website"),
            ),
        ),
    ))
    .into()
}

fn group(name: &str) -> TextBlock {
    strong(name)
        .margin(Thickness::new(0.0, 16.0, 0.0, 4.0))
        .automation_heading_level(AutomationHeadingLevel::Level2)
}

fn setting(name: &str, about: &str, control: impl Into<View>) -> Border {
    let control = Border::new()
        .grid_column(1)
        .vertical_alignment(VerticalAlignment::Center)
        .content(control);
    card(
        Grid::new()
            .columns([GridLength::STAR, GridLength::Auto])
            .column_spacing(16.0)
            .margin(Thickness::new(16.0, 12.0, 16.0, 12.0))
            .children((
                column(2.0, (body(name), quiet(about, 12.0)))
                    .vertical_alignment(VerticalAlignment::Center),
                control,
            )),
    )
}

type Set = fn(&mut Settings, usize);

fn choose<T: PartialEq>(
    name: &str,
    choices: Choices<T>,
    value: &T,
    send: &Send,
    set: Set,
) -> ComboBox {
    let send = send.clone();
    ComboBox::new()
        .automation_name(name)
        .min_width(140.0)
        .items_source(choices.iter().map(|(label, _)| *label))
        .selected_index(index_of(choices, value))
        .on_selection_changed(move |index: Option<usize>| {
            if let Some(index) = index {
                let _ = send.send(Message::Change(set, index));
            }
        })
}

fn switch(name: &str, on: bool, send: &Send, set: Set) -> ToggleSwitch {
    ToggleSwitch::new()
        .automation_name(name)
        .is_on(on)
        // A switch reserves room for the longest label.
        .min_width(0.0)
        .on_toggled(send.callback(move |on| Message::Change(set, usize::from(on))))
}
