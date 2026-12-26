//! The window. Its views draw the [model](crate::model); everything the user
//! does is a `win.*` action, listed in [`ACTIONS`].

pub mod dialogs;
mod home;
mod preferences;
mod session;

use std::cell::RefCell;

use adw::prelude::*;
use gtk::{gdk, gio};

use crate::i18n::gettext;
use crate::model::{Home, Session};
use home::HomeView;
use session::SessionView;

pub use preferences::preferences;

/// What the views' buttons, the menu and the shortcuts do, with the keys for
/// it. `win.receiver` (stateful) and `win.remove-address` take a name, so
/// they are not here.
pub const ACTIONS: [(&str, &str); 12] = [
    ("win.share-screen", "<Control>s"),
    ("win.play-video", "<Control>o"),
    ("win.play-music", "<Control>m"),
    ("win.play-file", ""),
    ("win.discard-file", ""),
    ("win.add-address", "<Control>l"),
    ("win.stop", "<Control>period"),
    ("win.try-again", "<Control>r"),
    ("win.copy-details", ""),
    ("win.preferences", "<Control>comma"),
    ("win.show-help-overlay", "<Control>question"),
    ("win.about", ""),
];

pub struct Window {
    pub window: adw::ApplicationWindow,
    navigation: adw::NavigationView,
    toasts: adw::ToastOverlay,
    /// The latest one.
    toast: RefCell<Option<adw::Toast>>,
    /// Shown while a file is dragged over the window.
    pub drop_hint: gtk::Revealer,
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

        let drop_hint = drop_hint();
        let overlay = gtk::Overlay::new();
        overlay.set_child(Some(&navigation));
        overlay.add_overlay(&drop_hint);
        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&overlay));

        let window = adw::ApplicationWindow::builder()
            .application(application)
            .title("CrabPlay")
            .width_request(360)
            .height_request(294)
            .content(&toasts)
            .build();
        window.add_breakpoint(home.breakpoint());
        window.set_help_overlay(Some(&dialogs::shortcuts()));

        Window {
            window,
            navigation,
            toasts,
            toast: RefCell::default(),
            drop_hint,
            home,
            session,
        }
    }

    /// Draws the state: the session if there is one, else home.
    pub fn show(&self, home: &Home, session: Option<&Session>) {
        self.home.show(home);
        let shown = self.shows_session();
        match session {
            Some(session) => {
                self.session.show(session);
                if !shown {
                    self.dismiss_toast();
                    self.navigation.push(&self.session.page);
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
        self.toasts.add_toast(toast.clone());
        self.toast.replace(Some(toast));
    }

    /// Several would wait for each other, and show old news.
    fn dismiss_toast(&self) {
        if let Some(toast) = self.toast.take() {
            toast.dismiss();
        }
    }

    /// Calls `f` with the file dropped onto the window.
    pub fn connect_dropped(&self, f: impl Fn(gio::File) + 'static) {
        let target = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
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
            match files.unwrap_or_default().into_iter().next() {
                Some(file) => {
                    f(file);
                    true
                }
                None => false,
            }
        });
        self.window.add_controller(target);
    }
}

fn drop_hint() -> gtk::Revealer {
    let page = adw::StatusPage::builder()
        .icon_name("folder-download-symbolic")
        .title(gettext("Drop to Play"))
        .description(gettext("A video or music file"))
        .css_classes(["drop"])
        .build();
    gtk::Revealer::builder()
        .transition_type(gtk::RevealerTransitionType::Crossfade)
        .can_target(false)
        .child(&page)
        .build()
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
