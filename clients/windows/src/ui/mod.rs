//! The window: views of the [`State`], with what the user does as
//! [`Message`]s. They keep nothing themselves.

mod home;
mod options;
mod parts;
mod session;
mod share;

use std::path::PathBuf;

use windows_reactor::*;

use crate::app::Message;
use crate::model::{Page, Prompt, State, TITLE};
use crate::settings::Place;
use parts::*;

/// The size of the first run, and the smallest one: half of a small screen,
/// for snapping.
const SIZE: (f64, f64) = (480.0, 600.0);
const SMALLEST: (f64, f64) = (340.0, 420.0);

const ICON: &[u8] = include_bytes!("../../../icons/crabplay.svg");

/// Callbacks to the component that shows the views.
pub type Send = LocalSender<Message>;

/// The whole window. `start` is the control the keyboard starts at on a page
/// that has an obvious one; it stays the same between calls.
pub fn window<C>(state: &State, start: &ElementRef, cx: &mut ViewContext<C>) -> View
where
    C: Component<Message = Message>,
{
    let send = &cx.sender();
    let (width, height) = SIZE;
    let (min_width, min_height) = SMALLEST;
    let mut visuals = WindowVisuals::new()
        .backdrop(SystemBackdrop::Mica)
        .client_size(width, height)
        .constraints(WindowConstraints {
            min_width: Some(min_width),
            min_height: Some(min_height),
            ..Default::default()
        });
    if let Some(p) = state.settings.place {
        visuals = visuals.initial_placement(placement(p));
    }
    cx.window_visuals(visuals);
    cx.window_title(TITLE);

    // Keyed, so that another page is another element and slides in.
    let (key, page) = match (&state.session, state.page) {
        (Some(s), _) => ("session", session::view(s, start, send)),
        (None, Page::Home) => ("home", home::view(state, start, send)),
        (None, Page::Share) => ("share", share::view(state, start, send)),
        (None, Page::Settings) => ("settings", options::view(state, send)),
    };
    let first = start.clone();
    // Nothing can be shared before the list is there.
    cx.use_effect("focus", (key, state.tiles.is_some()), move || {
        let _ = first.request_focus();
        None
    });
    let back = state.session.is_none() && state.page != Page::Home;

    let content = Grid::new()
        .rows([GridLength::Auto, GridLength::STAR])
        .keyed_children([
            keyed("title", title_bar(state, back, send)),
            keyed(
                key,
                Border::new()
                    .grid_row(1)
                    .transitions([ThemeTransition::Entrance])
                    .content(page),
            ),
        ]);
    // With a background, if only a transparent one, files can be dropped
    // everywhere.
    let mut root = Border::new()
        .background(Color::transparent())
        .content(content);
    if back {
        let escape = send.clone();
        root = root.on_preview_key_down(RoutedCallback::new(move |key: KeyEventInfo| {
            key.key == VirtualKey::ESCAPE && escape.send(Message::Go(Page::Home))
        }));
    }
    if let Some(to) = state.ready() {
        let play =
            DragDropAction::new(DragDropOperation::Copy).caption(format!("Play on {}", to.name));
        root = root
            .drop_policy(DragDropPolicy::new().storage_items(play))
            // Only with this one does the window accept what is dragged.
            .on_drag_over(|_: DragKind| ())
            .on_drop(send.callback(|dropped| Message::Dropped(files(dropped))));
    }
    root.content_dialog(dialog(state.prompt.as_ref(), send))
}

fn files(dropped: DroppedData) -> Vec<PathBuf> {
    match dropped {
        DroppedData::StorageItems(items) => items.into_iter().map(|i| i.path.into()).collect(),
        _ => Vec::new(),
    }
}

fn placement(p: Place) -> WindowPlacement {
    WindowPlacement {
        x: p.x,
        y: p.y,
        width: p.width,
        height: p.height,
        maximized: p.maximized,
    }
}

fn title_bar(state: &State, back: bool, send: &Send) -> View {
    let bar = TitleBar::new()
        .title(TITLE)
        .icon(Icon::image_svg(EncodedImage::from_static(ICON)))
        .preferred_height(WindowTitleBarHeight::Tall)
        // It would be lower without the settings button.
        .height(48.0)
        .is_back_button_visible(back)
        .on_back_requested(send.callback(|()| Message::Go(Page::Home)));
    if back || state.session.is_some() {
        return bar.into();
    }
    bar.right_header(
        Button::new()
            .style(ButtonStyle::Subtle)
            .automation_name("Settings")
            .on_click(send.callback(|()| Message::Go(Page::Settings)))
            .content(glyph(SETTINGS, 16.0))
            .tooltip("Settings"),
    )
    .into()
}

/// The dialog that asks for `prompt`; closed without one.
fn dialog(prompt: Option<&Prompt>, send: &Send) -> ContentDialog {
    let dialog = ContentDialog::new()
        .is_open(prompt.is_some())
        .close_button_text("Cancel")
        .default_button(ContentDialogButton::Primary)
        .on_closed(send.callback(|how| Message::Answered(how == ContentDialogResult::Primary)));
    let Some(prompt) = prompt else { return dialog };

    let field = TextBox::new()
        .on_text_changed(send.callback(|text: std::rc::Rc<str>| Message::Typed(text.to_string())));
    let dialog = dialog.is_primary_button_enabled(prompt.complete());
    match prompt {
        Prompt::Pin { receiver, text, .. } => dialog
            .title("Enter the PIN")
            .primary_button_text("Pair")
            .content(column(
                16.0,
                (
                    body(format!(
                        "{receiver} shows a PIN now. You enter it only once."
                    )),
                    // Scaled up: a text box has no font size here.
                    Viewbox::new().height(56.0).content(
                        field
                            .width(150.0)
                            .text(text)
                            .text_alignment(TextAlignment::Center)
                            .automation_name(format!("PIN shown on {receiver}")),
                    ),
                ),
            )),
        Prompt::Address { text } => dialog
            .title("Connect by address")
            .primary_button_text("Add")
            .content(column(
                16.0,
                (
                    body(
                        "The receiver shows its IP address in its network settings. It has to be \
                     reachable from this computer.",
                    ),
                    field
                        .text(text)
                        .placeholder_text("192.168.1.20")
                        .header("IP address"),
                ),
            )),
    }
}
