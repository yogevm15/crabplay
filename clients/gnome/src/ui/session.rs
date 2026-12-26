//! What plays, from connecting to its end.

use adw::prelude::*;
use crabplay_client::Failure;
use gtk::glib;

use super::pill;
use crate::i18n::{gettext, gettext_with};
use crate::model::{Media, Phase, Session};

pub struct SessionView {
    pub page: adw::NavigationPage,
    status: adw::StatusPage,
    /// Below the title.
    body: gtk::Box,
    clock: gtk::Label,
    health: gtk::Box,
    spinner: gtk::Spinner,
    health_icon: gtk::Image,
    health_text: gtk::Label,
    note: gtk::Label,
    stop: gtk::Button,
    try_again: gtk::Button,

    /// The disclosure of the technical side: numbers, or an error.
    details: gtk::ListBox,
    expander: adw::ExpanderRow,
    technical: adw::ActionRow,
}

/// The sign before the health line.
enum Sign {
    Busy,
    Good,
    Bad,
}

impl SessionView {
    pub fn new() -> SessionView {
        let clock = gtk::Label::builder()
            .css_classes(["numeric", "clock"])
            .build();

        let spinner = gtk::Spinner::new();
        let health_icon = gtk::Image::builder()
            .accessible_role(gtk::AccessibleRole::Presentation)
            .build();
        let health_text = wrapped();
        let health = gtk::Box::builder()
            .spacing(8)
            .halign(gtk::Align::Center)
            .build();
        health.append(&spinner);
        health.append(&health_icon);
        health.append(&health_text);
        let note = wrapped();
        let how = gtk::Box::new(gtk::Orientation::Vertical, 6);
        how.append(&clock);
        how.append(&health);
        how.append(&note);

        let stop = pill("", "win.stop");
        let try_again = pill("", "win.try-again");
        try_again.add_css_class("suggested-action");

        let expander = adw::ExpanderRow::builder()
            .title(gettext("Details"))
            .build();
        let technical = adw::ActionRow::builder()
            .use_markup(false)
            .title_selectable(true)
            .css_classes(["numeric"])
            .build();
        let copy = gtk::Button::builder()
            .icon_name("edit-copy-symbolic")
            .tooltip_text(gettext("Copy"))
            .action_name("win.copy-details")
            .valign(gtk::Align::Center)
            .css_classes(["flat"])
            .build();
        technical.add_suffix(&copy);
        expander.add_row(&technical);
        let details = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .build();
        details.append(&expander);

        let body = gtk::Box::new(gtk::Orientation::Vertical, 30);
        body.append(&how);
        body.append(&stop);
        body.append(&try_again);
        body.append(
            &adw::Clamp::builder()
                .maximum_size(360)
                .child(&details)
                .build(),
        );
        let status = adw::StatusPage::builder()
            .child(&body)
            .css_classes(["compact"])
            .build();

        let header = adw::HeaderBar::builder().show_title(false).build();
        let view = adw::ToolbarView::new();
        view.add_top_bar(&header);
        view.set_content(Some(&status));
        let page = adw::NavigationPage::new(&view, &gettext("Now Playing"));
        SessionView {
            page,
            status,
            body,
            clock,
            health,
            spinner,
            health_icon,
            health_text,
            note,
            stop,
            try_again,
            details,
            expander,
            technical,
        }
    }

    pub fn show(&self, session: &Session) {
        match &session.phase {
            Phase::Over(failure) => self.show_end(session, failure),
            _ => self.show_running(session),
        }
        let over = session.is_over();
        // Back would hide what still runs.
        self.page.set_can_pop(over);
        self.clock.set_visible(!over && session.rates.is_some());
        self.health.set_visible(!over);
        self.note
            .set_visible(!over && !self.note.label().is_empty());
        self.swap_buttons(over);
    }

    fn show_running(&self, session: &Session) {
        self.status.set_icon_name(Some(icon(&session.media)));
        self.status.set_title(&session.media.title());
        let receiver = gettext_with("On {}", &session.receiver);
        let receiver = glib::markup_escape_text(&receiver);
        self.status.set_description(Some(&receiver));

        let (sign, health) = match session.phase {
            Phase::Connecting => (Sign::Busy, gettext("Connecting…")),
            Phase::Reconnecting => (Sign::Busy, gettext("Connection lost, reconnecting…")),
            Phase::Stopping => (Sign::Busy, gettext("Stopping…")),
            _ if session.is_slow() => (
                Sign::Bad,
                gettext("The network is slow, the quality is lowered"),
            ),
            _ => (Sign::Good, gettext("Playing smoothly")),
        };
        self.show_health(sign, &health);

        let connecting = session.phase == Phase::Connecting;
        self.note.set_label(&match session.media {
            Media::Screen if connecting => gettext("If your desktop asks, choose what to share."),
            Media::Screen if session.silent => {
                gettext("This computer’s sound could not be captured.")
            }
            _ => String::new(),
        });

        let (label, class) = if connecting {
            (gettext("_Cancel"), "")
        } else {
            (gettext("_Stop"), "destructive-action")
        };
        self.stop.set_label(&label);
        self.stop.set_css_classes(&["pill", class]);

        if let Some(rates) = &session.rates {
            self.clock.set_label(&rates.clock());
        }
        self.show_details(session);
    }

    fn show_health(&self, sign: Sign, text: &str) {
        let busy = matches!(sign, Sign::Busy);
        self.spinner.set_visible(busy);
        self.spinner.set_spinning(busy);
        self.health_icon.set_visible(!busy);
        let (icon, class) = match sign {
            Sign::Bad => ("dialog-warning-symbolic", "warning"),
            _ => ("emblem-ok-symbolic", "success"),
        };
        self.health_icon.set_icon_name(Some(icon));
        self.health_icon.set_css_classes(&[class]);
        if self.health_text.label() != text {
            self.health_text.set_label(text);
            self.announce(text);
        }
    }

    fn show_end(&self, session: &Session, failure: &Failure) {
        // Without a detail nothing went wrong.
        let failed = !failure.detail.is_empty();
        self.status.set_icon_name(Some(if failed {
            "dialog-warning-symbolic"
        } else {
            icon(&session.media)
        }));
        if self.status.title() != failure.title {
            self.status.set_title(&failure.title);
            self.announce(&failure.title);
        }
        let hint = glib::markup_escape_text(&failure.hint);
        self.status.set_description(Some(&hint));
        self.health_text.set_label("");
        self.try_again.set_label(&if failed {
            gettext("_Try Again")
        } else {
            gettext("_Start Again")
        });
        self.show_details(session);
    }

    fn show_details(&self, session: &Session) {
        let details = session.details();
        self.details.set_visible(details.is_some());
        self.technical.set_title(&details.unwrap_or_default());
        if session.is_over() && !self.try_again.get_visible() {
            // The numbers were open, not the error.
            self.expander.set_expanded(false);
        }
    }

    /// Two buttons, so that a click on Stop never starts anything. The focus
    /// goes along.
    fn swap_buttons(&self, over: bool) {
        self.stop.set_visible(!over);
        if self.try_again.get_visible() != over {
            self.try_again.set_visible(over);
            let button = if over { &self.try_again } else { &self.stop };
            button.grab_focus();
        }
    }

    fn announce(&self, text: &str) {
        self.body
            .announce(text, gtk::AccessibleAnnouncementPriority::Medium);
    }
}

fn icon(media: &Media) -> &'static str {
    match media {
        Media::Screen => "screen-shared-symbolic",
        Media::Video(_) => "video-x-generic-symbolic",
        Media::Music(_) => "audio-x-generic-symbolic",
    }
}

fn wrapped() -> gtk::Label {
    gtk::Label::builder()
        .wrap(true)
        .justify(gtk::Justification::Center)
        .build()
}
