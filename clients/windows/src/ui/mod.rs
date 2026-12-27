//! The window: views of the [`State`], with what the user does as
//! [`Message`]s. They keep nothing themselves.

mod home;
mod options;
mod parts;
mod session;
mod share;

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;

use windows_reactor::*;

use crate::app::Message;
use crate::model::{Announcement, Page, Prompt, Session, State, TITLE};
use crate::player::Player;
use crate::settings::Place;
use crate::text::{self, t, with};
use parts::*;

/// The size of the first run, and the smallest one: half of a small screen,
/// for snapping.
const SIZE: (f64, f64) = (480.0, 640.0);
const SMALLEST: (f64, f64) = (340.0, 420.0);

const ICON: &[u8] = include_bytes!("../../../icons/crabplay.svg");

/// Callbacks to the component that shows the views.
pub type Send = LocalSender<Message>;

/// The controls that the app does something to by itself. They stay the same
/// between views, whatever they point at.
pub struct Links {
    start: Start,
    list: Scroll,
    _watching: ElementObservation,
}

/// The control where the keyboard starts. Announcements come from there, too:
/// every page that has any has one.
#[derive(Clone, Default)]
struct Start {
    control: ElementRef,
    /// The page around it, which shows no frame when it has the keyboard.
    page: ElementRef,
    /// The keyboard goes to the page.
    quietly: Rc<Cell<bool>>,
    /// It does not have the keyboard yet: what is on a new page takes it, and
    /// is heard, only after the page was laid out.
    waits: Rc<Cell<bool>>,
    /// What to say then.
    unsaid: Rc<RefCell<Option<Announcement>>>,
}

impl Start {
    fn focus(&self, quietly: bool) {
        self.quietly.set(quietly);
        self.waits.set(true);
        self.laid_out();
    }

    /// Something was laid out, maybe this.
    fn laid_out(&self) {
        if !self.waits.get() {
            return;
        }
        let this = self.clone();
        let target = match self.quietly.get() {
            true => &self.page,
            false => &self.control,
        };
        let asked = target.request_focus_result(move |done| {
            if done == Ok(true) {
                this.arrived();
            }
        });
        // This page has none.
        if !asked {
            self.arrived();
        }
    }

    fn arrived(&self) {
        self.waits.set(false);
        if let Some(what) = self.unsaid.take() {
            self.announce(what);
        }
    }

    /// Lets a screen reader say it.
    fn announce(&self, what: Announcement) {
        use AutomationNotificationProcessing::{CurrentThenMostRecent, ImportantAll};
        if self.waits.get() {
            self.unsaid.replace(Some(what));
            return;
        }
        let how = if what.important {
            ImportantAll
        } else {
            CurrentThenMostRecent
        };
        let notification = AutomationNotification::new(&what.text)
            .processing(how)
            // Windows refuses one without.
            .activity_id(TITLE);
        let _ = self.control.request_notification(notification);
    }
}

/// The scrolling part of the page.
#[derive(Clone, Default)]
struct Scroll {
    view: ElementRef<ScrollView>,
    /// What it shows; nothing until that is known.
    shown: Rc<Cell<Option<ScrollViewMetrics>>>,
    /// The end of what should be in sight.
    wanted: Rc<Cell<Option<f64>>>,
    /// It was there already: the user may have scrolled away again.
    done: Rc<Cell<bool>>,
}

impl Scroll {
    fn new_page(&self) {
        self.shown.take();
        self.done.take();
    }

    fn reveal(&self, bottom: Option<f64>) {
        self.wanted.set(bottom);
        self.done.set(false);
        self.scroll();
    }

    fn scroll(&self) {
        let (Some(end), Some(now)) = (self.wanted.get(), self.shown.get()) else {
            return;
        };
        // The list is not laid out yet.
        if now.extent_height < end {
            return;
        }
        let offset = end - now.viewport_height;
        if !self.done.replace(true) && offset > now.vertical_offset {
            let _ = self.view.request_scroll_to(0.0, offset, false, |_| ());
        }
    }
}

impl Links {
    pub fn new(send: &Send) -> Links {
        let (start, list) = (Start::default(), Scroll::default());
        let (send, was_below) = (send.clone(), Cell::new(false));
        let links = (start.clone(), list.clone());
        let watching = list.view.observe_view(move |now: ScrollViewMetrics| {
            let (start, list) = &links;
            list.shown.set(Some(now));
            list.scroll();
            start.laid_out();
            // Not for the empty margin at the end.
            let rest = now.extent_height - now.viewport_height - now.vertical_offset;
            let below = rest > MARGIN;
            if was_below.replace(below) != below {
                let _ = send.send(Message::MoreBelow(below));
            }
        });
        Links {
            start,
            list,
            _watching: watching,
        }
    }
}

/// The whole window.
pub fn window<C>(state: &State, links: &Links, cx: &mut ViewContext<C>) -> View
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
    cx.window_title(state.title());
    cx.on_window_size(send.callback(Message::Resized));
    cx.on_color_scheme(send.callback(Message::Scheme));

    // Keyed, so that another page is another element and slides in.
    let (key, page) = match (&state.session, state.page) {
        (Some(s), _) => ("session", session::view(s, state, links, send)),
        (None, Page::Home) => ("home", home::view(state, links, send)),
        (None, Page::Share) => ("share", share::view(state, links, send)),
        (None, Page::Settings) => ("settings", options::view(state, links, send)),
    };
    let start = links.start.clone();
    // At first there would be a frame around a control nobody chose.
    let quietly = !state.touched;
    let stage = (
        key,
        state.tiles.is_some(),
        state.notice.is_some(),
        state.session.as_ref().is_some_and(|s| s.player.is_some()),
        std::mem::discriminant(&state.ffmpeg),
    );
    cx.use_effect("focus", stage, move || {
        start.focus(quietly);
        None
    });
    let list = links.list.clone();
    cx.use_effect("page", key, move || {
        list.new_page();
        None
    });
    let bottom = home::chosen_ends(state).filter(|_| key == "home");
    let list = links.list.clone();
    cx.use_effect("reveal", bottom, move || {
        list.reveal(bottom);
        None
    });
    let announcement = state.announcement();
    let start = links.start.clone();
    cx.use_effect("announce", announcement.clone(), move || {
        if let Some(what) = announcement {
            start.announce(what);
        }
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
                    .is_tab_stop(quietly)
                    .element_ref(&links.start.page)
                    .transitions([ThemeTransition::Entrance])
                    .content(page),
            ),
        ]);
    // With a background, if only a transparent one, files can be dropped
    // everywhere.
    let mut root = Border::new()
        .background(Color::transparent())
        .content(content);
    // What the first button does has the keyboard from the start.
    let first = state.first_kind().filter(|_| quietly);
    let player = state.session.as_ref().and_then(Session::playing);
    let plays = player.is_some();
    let seeks = player.is_some_and(Player::seekable);
    if back || !state.touched || seeks {
        let touches = !state.touched;
        let to = send.clone();
        root = root.on_preview_key_down(RoutedCallback::new(move |key: KeyEventInfo| {
            if touches {
                let _ = to.send(Message::Touched);
            }
            let message = match (key.key, first) {
                (VirtualKey::ESCAPE, _) if back => Message::Go(Page::Home),
                (VirtualKey::ENTER, Some(kind)) => Message::send(kind),
                // The slider's own steps are for nobody: a second each.
                (VirtualKey::LEFT | VirtualKey::RIGHT, _) if seeks => Message::Skip {
                    forward: (key.key == VirtualKey::RIGHT) != text::right_to_left(),
                    held: key.status.was_down,
                },
                _ => return false,
            };
            to.send(message)
        }));
    }
    if plays {
        let to = send.clone();
        // Buttons keep the key for themselves.
        root = root.on_key_up(RoutedCallback::new(move |key: KeyEventInfo| {
            to.send(match key.key {
                VirtualKey::SPACE => Message::PlayOrPause,
                // Those that move the slider.
                VirtualKey::LEFT
                | VirtualKey::RIGHT
                | VirtualKey::UP
                | VirtualKey::DOWN
                | VirtualKey::HOME
                | VirtualKey::END => Message::Release,
                _ => return false,
            })
        }));
    }
    if let Some(to) = state.ready() {
        let play =
            DragDropAction::new(DragDropOperation::Copy).caption(with(t().drop_here, &to.name));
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
            .automation_name(t().settings)
            .on_click(send.callback(|()| Message::Go(Page::Settings)))
            .content(glyph(SETTINGS, 16.0))
            .tooltip(t().settings),
    )
    .into()
}

/// The dialog that asks for `prompt`; closed without one.
fn dialog(prompt: Option<&Prompt>, send: &Send) -> ContentDialog {
    let dialog = ContentDialog::new()
        .is_open(prompt.is_some())
        .close_button_text(t().cancel)
        .default_button(ContentDialogButton::Primary)
        .on_closed(send.callback(|how| Message::Closed(how == ContentDialogResult::Primary)));
    let Some(prompt) = prompt else { return dialog };

    let field = TextBox::new()
        .on_text_changed(send.callback(|text: std::rc::Rc<str>| Message::Typed(text.to_string())));
    let dialog = dialog.is_primary_button_enabled(prompt.complete());
    match prompt {
        Prompt::Pin {
            receiver,
            text,
            again,
            ..
        } => {
            let ask = if *again { t().pin_wrong } else { t().pin_shown };
            let ask = body(with(ask, receiver));
            // Its look is in `xaml`.
            let field = field
                .text(text)
                .text_alignment(TextAlignment::Center)
                .automation_name(with(t().pin_field, receiver));
            dialog
                .title(t().pin_title)
                .primary_button_text(t().pair)
                .content(column(16.0, (ask, field)))
        }
        Prompt::Address { text } => dialog
            .title(t().connect_by_address)
            .primary_button_text(t().add)
            .content(column(
                16.0,
                (
                    body(t().address_where),
                    field
                        .text(text)
                        .placeholder_text("192.168.1.20")
                        .header(t().address_field),
                ),
            )),
    }
}
