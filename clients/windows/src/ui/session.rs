//! What plays, where, and how it goes.

use crabplay_client::clock;
use windows_reactor::*;

use super::parts::*;
use super::{Links, Send};
use crate::app::Message;
use crate::model::{Phase, Session, State, What};
use crate::player::{self, Player};
use crate::text::{decimal, t, with};

pub fn view(session: &Session, state: &State, links: &Links, send: &Send) -> View {
    let center = |t: TextBlock| t.text_alignment(TextAlignment::Center);
    let loading = session.playing().is_some_and(Player::loading);
    let waiting = session.phase != Phase::Playing || loading || session.is_starting();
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
    ];
    let status = status(session, state);
    if let Some(player) = &session.player {
        parts.push(controls(session, player, state, links, send));
        parts.push(status);
    } else {
        // Everything has its place from the start, also what comes later:
        // nothing may move while it plays.
        let clock = session.clock();
        let clock = text(clock.as_deref().unwrap_or("0:00"), 28.0).opacity(match clock {
            Some(_) => 1.0,
            None => 0.0,
        });
        parts.push(center(clock).margin(above(12.0)).into());
        parts.push(status);
        if session.phase != Phase::Connecting {
            parts.push(details(session, state, send));
        }
    }
    let parts = StackPanel::new()
        .children(parts)
        .margin(above(space_above(state.size.1)));
    page_with_buttons(parts, stop(session, links, send), state, links)
}

/// What controls a file that the receiver plays by itself.
fn controls(session: &Session, player: &Player, state: &State, links: &Links, send: &Send) -> View {
    /// As high as a slider, so that a bar takes its place.
    const HEIGHT: f64 = 32.0;
    // Also after a loss: what has the keyboard keeps it, and Space never gets
    // to the button that stops everything.
    let listens = session.playing().is_some();
    let (position, length) = (player.position(), player.length());
    let end = length.unwrap_or_default().as_secs_f64();
    let now = clock(position);
    let spoken = match length {
        Some(length) => with(&with(t().of_length, &now), &clock(length)),
        None => now.clone(),
    };
    let bar: View = if player.seekable() {
        let slider = Slider::new()
            .maximum(end)
            .value(position.as_secs_f64())
            .is_enabled(listens)
            .automation_name(t().position)
            .automation_help_text(spoken)
            .on_value_changed(send.callback(Message::Drag));
        // A slider says neither that it is held nor that it was released. It
        // lets go of the mouse then; a finger comes pressed and leaves.
        Border::new()
            .on_pointer_entered(send.callback(|pointer: PointerEventInfo| {
                Message::Touching(pointer.is_left_button_pressed)
            }))
            .on_pointer_exited(send.callback(|_: PointerEventInfo| Message::Touching(false)))
            .on_pointer_capture_lost(send.callback(|()| Message::Release))
            .content(slider)
            .into()
    } else {
        let part = if end > 0.0 {
            position.as_secs_f64() / end
        } else {
            0.0
        };
        ProgressBar::new()
            .value(100.0 * part)
            .automation_name(t().position)
            .automation_help_text(spoken)
            .vertical_alignment(VerticalAlignment::Center)
            .into()
    };
    let time = |time: String| quiet(time, 12.0, state.look);
    let mut times: Vec<View> = vec![time(now).into()];
    if let Some(length) = length {
        let length = time(clock(length)).text_alignment(TextAlignment::Right);
        times.push(length.grid_column(1).into());
    }

    let (icon, label) = match player.paused() {
        true => (PLAY, t().play),
        false => (PAUSE, t().pause),
    };
    let pause = Button::new()
        .element_ref(&links.start.control)
        .style(ButtonStyle::Accent)
        .resource_overrides(ResourceOverrides::new().set("ControlCornerRadius", round(48.0)))
        .width(48.0)
        .height(48.0)
        .padding(0.0)
        .is_enabled(listens)
        .automation_name(label)
        .on_click(send.callback(|()| Message::PlayOrPause))
        .content(glyph(icon, 20.0))
        .tooltip(label);
    let skip = |forward| {
        let label = match forward {
            true => t().skip_forward,
            false => t().skip_back,
        };
        let label = with(label, &player::SKIP.as_secs().to_string());
        Button::new()
            .style(ButtonStyle::Subtle)
            .width(40.0)
            .height(40.0)
            .padding(0.0)
            .is_enabled(listens)
            .automation_name(&label)
            .on_click(send.callback(move |()| Message::Skip {
                forward,
                held: false,
            }))
            .content(ten_seconds(forward))
            .tooltip(label)
    };
    let buttons: Vec<View> = match player.seekable() {
        true => vec![skip(false), pause, skip(true)],
        false => vec![pause],
    };
    column(
        0.0,
        (
            Grid::new().height(HEIGHT).children((bar,)),
            Grid::new()
                .columns([GridLength::STAR, GridLength::Auto])
                .children(times),
            row(12.0, buttons)
                .margin(above(8.0))
                .horizontal_alignment(HorizontalAlignment::Center),
        ),
    )
    .margin(above(24.0))
    .into()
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
    const ICON: f64 = 16.0;
    const GAP: f64 = 8.0;
    let words = session.status();
    let look = state.look;
    let text = if session.needs_a_look() {
        body(&words)
    } else {
        quiet(&words, 14.0, look)
    };
    let mut parts: Vec<View> = vec![text
        // A row does not limit what is in it.
        .max_width(item_width(state, f64::INFINITY) - ICON - GAP)
        .text_alignment(TextAlignment::Center)
        .into()];
    let shows_picture = session.phase == Phase::Playing && session.player.is_none();
    // The ring says enough while it starts, and there are two sentences.
    if (shows_picture || session.needs_a_look()) && !session.is_starting() {
        let (icon, tone) = match (session.needs_a_look(), session.troubled()) {
            (_, true) => (WARNING, Tone::Caution),
            (true, _) => (INFO, Tone::Plain),
            _ => (DONE, Tone::Plain),
        };
        let icon = glyph(icon, ICON)
            .foreground(tone_color(tone, look))
            .margin(above(beside(look)))
            .vertical_alignment(VerticalAlignment::Top);
        parts.insert(0, icon.into());
    }
    row(GAP, parts)
        .margin(above(match session.player {
            Some(_) => 16.0,
            None => 4.0,
        }))
        .min_height(2.0 * look.line(14.0))
        .horizontal_alignment(HorizontalAlignment::Center)
        .into()
}

fn stop(session: &Session, links: &Links, send: &Send) -> Button {
    let button = match (session.phase, &session.player) {
        (Phase::Connecting, _) => Button::new().content(t().cancel),
        (_, None) => action(STOP, t().stop).style(ButtonStyle::Accent),
        // There is more to do.
        (_, Some(_)) => action(STOP, t().stop),
    };
    let button = match session.player {
        None => button.element_ref(&links.start.control),
        Some(_) => button,
    };
    button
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
