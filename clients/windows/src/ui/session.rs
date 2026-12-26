//! What plays, where, and how it goes.

use windows_reactor::*;

use super::parts::*;
use super::Send;
use crate::app::Message;
use crate::model::{Phase, Session, What};

pub fn view(session: &Session, start: &ElementRef, send: &Send) -> View {
    let busy = session.phase != Phase::Playing;
    let center = |t: TextBlock| t.text_alignment(TextAlignment::Center);
    let status = if session.slow() {
        body(session.status())
    } else {
        quiet(session.status(), 14.0)
    };
    // Keyed: the button keeps the keyboard when the clock appears.
    let mut parts = vec![
        keyed("picture", picture(&session.what, busy)),
        keyed(
            "headline",
            center(heading(session.headline(), 20.0))
                .margin(above(24.0))
                .automation_live_setting(AutomationLiveSetting::Polite),
        ),
        keyed(
            "title",
            center(body(session.what.title()))
                .max_lines(2)
                .text_trimming(TextTrimming::CharacterEllipsis)
                .margin(above(4.0)),
        ),
        keyed(
            "status",
            center(status)
                .margin(above(4.0))
                .automation_live_setting(AutomationLiveSetting::Polite),
        ),
        keyed("stop", stop(session, start, send)),
    ];
    if session.rates.elapsed_ms > 0 {
        let clock = center(text(session.rates.clock(), 28.0)).margin(above(16.0));
        parts.insert(3, keyed("clock", clock));
    }
    if session.phase != Phase::Connecting {
        parts.push(keyed("details", details(session, send)));
    }
    let parts = StackPanel::new()
        .keyed_children(parts)
        .vertical_alignment(VerticalAlignment::Center);
    page(parts).into()
}

/// The kind of thing that is sent; a ring turns around it while it has to be
/// waited for.
fn picture(what: &What, busy: bool) -> View {
    let (icon, name) = match what {
        What::Video(_) => (VIDEO, "Video"),
        What::Audio(_) => (MUSIC, "Music"),
        What::Screen(..) => (SCREEN, "Screen"),
    };
    Grid::new()
        .width(112.0)
        .height(112.0)
        .children((
            card("").corner_radius(56.0),
            ProgressRing::new()
                .width(112.0)
                .height(112.0)
                .is_active(busy),
            glyph(icon, 44.0)
                .foreground(ThemeBrush::AccentText)
                .automation_name(name),
        ))
        .into()
}

fn stop(session: &Session, start: &ElementRef, send: &Send) -> View {
    let button = match session.phase {
        Phase::Connecting => Button::new().content("Cancel"),
        _ => action(STOP, "Stop").style(ButtonStyle::Accent),
    };
    button
        .element_ref(start)
        .is_enabled(session.phase != Phase::Stopping)
        .width(200.0)
        .min_height(48.0)
        .margin(above(32.0))
        .horizontal_alignment(HorizontalAlignment::Center)
        .on_click(send.callback(|()| Message::Stop))
        .into()
}

fn details(session: &Session, send: &Send) -> View {
    let r = &session.rates;
    let line = |i: i32, name: &str, value: String| -> [View; 2] {
        [
            quiet(name, 14.0).grid_row(i).into(),
            body(value)
                .grid_row(i)
                .grid_column(1)
                .text_alignment(TextAlignment::Right)
                .into(),
        ]
    };
    let rows = [
        line(0, "Pictures", format!("{:.0} per second", r.fps)),
        line(1, "Data", format!("{:.1} Mbit/s", r.mbit_per_s)),
        line(2, "Skipped", format!("{} in the last second", r.dropped)),
    ];
    Expander::new()
        .horizontal_alignment(HorizontalAlignment::Stretch)
        .horizontal_content_alignment(HorizontalAlignment::Stretch)
        .margin(above(32.0))
        .is_expanded(session.details)
        .on_is_expanded_changed(send.callback(Message::ShowDetails))
        .header("Details")
        .content(
            Grid::new()
                .columns([GridLength::STAR, GridLength::Auto])
                .rows([GridLength::Auto; 3])
                .row_spacing(8.0)
                .children(rows.into_iter().flatten().collect::<Vec<_>>()),
        )
        .into()
}
