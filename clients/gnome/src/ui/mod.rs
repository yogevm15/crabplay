//! The window. Its views draw the [model](crate::model); everything the user
//! does is a `win.*` action, listed in [`ACTIONS`].

pub mod dialogs;
mod home;
mod player;
mod preferences;
mod session;

use std::cell::RefCell;

use adw::prelude::*;
use gtk::{gdk, gio, glib};

use crate::i18n::gettext;
use crate::model::{Home, Media, Session};
use home::HomeView;
use session::SessionView;

pub use preferences::preferences;

/// What the views' buttons, the menu and the shortcuts do, with the keys that
/// work everywhere in the window: before what has the focus sees them, so never
/// a key alone. Those are the [player's](player::keys). Not here: `win.receiver` (stateful), `win.choose-method` and
/// `win.remove-address`, which take a receiver, `win.seek`, which takes a time
/// in seconds, and the switch `win.look-nearby`.
pub const ACTIONS: [(&str, &str); 17] = [
    ("win.share-screen", "<Control>s"),
    ("win.play-video", "<Control>o"),
    ("win.play-music", "<Control>m"),
    ("win.play-file", ""),
    ("win.discard-file", ""),
    ("win.add-address", "<Control>l"),
    ("win.play-pause", ""),
    ("win.skip-back", ""),
    ("win.skip-forward", ""),
    ("win.stop", "<Control>period"),
    ("win.try-again", "<Control>r"),
    ("win.try-automatic", ""),
    ("win.choose-other-file", ""),
    ("win.copy-details", ""),
    ("win.preferences", "<Control>comma"),
    ("win.show-help-overlay", "<Control>question"),
    ("win.about", ""),
];

pub struct Window {
    pub window: adw::ApplicationWindow,
    navigation: adw::NavigationView,
    /// The latest one.
    toast: RefCell<Option<adw::Toast>>,
    /// Shown while a file is dragged over the window.
    pub drop_hint: gtk::Revealer,
    drop_page: adw::StatusPage,
    home: HomeView,
    session: SessionView,
}

impl Window {
    pub fn new(application: &adw::Application) -> Window {
        let provider = gtk::CssProvider::new();
        provider.load_from_string(include_str!("style.css"));
        if let Some(display) = gdk::Display::default() {
            let priority = gtk::STYLE_PROVIDER_PRIORITY_APPLICATION;
            gtk::style_context_add_provider_for_display(&display, &provider, priority);
        }

        let home = HomeView::new();
        let session = SessionView::new();
        let navigation = adw::NavigationView::new();
        navigation.add(&home.page);
        navigation.add(&session.page);

        let (drop_hint, drop_page) = drop_hint();
        let overlay = gtk::Overlay::new();
        overlay.set_child(Some(&navigation));
        overlay.add_overlay(&drop_hint);

        let window = adw::ApplicationWindow::builder()
            .application(application)
            .title("CrabPlay")
            .width_request(360)
            .height_request(294)
            .content(&overlay)
            .build();
        let narrow = breakpoint(adw::BreakpointConditionLengthType::MaxWidth, 380.0);
        let short = breakpoint(adw::BreakpointConditionLengthType::MaxHeight, 440.0);
        home.adapt(&narrow, &short);
        session.adapt(&short);
        window.add_breakpoint(narrow);
        // The last one that applies counts: height is scarcer.
        window.add_breakpoint(short);
        window.set_help_overlay(Some(&dialogs::shortcuts()));

        Window {
            window,
            navigation,
            toast: RefCell::default(),
            drop_hint,
            drop_page,
            home,
            session,
        }
    }

    /// Draws the state: the session if there is one, else home.
    pub fn show(&self, home: &Home, session: Option<&Session>) {
        self.home.show(home);
        self.drop_page.set_title(&if home.chosen.is_some() {
            gettext("Drop to Play")
        } else {
            gettext("Drop to Choose Where to Play")
        });
        let (shown, had_player) = (self.shows_session(), self.session.has_player());
        match session {
            Some(session) => {
                let was_over = self.session.page.can_pop();
                self.session.show(session);
                if !shown {
                    self.dismiss_toast();
                    self.navigation.push(&self.session.page);
                }
                let changed =
                    was_over != session.is_over() || had_player != self.session.has_player();
                if !shown || changed {
                    self.session.focus(session);
                }
            }
            None if shown => {
                self.navigation.pop();
            }
            None => {}
        }
    }

    fn shows_session(&self) -> bool {
        self.navigation.visible_page().as_ref() == Some(&self.session.page)
    }

    /// Calls `f` when the user went back from the session's view.
    pub fn connect_left_session(&self, f: impl Fn() + 'static) {
        self.navigation.connect_popped(move |_, _| f());
    }

    /// Shows for a while what does not matter later.
    pub fn toast(&self, text: &str) {
        self.dismiss_toast();
        let toast = adw::Toast::builder().title(text).use_markup(false).build();
        // Each view has its own overlay, above the buttons at the bottom.
        let toasts = if self.shows_session() {
            &self.session.toasts
        } else {
            &self.home.toasts
        };
        toasts.add_toast(toast.clone());
        self.toast.replace(Some(toast));
    }

    /// Several would wait for each other, and show old news.
    fn dismiss_toast(&self) {
        if let Some(toast) = self.toast.take() {
            toast.dismiss();
        }
    }

    /// Tells screen readers what only the look of the window says.
    pub fn announce(&self, text: &str) {
        self.home.announce(text);
    }

    /// Calls `f` with the files dropped onto the window, if it `accepts` any
    /// now.
    pub fn connect_dropped(
        &self,
        accepts: impl Fn() -> bool + 'static,
        f: impl Fn(Vec<gio::File>) + 'static,
    ) {
        let target = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
        target.connect_accept(move |_, drop| {
            accepts() && drop.formats().contains_type(gdk::FileList::static_type())
        });
        let hint = self.drop_hint.clone();
        target.connect_enter(move |_, _, _| {
            hint.set_reveal_child(true);
            gdk::DragAction::COPY
        });
        let hint = self.drop_hint.clone();
        target.connect_leave(move |_| hint.set_reveal_child(false));
        let hint = self.drop_hint.clone();
        target.connect_drop(move |_, value, _, _| {
            hint.set_reveal_child(false);
            let files = value.get::<gdk::FileList>().map(|list| list.files());
            let files = files.unwrap_or_default();
            let any = !files.is_empty();
            if any {
                f(files);
            }
            any
        });
        self.window.add_controller(target);
    }
}

fn drop_hint() -> (gtk::Revealer, adw::StatusPage) {
    let page = adw::StatusPage::builder()
        .icon_name("folder-download-symbolic")
        .description(gettext("A video or music file"))
        .css_classes(["drop"])
        .build();
    let revealer = gtk::Revealer::builder()
        .transition_type(gtk::RevealerTransitionType::Crossfade)
        .can_target(false)
        .child(&page)
        .build();
    (revealer, page)
}

/// In `sp`, so that large text counts as well.
fn breakpoint(kind: adw::BreakpointConditionLengthType, length: f64) -> adw::Breakpoint {
    adw::Breakpoint::new(adw::BreakpointCondition::new_length(
        kind,
        length,
        adw::LengthUnit::Sp,
    ))
}

fn set_classes(breakpoint: &adw::Breakpoint, widget: &impl IsA<glib::Object>, classes: &[&str]) {
    breakpoint.add_setter(widget, "css-classes", Some(&classes.to_value()));
}

/// The sign of what plays.
fn icon(media: &Media) -> &'static str {
    match media {
        Media::Screen => "screen-shared-symbolic",
        Media::Video(_) => "video-x-generic-symbolic",
        Media::Music(_) => "audio-x-generic-symbolic",
    }
}

fn clamp(child: &impl IsA<gtk::Widget>) -> adw::Clamp {
    adw::Clamp::builder().maximum_size(440).child(child).build()
}

fn set_margins(widget: &impl IsA<gtk::Widget>, margin: i32) {
    widget.set_margin_top(margin);
    widget.set_margin_bottom(margin);
    widget.set_margin_start(margin);
    widget.set_margin_end(margin);
}

/// A button for one of the [`ACTIONS`] in the middle of a view.
fn pill(label: &str, action: &str) -> gtk::Button {
    gtk::Button::builder()
        .label(label)
        .use_underline(true)
        .action_name(action)
        .halign(gtk::Align::Center)
        .css_classes(["pill"])
        .build()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Runs `test` on GTK's thread, if there is a display.
    pub(crate) fn on_display(test: fn()) {
        let display = |name| std::env::var_os(name).is_some_and(|v| !v.is_empty());
        if display("DISPLAY") || display("WAYLAND_DISPLAY") {
            gtk::test_synced(test);
        } else {
            eprintln!("skipped: no display");
        }
    }

    #[test]
    fn keys_alone_belong_to_what_has_the_focus() {
        for (action, key) in ACTIONS {
            assert!(key.is_empty() || key.starts_with('<'), "{action}: {key}");
        }
    }
}
