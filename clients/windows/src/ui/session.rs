//! What plays, where, and how it goes.

use windows_reactor::*;

use super::parts::*;
use super::Send;
use crate::app::Message;
use crate::model::{Phase, Session, What};

pub fn view(session: &Session, start: &ElementRef, send: &Send) -> View {
    let busy = session.phase != Phase::Playing;
    let center = |t: TextBlock| t.text_alignment(TextAlignment::Center);
    let clock = if session.rates.elapsed_ms > 0 {
        session.rates.clock()
    } else {
        String::new()
    };
    let content = column(
        0.0,
        (
            picture(&session.what, busy),
            center(heading(session.headline(), 20.0))
                .margin(Thickness::new(0.0, 24.0, 0.0, 0.0))
                .automation_live_setting(AutomationLiveSetting::Polite),
            center(body(session.what.title()))
                .max_lines(2)
                .text_trimming(TextTrimming::CharacterEllipsis)
                .margin(Thickness::new(0.0, 4.0, 0.0, 0.0)),
            center(text(clock, 28.0))
                .margin(Thickness::new(0.0, 16.0, 0.0, 0.0))
                .automation_name("Elapsed time"),
            health(session),
            stop(session, start, send),
            details(session, send),
        ),
    );
    page(content.vertical_alignment(VerticalAlignment::Center)).into()
}

/// The kind of thing that is sent; a ring turns around it while it has to be
/// waited for.
fn picture(what: &What, busy: bool) -> View {
    let icon = match what {
        What::Video(_) => VIDEO,
        What::Audio(_) => MUSIC,
        What::Screen(..) => SCREEN,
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
            glyph(icon, 44.0).foreground(ThemeBrush::AccentText),
        ))
        .into()
}

fn health(session: &Session) -> View {
    let mut line: Vec<View> = Vec::new();
    if session.slow() {
        line.push(glyph(WARNING, 16.0).into());
    }
    line.push(
        quiet(session.status(), 14.0)
            .text_alignment(TextAlignment::Center)
            .automation_live_setting(AutomationLiveSetting::Polite)
            .into(),
    );
    row(8.0, line)
        .horizontal_alignment(HorizontalAlignment::Center)
        .margin(Thickness::new(0.0, 4.0, 0.0, 0.0))
        .into()
}

fn stop(session: &Session, start: &ElementRef, send: &Send) -> View {
    let label = match session.phase {
        Phase::Connecting => "Cancel",
        _ => "Stop",
    };
    let button = Button::new()
        .element_ref(start)
        .is_enabled(session.phase != Phase::Stopping)
        .width(200.0)
        .height(48.0)
        .margin(Thickness::new(0.0, 32.0, 0.0, 0.0))
        .horizontal_alignment(HorizontalAlignment::Center)
        .on_click(send.callback(|()| Message::Stop));
    if session.phase == Phase::Connecting {
        return button.content(label).into();
    }
    button
        .style(ButtonStyle::Accent)
        .content(labelled(STOP, label))
        .into()
}

fn details(session: &Session, send: &Send) -> View {
    if session.phase == Phase::Connecting {
        return Grid::new().into();
    }
    let r = &session.rates;
    let line = |i: i32, name: &str, value: String| -> [View; 2] {
        [
            quiet(name, 14.0).grid_row(i).into(),
            body(value).grid_row(i).grid_column(1).into(),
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
        .margin(Thickness::new(0.0, 32.0, 0.0, 0.0))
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
