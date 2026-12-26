//! Where to, and then what.

use windows_reactor::*;

use super::parts::*;
use super::{Links, Send};
use crate::app::Message;
use crate::model::{Ffmpeg, Look, Note, Notice, Page, Receiver, State};
use crate::text::{t, with};

const FFMPEG: &str = "https://ffmpeg.org/download.html#build-windows";

/// The height of a receiver in the list.
const ROW: f64 = 48.0;

pub fn view(state: &State, links: &Links, send: &Send) -> View {
    // Keyed: the list stays the same one when something appears above it.
    let mut parts = Vec::new();
    if let Some(notice) = &state.notice {
        parts.push(keyed("failed", failed(notice, state.look, links, send)));
    }
    if let Some(message) = no_ffmpeg(state, links, send) {
        parts.push(keyed("ffmpeg", message));
    }
    let space = if parts.is_empty() { 0.0 } else { 12.0 };
    parts.push(keyed(
        "heading",
        top(state, links, send).margin(above(space)),
    ));
    if !state.receivers.is_empty() {
        parts.push(keyed("receivers", receivers(state, send)));
    }
    if let Some(error) = &state.search_error {
        parts.push(keyed("no search", cannot_search(error, state.look)));
    } else if state.needs_help() {
        parts.push(keyed("help", help(state)));
    } else if state.is_searching() {
        parts.push(keyed("searching", searching(state.receivers.is_empty())));
    }
    let parts = StackPanel::new().spacing(12.0).keyed_children(parts);
    page_with_buttons(parts, actions(state, links, send), state, links)
}

/// Where on the page the chosen receiver ends, unless something more important
/// is above the list.
pub fn chosen_ends(state: &State) -> Option<f64> {
    /// The heading and the margin around the page; the borders and the gap of
    /// a row.
    const ABOVE: f64 = 56.0;
    const BETWEEN: f64 = 6.0;
    let free = state.notice.is_none() && state.ffmpeg == Ffmpeg::Ready;
    let index = state.chosen_index().filter(|_| free)?;
    Some(ABOVE + (index + 1) as f64 * (ROW + BETWEEN))
}

/// What on the page the keyboard starts at.
#[derive(PartialEq)]
enum Start {
    Notice,
    Ffmpeg,
    Share,
    Address,
}

fn start(state: &State) -> Start {
    if state.notice.is_some() {
        Start::Notice
    } else if matches!(state.ffmpeg, Ffmpeg::Missing | Ffmpeg::Failed { .. }) {
        Start::Ffmpeg
    } else if state.ready().is_some() {
        Start::Share
    } else {
        Start::Address
    }
}

/// The heading, and the way to a receiver that is not in the list.
fn top(state: &State, links: &Links, send: &Send) -> Grid {
    let undecided = state.chosen.is_none() && !state.receivers.is_empty();
    let mut address = HyperlinkButton::new()
        .grid_column(1)
        .horizontal_alignment(HorizontalAlignment::Right)
        // Its text ends where the list does.
        .margin(Thickness::new(0.0, 0.0, -11.0, 0.0))
        .on_click(send.callback(|()| Message::AskAddress))
        .content(body(t().connect_by_address).text_alignment(TextAlignment::Right));
    if start(state) == Start::Address {
        address = address.element_ref(&links.start.control);
    }
    let title = if undecided {
        t().choose_where
    } else {
        t().play_on
    };
    Grid::new()
        .columns([GridLength::Auto, GridLength::STAR])
        .column_spacing(8.0)
        .children((
            heading(title, 20.0).vertical_alignment(VerticalAlignment::Center),
            address,
        ))
}

/// A grid of one column: a list view gives its items no names for screen
/// readers here.
fn receivers(state: &State, send: &Send) -> View {
    let width = item_width(state, f64::INFINITY);
    let items = state.receivers.iter().map(|r| {
        let note = r.note.as_ref().map(Note::text);
        let spoken = [Some(r.name.as_str()), note].into_iter().flatten();
        keyed(
            r.id.as_str(),
            GridViewItem::new()
                .automation_name(spoken.collect::<Vec<_>>().join(", "))
                .is_enabled(r.usable())
                .content(receiver(r, state.look, width, send)),
        )
    });
    let select = send.clone();
    GridView::new()
        .automation_name(t().receivers)
        .margin(OVERHANG)
        .keyed_items(items)
        .selected_index(state.chosen_index())
        .on_selection_changed(move |index: Option<usize>| {
            if let Some(index) = index {
                let _ = select.send(Message::Select(index));
            }
        })
        .into()
}

/// All in one line: the rows of a grid view are as high as the first one.
fn receiver(r: &Receiver, look: Look, width: f64, send: &Send) -> View {
    let mut parts: Vec<View> = vec![
        glyph(SCREEN, 20.0).into(),
        line(body(&r.name)).grid_column(1).tooltip(&*r.name),
    ];
    if let Some(note) = &r.note {
        parts.push(line(quiet(note.text(), 12.0, look)).grid_column(2).into());
    }
    if r.note == Some(Note::Added) {
        let id = r.id.clone();
        parts.push(
            Button::new()
                .grid_column(3)
                .style(ButtonStyle::Subtle)
                .automation_name(with(t().remove_named, &r.name))
                .on_click(send.callback(move |()| Message::Forget(id.clone())))
                .content(glyph(CLOSE, 12.0))
                .tooltip(t().remove),
        );
    }
    card(
        Grid::new()
            .columns([
                GridLength::Auto,
                GridLength::STAR,
                GridLength::Auto,
                GridLength::Auto,
            ])
            .column_spacing(12.0)
            .margin(Thickness::new(16.0, 0.0, 8.0, 0.0))
            .min_height(ROW)
            .children(parts),
    )
    .opacity(if r.usable() { 1.0 } else { 0.6 })
    .width(width)
    .into()
}

fn searching(alone: bool) -> View {
    let ring = |size| ProgressRing::new().width(size).height(size);
    if alone {
        let text = body(t().searching).text_alignment(TextAlignment::Center);
        card(column(16.0, (ring(32.0), text)).margin(40.0)).into()
    } else {
        row(12.0, (ring(16.0), body(t().searching)))
            .margin(Thickness::new(16.0, 8.0, 0.0, 0.0))
            .into()
    }
}

/// What may keep a receiver from being found, while the search goes on.
fn help(state: &State) -> View {
    let tip = |what: &str| {
        Grid::new()
            .columns([GridLength::Auto, GridLength::STAR])
            .column_spacing(8.0)
            .children((body("\u{2022}"), body(what).grid_column(1)))
            .into()
    };
    let tips: [View; 3] = [
        tip(t().tip_receiver),
        tip(t().tip_network),
        tip(t().tip_vpn),
    ];
    card(
        Grid::new()
            .columns([GridLength::Auto, GridLength::STAR])
            .column_spacing(12.0)
            .margin(16.0)
            .children((
                ProgressRing::new()
                    .width(16.0)
                    .height(16.0)
                    .margin(above(beside(state.look)))
                    .vertical_alignment(VerticalAlignment::Top),
                column(
                    8.0,
                    (
                        strong(state.nothing_found()),
                        body(t().still_looking),
                        column(4.0, tips),
                    ),
                )
                .grid_column(1),
            )),
    )
    .into()
}

fn cannot_search(error: &str, look: Look) -> View {
    message(Tone::Caution, look, t().cannot_search, error, None, None)
}

/// What to send. Always in the same place, whatever is above.
fn actions(state: &State, links: &Links, send: &Send) -> Grid {
    let button = |icon, label, height| {
        action(icon, label)
            .is_enabled(state.ready().is_some())
            .horizontal_alignment(HorizontalAlignment::Stretch)
            .min_height(height)
    };
    let mut share = button(SCREEN, t().share_screen, 48.0)
        .grid_column_span(2)
        .style(ButtonStyle::Accent)
        .on_click(send.callback(|()| Message::Go(Page::Share)));
    if start(state) == Start::Share {
        share = share.element_ref(&links.start.control);
    }
    Grid::new()
        .columns([GridLength::STAR, GridLength::STAR])
        .rows([GridLength::Auto, GridLength::Auto])
        .column_spacing(8.0)
        .row_spacing(8.0)
        .children((
            share,
            button(VIDEO, t().play_video, 40.0)
                .grid_row(1)
                .on_click(send.callback(|()| Message::PlayVideo)),
            button(MUSIC, t().play_music, 40.0)
                .grid_row(1)
                .grid_column(1)
                .on_click(send.callback(|()| Message::PlayMusic)),
        ))
}

fn no_ffmpeg(state: &State, links: &Links, send: &Send) -> Option<View> {
    let install = |label: &str| {
        let button = Button::new()
            .style(ButtonStyle::Accent)
            .on_click(send.callback(|()| Message::InstallFfmpeg))
            .content(label);
        if start(state) == Start::Ffmpeg {
            button.element_ref(&links.start.control)
        } else {
            button
        }
    };
    let (title, sentence, buttons) = match &state.ffmpeg {
        Ffmpeg::Ready => return None,
        Ffmpeg::Missing => {
            let buttons = row(8.0, (install(t().ffmpeg_install),));
            (t().ffmpeg_needed, t().ffmpeg_why, buttons)
        }
        Ffmpeg::Installing => {
            let bar = ProgressBar::new().is_indeterminate(true);
            (t().ffmpeg_installing, t().ffmpeg_wait, column(0.0, (bar,)))
        }
        Ffmpeg::Failed { details, .. } => {
            let by_hand = HyperlinkButton::new()
                .navigate_uri(FFMPEG)
                .expect("a valid address")
                .content(t().ffmpeg_download);
            let buttons = row(
                8.0,
                (install(t().try_again), by_hand, toggle(*details, send)),
            );
            (t().ffmpeg_failed, t().ffmpeg_by_hand, buttons)
        }
    };
    let tone = match state.ffmpeg {
        Ffmpeg::Installing => Tone::Plain,
        _ => Tone::Caution,
    };
    let message = message(tone, state.look, title, sentence, Some(buttons), None);
    Some(match &state.ffmpeg {
        Ffmpeg::Failed { why, details: true } => column(4.0, (message, details(why, send))).into(),
        _ => message,
    })
}

/// Why the last session is over.
fn failed(notice: &Notice, look: Look, links: &Links, send: &Send) -> View {
    let again = if notice.error {
        t().try_again
    } else {
        t().start_again
    };
    let again = Button::new()
        .element_ref(&links.start.control)
        .on_click(send.callback(|()| Message::Retry))
        .content(again);
    let mut buttons: Vec<View> = vec![again.into()];
    if !notice.detail.is_empty() {
        buttons.push(toggle(notice.details, send).into());
    }
    let tone = if notice.error {
        Tone::Critical
    } else {
        Tone::Plain
    };
    let mut lines = vec![message(
        tone,
        look,
        &notice.title,
        notice.hint,
        Some(row(8.0, buttons)),
        Some(send),
    )];
    if notice.details {
        lines.push(details(&notice.detail, send));
    }
    column(4.0, lines).into()
}

fn toggle(shown: bool, send: &Send) -> HyperlinkButton {
    let label = if shown { t().hide_details } else { t().details };
    HyperlinkButton::new()
        .on_click(send.callback(move |()| Message::ShowFailure(!shown)))
        .content(label)
}

fn details(detail: &str, send: &Send) -> View {
    let text = text(detail, 12.0)
        .font_family("Cascadia Mono, Consolas")
        .is_text_selection_enabled(true);
    card(
        column(
            8.0,
            (
                ScrollViewer::new().max_height(96.0).content(text),
                Button::new()
                    .on_click(send.callback(|()| Message::CopyFailure))
                    .content(t().copy),
            ),
        )
        .margin(16.0),
    )
    .into()
}

/// Like an InfoBar, which has no buttons here: an icon, a title, a sentence
/// and what to do. `closing`: it can be dismissed.
fn message(
    tone: Tone,
    look: Look,
    title: &str,
    sentence: &str,
    buttons: Option<StackPanel>,
    closing: Option<&Send>,
) -> View {
    let icon = match tone {
        Tone::Plain => INFO,
        Tone::Caution => WARNING,
        Tone::Critical => ERROR,
    };
    let mut lines: Vec<View> = vec![strong(title).into(), body(sentence).into()];
    if let Some(buttons) = buttons {
        lines.push(buttons.margin(above(8.0)).into());
    }
    let mut parts: Vec<View> = vec![
        glyph(icon, 16.0)
            .foreground(tone_color(tone, look))
            .margin(above(beside(look)))
            .vertical_alignment(VerticalAlignment::Top)
            .into(),
        column(4.0, lines).grid_column(1).into(),
    ];
    if let Some(send) = closing {
        parts.push(
            Button::new()
                .grid_column(2)
                .style(ButtonStyle::Subtle)
                .vertical_alignment(VerticalAlignment::Top)
                // In the corner, with its icon in line with the title.
                .margin(Thickness::new(0.0, -6.0, -8.0, 0.0))
                .automation_name(t().dismiss)
                .on_click(send.callback(|()| Message::Dismiss))
                .content(glyph(CLOSE, 12.0))
                .tooltip(t().dismiss),
        );
    }
    card(
        Grid::new()
            .columns([GridLength::Auto, GridLength::STAR, GridLength::Auto])
            .column_spacing(12.0)
            .margin(16.0)
            .children(parts),
    )
    .background(tone_background(tone, look))
    .into()
}
