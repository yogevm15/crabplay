//! Where to, and then what.

use windows_reactor::*;

use super::parts::*;
use super::Send;
use crate::app::Message;
use crate::model::{Notice, Page, Receiver, State};

const FFMPEG: &str = "https://www.gyan.dev/ffmpeg/builds/";

pub fn view(state: &State, start: &ElementRef, send: &Send) -> View {
    // Keyed: the list stays the same one when something appears above it.
    let mut parts = Vec::new();
    if let Some(notice) = &state.notice {
        parts.push(keyed("failed", failed(notice, send)));
    }
    if !state.ffmpeg {
        parts.push(keyed("ffmpeg", no_ffmpeg()));
    }
    let space = if parts.is_empty() { 0.0 } else { 12.0 };
    parts.push(keyed(
        "heading",
        heading("Play on", 20.0).margin(above(space)),
    ));
    if let Some(error) = &state.search_error {
        parts.push(keyed("no search", cannot_search(error, send)));
    } else if state.receivers.is_empty() {
        parts.push(keyed("searching", nothing_yet(state.needs_help(), send)));
    }
    if !state.receivers.is_empty() {
        parts.push(keyed("receivers", receivers(state, send)));
        parts.push(keyed("address", by_address(send)));
    }
    let parts = StackPanel::new().spacing(12.0).keyed_children(parts);

    Grid::new()
        .rows([GridLength::STAR, GridLength::Auto])
        .children((page(parts), actions(state, start, send).grid_row(1)))
        .into()
}

/// A grid of one column: a list view gives its items no names for screen
/// readers here.
fn receivers(state: &State, send: &Send) -> View {
    let width = item_width(state, f64::INFINITY);
    let items = state.receivers.iter().enumerate().map(|(i, r)| {
        let spoken = [Some(r.name.as_str()), r.note].into_iter().flatten();
        keyed(
            i,
            GridViewItem::new()
                .automation_name(spoken.collect::<Vec<_>>().join(", "))
                .content(receiver(r, width, send)),
        )
    });
    let select = send.clone();
    GridView::new()
        .automation_name("Receivers")
        .margin(OVERHANG)
        .keyed_items(items)
        .selected_index(state.selected_index())
        .on_selection_changed(move |index: Option<usize>| {
            if let Some(index) = index {
                let _ = select.send(Message::Select(index));
            }
        })
        .into()
}

/// All in one line: the rows of a grid view are as high as the first one.
fn receiver(r: &Receiver, width: f64, send: &Send) -> View {
    let line = |t: TextBlock| {
        t.text_wrapping(TextWrapping::NoWrap)
            .text_trimming(TextTrimming::CharacterEllipsis)
            .vertical_alignment(VerticalAlignment::Center)
    };
    let mut parts: Vec<View> = vec![
        glyph(SCREEN, 20.0).into(),
        line(body(&r.name)).grid_column(1).into(),
    ];
    if let Some(note) = r.note {
        parts.push(line(quiet(note, 12.0)).grid_column(2).into());
    }
    if r.added {
        parts.push(
            Button::new()
                .grid_column(2)
                .style(ButtonStyle::Subtle)
                .automation_name(format!("Remove {}", r.name))
                .on_click(send.callback(|()| Message::ForgetAddress))
                .content(glyph(CLOSE, 12.0))
                .tooltip("Remove"),
        );
    }
    card(
        Grid::new()
            .columns([GridLength::Auto, GridLength::STAR, GridLength::Auto])
            .column_spacing(16.0)
            .margin(Thickness::new(16.0, 0.0, 12.0, 0.0))
            .min_height(48.0)
            .children(parts),
    )
    .width(width)
    .into()
}

fn by_address(send: &Send) -> View {
    HyperlinkButton::new()
        // Its text lines up with the rest.
        .margin(Thickness::new(-11.0, 0.0, 0.0, 0.0))
        .on_click(send.callback(|()| Message::AskAddress))
        .content("Connect by address")
        .into()
}

/// Searching, and what may keep a receiver from being found.
fn nothing_yet(help: bool, send: &Send) -> View {
    if !help {
        return card(
            column(
                16.0,
                (
                    ProgressRing::new().width(32.0).height(32.0),
                    body("Looking for receivers")
                        .text_alignment(TextAlignment::Center)
                        .automation_live_setting(AutomationLiveSetting::Polite),
                ),
            )
            .margin(40.0),
        )
        .into();
    }
    let tip = |what: &str| {
        Grid::new()
            .columns([GridLength::Auto, GridLength::STAR])
            .column_spacing(8.0)
            .children((body("\u{2022}"), body(what).grid_column(1)))
            .into()
    };
    let tips: [View; 3] = [
        tip("The receiver is switched on, and AirPlay is allowed in its settings."),
        tip("It is in the same network as this computer. Guest networks keep devices apart."),
        tip("No VPN is active on this computer."),
    ];
    card(
        column(
            12.0,
            (
                row(
                    12.0,
                    (
                        ProgressRing::new().width(16.0).height(16.0),
                        strong("No receiver found yet")
                            .automation_live_setting(AutomationLiveSetting::Polite),
                    ),
                ),
                body("The search goes on. Check that:"),
                column(8.0, tips),
                Button::new()
                    .on_click(send.callback(|()| Message::AskAddress))
                    .content("Connect by address"),
            ),
        )
        .margin(16.0),
    )
    .into()
}

fn cannot_search(error: &str, send: &Send) -> View {
    let connect = Button::new()
        .on_click(send.callback(|()| Message::AskAddress))
        .content("Connect by address");
    message(
        (WARNING, false),
        "Receivers cannot be searched for",
        error,
        vec![connect.into()],
        None,
    )
}

/// What to send. Always in the same place, whatever is above.
fn actions(state: &State, start: &ElementRef, send: &Send) -> Border {
    let button = |icon, label, height| {
        action(icon, label)
            .is_enabled(state.ready().is_some())
            .horizontal_alignment(HorizontalAlignment::Stretch)
            .min_height(height)
    };
    centered(
        Grid::new()
            .columns([GridLength::STAR, GridLength::STAR])
            .rows([GridLength::Auto, GridLength::Auto])
            .column_spacing(8.0)
            .row_spacing(8.0)
            .children((
                button(SCREEN, "Share screen", 48.0)
                    .grid_column_span(2)
                    .style(ButtonStyle::Accent)
                    .element_ref(start)
                    .on_click(send.callback(|()| Message::Go(Page::Share))),
                button(VIDEO, "Play a video", 40.0)
                    .grid_row(1)
                    .on_click(send.callback(|()| Message::PlayVideo)),
                button(MUSIC, "Play music", 40.0)
                    .grid_row(1)
                    .grid_column(1)
                    .on_click(send.callback(|()| Message::PlayMusic)),
            )),
    )
}

fn no_ffmpeg() -> View {
    let get = HyperlinkButton::new()
        .margin(Thickness::new(-11.0, 0.0, 0.0, 0.0))
        .navigate_uri(FFMPEG)
        .expect("a valid address")
        .content("Get ffmpeg");
    message(
        (WARNING, false),
        "ffmpeg is missing",
        "CrabPlay needs it to play and share. Put ffmpeg.exe and ffprobe.exe next to CrabPlay, or \
         install it and start CrabPlay again.",
        vec![get.into()],
        None,
    )
}

/// Why the last session is over.
fn failed(notice: &Notice, send: &Send) -> View {
    let failure = &notice.failure;
    let broke = !failure.detail.is_empty();
    let mut buttons: Vec<View> = vec![Button::new()
        .on_click(send.callback(|()| Message::Retry))
        .content(if broke { "Try again" } else { "Start again" })
        .into()];
    if broke {
        let show = !notice.details;
        buttons.push(
            HyperlinkButton::new()
                .on_click({
                    let send = send.clone();
                    move || _ = send.send(Message::ShowFailure(show))
                })
                .content(if show { "Details" } else { "Hide details" })
                .into(),
        );
    }
    let mut lines = vec![message(
        (if broke { ERROR } else { INFO }, broke),
        &failure.title,
        &failure.hint,
        buttons,
        Some(send),
    )];
    if notice.details {
        lines.push(details(&failure.detail, send));
    }
    column(4.0, lines).into()
}

fn details(detail: &str, send: &Send) -> View {
    card(
        column(
            8.0,
            (
                text(detail, 12.0)
                    .font_family("Cascadia Mono, Consolas")
                    .is_text_selection_enabled(true),
                Button::new()
                    .on_click(send.callback(|()| Message::CopyFailure))
                    .content("Copy"),
            ),
        )
        .margin(16.0),
    )
    .into()
}

/// Like an InfoBar, which has no buttons here: an icon, a title, a sentence
/// and what to do. `closing`: it can be dismissed.
fn message(
    (icon, critical): (&str, bool),
    title: &str,
    sentence: &str,
    buttons: Vec<View>,
    closing: Option<&Send>,
) -> View {
    let mut icon = glyph(icon, 16.0);
    let mut background = ThemeBrush::CardBackground;
    if critical {
        icon = icon.foreground(ThemeBrush::SystemCritical);
        background = ThemeBrush::SystemCriticalBackground;
    }
    let mut parts: Vec<View> = vec![
        icon.margin(above(2.0))
            .vertical_alignment(VerticalAlignment::Top)
            .into(),
        column(
            4.0,
            (
                strong(title).automation_live_setting(AutomationLiveSetting::Assertive),
                body(sentence),
                row(8.0, buttons).margin(above(8.0)),
            ),
        )
        .grid_column(1)
        .into(),
    ];
    if let Some(send) = closing {
        parts.push(
            Button::new()
                .grid_column(2)
                .style(ButtonStyle::Subtle)
                .vertical_alignment(VerticalAlignment::Top)
                .automation_name("Dismiss")
                .on_click(send.callback(|()| Message::Dismiss))
                .content(glyph(CLOSE, 12.0))
                .into(),
        );
    }
    card(
        Grid::new()
            .columns([GridLength::Auto, GridLength::STAR, GridLength::Auto])
            .column_spacing(12.0)
            .margin(16.0)
            .children(parts),
    )
    .background(background)
    .into()
}
