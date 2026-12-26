//! What plays, where, and how it goes.

use windows_reactor::*;

use super::parts::*;
use super::{Links, Send};
use crate::app::Message;
use crate::model::{Phase, Session, State, What};
use crate::text::{decimal, t, with};

pub fn view(session: &Session, state: &State, links: &Links, send: &Send) -> View {
    let center = |t: TextBlock| t.text_alignment(TextAlignment::Center);
    let waiting = session.phase != Phase::Playing;
    // Everything has its place from the start, also what comes later:
    // nothing may move while it plays.
    let clock = text(session.rates.clock(), 28.0).opacity(match session.rates.elapsed_ms {
        0 => 0.0,
        _ => 1.0,
    });
    let mut parts: Vec<View> = vec![
        picture(&session.what, waiting),
        center(heading(session.headline(), 20.0))
            .margin(above(20.0))
            .into(),
        center(body(session.what.title()))
            .max_lines(2)
            .text_trimming(TextTrimming::CharacterEllipsis)
            .margin(above(4.0))
            .tooltip(session.what.title()),
        center(clock).margin(above(12.0)).into(),
        status(session, state),
    ];
    if session.phase != Phase::Connecting {
        parts.push(details(session, state, send));
    }
    let parts = StackPanel::new()
        .children(parts)
        .margin(above(space_above(state.size.1)));
    page_with_buttons(parts, stop(session, links, send), state, links)
}

/// Puts the content a little above the middle of a high window. Not aligned:
/// it would move whenever its height changes.
fn space_above(window: f64) -> f64 {
    /// What the page and the parts around it need without the open details.
    const NEEDED: f64 = 540.0;
    ((window - NEEDED) / 3.0).clamp(8.0, 160.0).round()
}

/// The kind of thing that is sent; a ring turns around it while it has to be
/// waited for.
fn picture(what: &What, waiting: bool) -> View {
    const SIZE: f64 = 104.0;
    let (icon, name) = match what {
        What::Video(_) => (VIDEO, t().video),
        What::Audio(_) => (MUSIC, t().music),
        What::Screen(..) => (SCREEN, t().screen),
    };
    Grid::new()
        .width(SIZE)
        .height(SIZE)
        .children((
            card("").corner_radius(SIZE / 2.0),
            ProgressRing::new()
                .width(SIZE)
                .height(SIZE)
                .is_active(waiting),
            glyph(icon, 40.0)
                .foreground(ThemeBrush::AccentText)
                .automation_name(name),
        ))
        .into()
}

/// How it goes, in words, on up to two lines that are always kept free.
fn status(session: &Session, state: &State) -> View {
    let words = session.status();
    let look = state.look;
    let text = if session.troubled() {
        body(&words)
    } else {
        quiet(&words, 14.0, look)
    };
    let mut parts: Vec<View> = Vec::new();
    if session.phase == Phase::Playing {
        let (icon, tone) = match session.troubled() {
            true => (WARNING, Tone::Caution),
            false => (DONE, Tone::Plain),
        };
        parts.push(
            glyph(icon, 16.0)
                .foreground(tone_color(tone, look))
                .margin(above(2.0))
                .vertical_alignment(VerticalAlignment::Top)
                .into(),
        );
    }
    parts.push(
        text.grid_column(1)
            .text_alignment(TextAlignment::Center)
            .automation_live_setting(AutomationLiveSetting::Polite)
            .into(),
    );
    let two_lines = body("\n").opacity(0.0);
    Grid::new()
        .margin(above(4.0))
        .children((
            two_lines,
            Grid::new()
                .columns([GridLength::Auto, GridLength::Auto])
                .column_spacing(8.0)
                .horizontal_alignment(HorizontalAlignment::Center)
                .vertical_alignment(VerticalAlignment::Top)
                .children(parts),
        ))
        .into()
}

fn stop(session: &Session, links: &Links, send: &Send) -> Button {
    let button = match session.phase {
        Phase::Connecting => Button::new().content(t().cancel),
        _ => action(STOP, t().stop).style(ButtonStyle::Accent),
    };
    button
        .element_ref(&links.start.control)
        .is_enabled(session.phase != Phase::Stopping)
        .min_height(48.0)
        .horizontal_alignment(HorizontalAlignment::Stretch)
        .on_click(send.callback(|()| Message::Stop))
}

fn details(session: &Session, state: &State, send: &Send) -> View {
    let r = &session.rates;
    let line = |i: i32, name: &str, value: String| -> [View; 2] {
        [
            quiet(name, 14.0, state.look).grid_row(i).into(),
            body(value)
                .grid_row(i)
                .grid_column(1)
                .text_alignment(TextAlignment::Right)
                .into(),
        ]
    };
    let rows = [
        line(0, t().frame_rate, with(t().fps, &format!("{:.0}", r.fps))),
        line(1, t().data_rate, with(t().mbps, &decimal(r.mbit_per_s))),
        line(2, t().dropped, r.dropped.to_string()),
    ];
    Expander::new()
        .horizontal_alignment(HorizontalAlignment::Stretch)
        .horizontal_content_alignment(HorizontalAlignment::Stretch)
        .margin(above(12.0))
        .is_expanded(session.details)
        .on_is_expanded_changed(send.callback(Message::ShowDetails))
        .header(t().details)
        .content(
            Grid::new()
                .columns([GridLength::STAR, GridLength::Auto])
                .rows([GridLength::Auto; 3])
                .row_spacing(8.0)
                .children(rows.into_iter().flatten().collect::<Vec<_>>()),
        )
        .into()
}
