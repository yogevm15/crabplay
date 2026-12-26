//! Where to, and then what.

use windows_reactor::*;

use super::parts::*;
use super::Send;
use crate::app::Message;
use crate::model::{Notice, Page, Receiver, State};

const FFMPEG: &str = "https://www.gyan.dev/ffmpeg/builds/";

pub fn view(state: &State, start: &ElementRef, send: &Send) -> View {
    let mut above: Vec<View> = Vec::new();
    above.extend(state.notice.as_ref().map(|n| failed(n, send)));
    if !state.ffmpeg {
        above.push(no_ffmpeg());
    }
    let space = if above.is_empty() { 0.0 } else { 12.0 };
    above.push(
        heading("Play on", 20.0)
            .margin(Thickness::new(0.0, space, 0.0, 0.0))
            .into(),
    );
    if let Some(error) = &state.search_error {
        above.push(cannot_search(error, send));
    } else if state.receivers.is_empty() {
        above.push(nothing_yet(state.needs_help(), send));
    }
    if !state.receivers.is_empty() {
        above.push(receivers(state, send));
        above.push(by_address(send));
    }

    Grid::new()
        .rows([GridLength::STAR, GridLength::Auto])
        .children((
            page(column(12.0, above)),
            actions(state, start, send).grid_row(1),
        ))
        .into()
}

fn receivers(state: &State, send: &Send) -> View {
    let items = state.receivers.iter().enumerate().map(|(i, r)| {
        let spoken = [Some(r.name.as_str()), r.note].into_iter().flatten();
        DataItem::new(i, spoken.collect::<Vec<_>>().join(", ")).content(receiver(r, send))
    });
    card(
        ListView::new()
            .selection_mode(ListViewSelectionMode::Single)
            .automation_name("Receivers")
            .items(items)
            .selected_index(state.selected_index())
            .on_selection_changed({
                let send = send.clone();
                move |index: Option<usize>| {
                    if let Some(index) = index {
                        let _ = send.send(Message::Select(index));
                    }
                }
            }),
    )
    .padding(Thickness::new(0.0, 4.0, 0.0, 4.0))
    .into()
}

fn receiver(r: &Receiver, send: &Send) -> View {
    let mut lines: Vec<View> = vec![body(&r.name).into()];
    lines.extend(r.note.map(|n| quiet(n, 12.0).into()));
    let mut parts: Vec<View> = vec![
        glyph(SCREEN, 20.0).into(),
        column(0.0, lines)
            .grid_column(1)
            .vertical_alignment(VerticalAlignment::Center)
            .into(),
    ];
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
    Grid::new()
        .columns([GridLength::Auto, GridLength::STAR, GridLength::Auto])
        .column_spacing(16.0)
        .min_height(52.0)
        .children(parts)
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
    let ready = state.ready().is_some();
    let small = |icon, label| {
        Button::new()
            .is_enabled(ready)
            .horizontal_alignment(HorizontalAlignment::Stretch)
            .min_height(40.0)
            .content(labelled(icon, label))
    };
    Border::new()
        .max_width(COLUMN)
        .padding(Thickness::new(MARGIN, 8.0, MARGIN, MARGIN))
        .content(
            Grid::new()
                .columns([GridLength::STAR, GridLength::STAR])
                .rows([GridLength::Auto, GridLength::Auto])
                .column_spacing(8.0)
                .row_spacing(8.0)
                .children((
                    Button::new()
                        .grid_column_span(2)
                        .element_ref(start)
                        .style(ButtonStyle::Accent)
                        .is_enabled(ready)
                        .horizontal_alignment(HorizontalAlignment::Stretch)
                        .min_height(48.0)
                        .on_click(send.callback(|()| Message::Go(Page::Share)))
                        .content(labelled(SCREEN, "Share screen")),
                    small(VIDEO, "Play a video")
                        .grid_row(1)
                        .on_click(send.callback(|()| Message::PlayVideo)),
                    small(MUSIC, "Play music")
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
        icon.margin(Thickness::new(0.0, 2.0, 0.0, 0.0))
            .vertical_alignment(VerticalAlignment::Top)
            .into(),
        column(
            4.0,
            (
                strong(title).automation_live_setting(AutomationLiveSetting::Assertive),
                body(sentence),
                row(8.0, buttons).margin(Thickness::new(0.0, 8.0, 0.0, 0.0)),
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
