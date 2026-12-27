//! Where to, and then what.

use crabplay_client::clock;
use crabplay_core::{Kind, Protocol};
use windows_reactor::*;

use super::parts::*;
use super::{Links, Send};
use crate::app::Message;
use crate::model::{Ffmpeg, Look, Notice, Remedy, State};
use crate::receiver::Receiver;
use crate::text::{t, with};

const FFMPEG: &str = "https://ffmpeg.org/download.html#build-windows";
/// The page of Windows' own security settings with the firewall.
const FIREWALL: &str = "windowsdefender://network/";

/// The height of a receiver in the list: a name with a note below it.
fn row_height(look: Look) -> f64 {
    look.line(14.0) + look.line(12.0) + 21.0
}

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
    parts.push(keyed("nearby", nearby(state, send)));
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
    Some(ABOVE + (index + 1) as f64 * (row_height(state.look) + BETWEEN))
}

/// What on the page the keyboard starts at.
#[derive(PartialEq)]
enum Start {
    Notice,
    Ffmpeg,
    Send(Kind),
    Address,
}

fn start(state: &State) -> Start {
    if state.notice.is_some() {
        Start::Notice
    } else if matches!(state.ffmpeg, Ffmpeg::Missing | Ffmpeg::Failed { .. }) {
        Start::Ffmpeg
    } else if let Some(kind) = state.first_kind() {
        Start::Send(kind)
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
        let spoken = [Some(r.name.clone()), r.about()].into_iter().flatten();
        keyed(
            r.id(),
            GridViewItem::new()
                .automation_name(spoken.collect::<Vec<_>>().join(", "))
                // The way back from a method that does not work stays open.
                .is_enabled(r.usable() || several(r))
                .content(receiver(r, state.look, width, send)),
        )
    });
    let select = send.clone();
    GridView::new()
        .automation_name(t().receivers)
        // A grid view keeps some room below, too.
        .margin(Thickness {
            bottom: -14.0,
            ..OVERHANG
        })
        .keyed_items(items)
        .selected_index(state.chosen_index())
        .on_selection_changed(move |index: Option<usize>| {
            if let Some(index) = index {
                let _ = select.send(Message::Select(index));
            }
        })
        .into()
}

/// Whether there is a choice of how to reach it.
fn several(r: &Receiver) -> bool {
    r.methods().len() > 1
}

/// Every row has room for a note: those of a grid view are as high as the first
/// one.
fn receiver(r: &Receiver, look: Look, width: f64, send: &Send) -> View {
    let icon = if r.music_only() { SPEAKER } else { SCREEN };
    let mut words: Vec<View> = vec![line(body(&r.name)).tooltip(&*r.name)];
    if let Some(about) = r.about() {
        words.push(line(quiet(&about, 12.0, look)).tooltip(about));
    }
    let mut buttons: Vec<View> = Vec::new();
    if several(r) {
        buttons.push(options(r, look, send));
    }
    if r.added {
        let id = r.id().to_owned();
        buttons.push(
            Button::new()
                .style(ButtonStyle::Subtle)
                .automation_name(with(t().remove_named, &r.name))
                .on_click(send.callback(move |()| Message::Forget(id.clone())))
                .content(glyph(CLOSE, 12.0))
                .tooltip(t().remove),
        );
    }
    let center = VerticalAlignment::Center;
    card(
        Grid::new()
            .columns([GridLength::Auto, GridLength::STAR, GridLength::Auto])
            .column_spacing(12.0)
            .margin(Thickness::new(16.0, 0.0, 8.0, 0.0))
            .min_height(row_height(look))
            .children((
                glyph(icon, 20.0),
                column(1.0, words).grid_column(1).vertical_alignment(center),
                row(0.0, buttons).grid_column(2).vertical_alignment(center),
            )),
    )
    .opacity(if r.usable() { 1.0 } else { 0.6 })
    .width(width)
    .into()
}

/// The button for how to reach a receiver.
fn options(r: &Receiver, look: Look, send: &Send) -> View {
    let ask = with(t().how_to_connect, &r.name);
    let choice = |method: Option<Protocol>| {
        let name = method.map_or(t().automatic_best.to_owned(), |m| m.to_string());
        let about = r.trade_off(method);
        let (id, send) = (r.id().to_owned(), send.clone());
        RadioButton::new()
            .group_name(r.id())
            .is_checked(r.method == method)
            .automation_name(format!("{name}. {about}"))
            .on_checked(move |_: Option<bool>| {
                let _ = send.send(Message::ChooseMethod(id.clone(), method));
            })
            .content(column(1.0, (body(&name), quiet(about, 12.0, look))))
            .into()
    };
    let methods = r.methods().into_iter().map(Some);
    let choices: Vec<View> = [None].into_iter().chain(methods).map(choice).collect();
    let choices = column(12.0, (strong(&ask), column(8.0, choices))).max_width(300.0);
    Button::new()
        .style(ButtonStyle::Subtle)
        .automation_name(ask)
        .content(glyph(MORE, 16.0))
        .tooltip(t().more_options)
        .flyout_with(
            // Styled for the direction of the text.
            Flyout::rich(Border::new().content(choices))
                .placement(FlyoutPlacement::BottomEdgeAlignedRight),
        )
}

/// The way to Windows' own wireless displays: it lets no program send to those
/// that are not on the network.
fn nearby(state: &State, send: &Send) -> View {
    let (about, text) = match state.nearby_failed {
        true => (t().nearby_failed, strong(t().nearby_failed).font_size(12.0)),
        false => (t().nearby_about, quiet(t().nearby_about, 12.0, state.look)),
    };
    let center = VerticalAlignment::Center;
    Button::new()
        .style(ButtonStyle::Subtle)
        .automation_name(format!("{}. {about}", t().nearby))
        .horizontal_alignment(HorizontalAlignment::Stretch)
        .horizontal_content_alignment(HorizontalAlignment::Stretch)
        // Its icons are in line with those of the list.
        .padding(Thickness::new(16.0, 8.0, 21.0, 8.0))
        .on_click(send.callback(|()| Message::Nearby))
        .content(
            Grid::new()
                .columns([GridLength::Auto, GridLength::STAR, GridLength::Auto])
                .column_spacing(12.0)
                .children((
                    glyph(NEARBY, 20.0).vertical_alignment(center),
                    column(1.0, (body(t().nearby), text)).grid_column(1),
                    glyph(LEAVE, 14.0).grid_column(2).vertical_alignment(center),
                )),
        )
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
fn actions(state: &State, links: &Links, send: &Send) -> StackPanel {
    let button = |kind, height| {
        let (icon, label) = match kind {
            Kind::Screen => (SCREEN, t().share_screen),
            Kind::Video => (VIDEO, t().play_video),
            Kind::Audio => (MUSIC, t().play_music),
        };
        let button = action(icon, label)
            .is_enabled(state.ready_for(kind).is_some())
            .horizontal_alignment(HorizontalAlignment::Stretch)
            .min_height(height)
            .on_click(send.callback(move |()| Message::send(kind)));
        match start(state) == Start::Send(kind) {
            true => button.element_ref(&links.start.control),
            false => button,
        }
    };
    let buttons = Grid::new()
        .columns([GridLength::STAR, GridLength::STAR])
        .rows([GridLength::Auto, GridLength::Auto])
        .column_spacing(8.0)
        .row_spacing(8.0)
        .children((
            button(Kind::Screen, 48.0)
                .grid_column_span(2)
                .style(ButtonStyle::Accent),
            button(Kind::Video, 40.0).grid_row(1),
            button(Kind::Audio, 40.0).grid_row(1).grid_column(1),
        ));
    let mut parts: Vec<View> = Vec::new();
    if let Some(why) = state.limit() {
        let why = quiet(why, 12.0, state.look).text_alignment(TextAlignment::Center);
        parts.push(why.into());
    }
    parts.push(buttons.into());
    column(12.0, parts)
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
            let hyperlinks = vec![by_hand.into(), toggle(*details, send).into()];
            let buttons = to_do(vec![install(t().try_again).into()], hyperlinks, false);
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
    let again = match notice.place {
        Some(place) => with(t().continue_at, &clock(place)),
        None => again.to_owned(),
    };
    // Two that long do not fit beside each other into a narrow window.
    let stacked = notice.place.is_some() && notice.remedies.len() > 1;
    let button = |label: &str, message: fn() -> Message| {
        Button::new()
            .horizontal_alignment(HorizontalAlignment::Stretch)
            .on_click(send.callback(move |()| message()))
            .content(label)
    };
    let mut buttons: Vec<Button> = notice
        .remedies
        .iter()
        .map(|remedy| match remedy {
            Remedy::Again => button(&again, || Message::Retry),
            Remedy::Automatic => button(t().try_automatic, || Message::TryAutomatic),
            Remedy::AnotherFile => button(t().another_file, || Message::AnotherFile),
        })
        .collect();
    if buttons.is_empty() {
        buttons.push(button(t().dismiss, || Message::Dismiss));
    }
    let first = buttons.remove(0).element_ref(&links.start.control);
    let buttons = [first].into_iter().chain(buttons).map(Into::into).collect();
    let mut hyperlinks: Vec<View> = Vec::new();
    if notice.blocked {
        let settings = HyperlinkButton::new()
            .navigate_uri(FIREWALL)
            .expect("a valid address")
            .content(t().firewall_settings);
        hyperlinks.push(settings.into());
    }
    if !notice.detail.is_empty() {
        hyperlinks.push(toggle(notice.details, send).into());
    }
    let actions = to_do(buttons, hyperlinks, stacked);
    let tone = if notice.error {
        Tone::Critical
    } else {
        Tone::Plain
    };
    let mut lines = vec![message(
        tone,
        look,
        &notice.title,
        &notice.hint,
        Some(actions),
        Some(send),
    )];
    if notice.details {
        lines.push(details(&notice.detail, send));
    }
    column(4.0, lines).into()
}

/// The buttons of a message, and the links beside or below them: more than two
/// in a row do not fit into a narrow window. `stacked`: the buttons are below
/// each other, too, as wide as the widest if they stretch.
fn to_do(mut buttons: Vec<View>, mut hyperlinks: Vec<View>, stacked: bool) -> StackPanel {
    if !stacked && buttons.len() + hyperlinks.len() <= 2 {
        buttons.append(&mut hyperlinks);
    }
    let buttons = match stacked {
        true => column(8.0, buttons).horizontal_alignment(HorizontalAlignment::Left),
        false => row(8.0, buttons),
    };
    let mut lines: Vec<View> = vec![buttons.into()];
    if !hyperlinks.is_empty() {
        // Their text begins where the sentence does.
        let left = Thickness::new(-11.0, 0.0, 0.0, 0.0);
        lines.push(row(0.0, hyperlinks).margin(left).into());
    }
    column(4.0, lines)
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
    let mut lines: Vec<View> = vec![body(sentence).into()];
    if let Some(buttons) = buttons {
        lines.push(buttons.margin(above(8.0)).into());
    }
    let mut parts: Vec<View> = vec![
        glyph(icon, 16.0)
            .foreground(tone_color(tone, look))
            .margin(above(beside(look)))
            .vertical_alignment(VerticalAlignment::Top)
            .into(),
        strong(title).grid_column(1).into(),
        // Also below the button in the corner: the window may be narrow.
        column(4.0, lines)
            .grid_row(1)
            .grid_column(1)
            .grid_column_span(2)
            .margin(above(4.0))
            .into(),
    ];
    if let Some(send) = closing {
        parts.push(
            Button::new()
                .grid_column(2)
                .style(ButtonStyle::Subtle)
                .vertical_alignment(VerticalAlignment::Top)
                // In the corner, with its icon in line with the title, whose
                // row it does not make higher.
                .margin(Thickness::new(0.0, -6.0, -8.0, -12.0))
                .automation_name(t().dismiss)
                .on_click(send.callback(|()| Message::Dismiss))
                .content(glyph(CLOSE, 12.0))
                .tooltip(t().dismiss),
        );
    }
    card(
        Grid::new()
            .columns([GridLength::Auto, GridLength::STAR, GridLength::Auto])
            .rows([GridLength::Auto, GridLength::Auto])
            .column_spacing(12.0)
            .margin(16.0)
            .children(parts),
    )
    .background(tone_background(tone, look))
    .into()
}
