//! The settings, as cards like in Windows' own.

use windows_reactor::*;

use super::parts::*;
use super::{Links, Send};
use crate::app::Message;
use crate::model::{Look, State, TITLE};
use crate::settings::{index_of, Choices, Settings, DELAYS, FRAME_RATES, RESOLUTIONS};
use crate::text::t;

const SOURCE: &str = "https://github.com/yogevm15/crabplay";

pub fn view(state: &State, links: &Links, send: &Send) -> View {
    let s = &state.settings;
    let look = state.look;
    let resolution = choose(t().resolution, RESOLUTIONS, &s.resolution, send, |s, i| {
        s.resolution = RESOLUTIONS[i].1;
    })
    .element_ref(&links.start.control);
    let frame_rate = choose(t().frame_rate, FRAME_RATES, &s.frame_rate, send, |s, i| {
        s.frame_rate = FRAME_RATES[i].1;
    });
    let delay = choose(t().delay, DELAYS, &s.delay, send, |s, i| {
        s.delay = DELAYS[i].1;
    });
    let graphics_card = switch(t().graphics_card, s.hardware_encoding, send, |s, on| {
        s.hardware_encoding = on != 0;
    });
    let sound = switch(t().send_sound, s.sound, send, |s, on| s.sound = on != 0);
    let website = HyperlinkButton::new()
        .navigate_uri(SOURCE)
        .expect("a valid address")
        .content(t().website);
    let parts = column(
        4.0,
        (
            heading(t().settings, 28.0),
            group(t().picture),
            setting(t().resolution, t().resolution_about, look, resolution),
            setting(t().frame_rate, t().frame_rate_about, look, frame_rate),
            setting(t().delay, t().delay_about, look, delay),
            setting(
                t().graphics_card,
                t().graphics_card_about,
                look,
                graphics_card,
            ),
            group(t().sound),
            setting(t().send_sound, t().send_sound_about, look, sound),
            group(t().about),
            setting(TITLE, env!("CARGO_PKG_VERSION"), look, website),
        ),
    );
    page(parts, links).into()
}

fn group(name: &str) -> TextBlock {
    strong(name)
        .margin(Thickness::new(0.0, 16.0, 0.0, 4.0))
        .automation_heading_level(AutomationHeadingLevel::Level2)
}

fn setting(name: &str, about: &str, look: Look, control: impl Into<View>) -> Border {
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
                column(2.0, (body(name), quiet(about, 12.0, look)))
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
        .items_source(choices.iter().map(|(label, _)| label(t())))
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
