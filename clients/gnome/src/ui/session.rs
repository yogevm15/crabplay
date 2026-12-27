//! What plays, from connecting to its end.

use adw::prelude::*;
use crabplay_client::{clock, Failure, Rates, Reason};
use crabplay_core::PlayState;
use gtk::glib;

use super::player::{self, Player};
use super::{icon, pill, set_classes, set_margins};
use crate::i18n::{gettext, gettext_with};
use crate::model::{Health, Media, Phase, Remedy, Session};

const RUNNING: &str = "running";
const OVER: &str = "over";

pub struct SessionView {
    pub page: adw::NavigationPage,
    pub toasts: adw::ToastOverlay,
    view: adw::ToolbarView,
    stack: gtk::Stack,
    running: Running,
    over: Over,
    /// If the receiver plays the file by itself.
    player: Player,
    keys: gtk::ShortcutController,
    stop: gtk::Button,
    /// These two.
    below: gtk::Box,
}

/// While it connects and plays. What comes later keeps its place from the
/// start, so that nothing jumps.
struct Running {
    /// The one or the other.
    artwork: gtk::Box,
    picture: gtk::Picture,
    icon: gtk::Image,
    title: gtk::Label,
    receiver: gtk::Label,
    clock: gtk::Label,
    spinner: gtk::Spinner,
    health_icon: gtk::Image,
    health: gtk::Label,
    note: gtk::Label,
    /// The technical side.
    details: gtk::ListBox,
    frame_rate: adw::ActionRow,
    data_rate: adw::ActionRow,
    lost: adw::ActionRow,
}

/// After an end that the user did not ask for.
struct Over {
    status: adw::StatusPage,
    /// What helps best, and what may, too.
    remedies: [gtk::Button; 2],
    details: gtk::ListBox,
    expander: adw::ExpanderRow,
    message: adw::ActionRow,
}

/// The sign before the health line.
enum Sign {
    Busy,
    Good,
    Paused,
    Bad,
}

impl SessionView {
    pub fn new() -> SessionView {
        let (running, playing) = Running::new();
        let over = Over::new();
        let stack = gtk::Stack::builder()
            .transition_type(gtk::StackTransitionType::Crossfade)
            .build();
        stack.add_named(&playing, Some(RUNNING));
        stack.add_named(&over.status, Some(OVER));

        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&stack));

        // At the bottom, so that no small window hides them.
        let player = Player::new();
        let stop = pill("", "win.stop");
        stop.set_margin_bottom(24);
        let below = gtk::Box::new(gtk::Orientation::Vertical, 24);
        set_margins(&below, 12);
        below.set_margin_bottom(0);
        below.append(&player.widget);
        below.append(&stop);

        let view = adw::ToolbarView::new();
        view.add_top_bar(&adw::HeaderBar::builder().show_title(false).build());
        view.set_content(Some(&toasts));
        view.add_bottom_bar(&super::clamp(&below));
        // What has the focus gets the keys first: Space presses a button.
        let keys = gtk::ShortcutController::new();
        for (action, key) in player::keys() {
            let trigger = gtk::ShortcutTrigger::parse_string(key);
            keys.add_shortcut(gtk::Shortcut::new(
                trigger,
                Some(gtk::NamedAction::new(action)),
            ));
        }
        view.add_controller(keys.clone());
        SessionView {
            page: adw::NavigationPage::new(&view, "CrabPlay"),
            toasts,
            view,
            stack,
            running,
            over,
            player,
            keys,
            stop,
            below,
        }
    }

    pub fn show(&self, session: &Session) {
        let (shown, title) = match &session.phase {
            Phase::Over(failure) => (OVER, self.over.show(session, failure)),
            _ => (RUNNING, self.running.show(session)),
        };
        self.player.widget.set_visible(session.playback.is_some());
        // Elsewhere the arrows move the focus.
        self.keys.set_propagation_phase(match session.playback {
            Some(_) if shown == RUNNING => gtk::PropagationPhase::Bubble,
            _ => gtk::PropagationPhase::None,
        });
        self.player.show(session);
        // For screen readers: the header bar does not show it.
        self.page.set_title(&title);
        self.view.set_reveal_bottom_bars(shown == RUNNING);
        // Back would hide what still runs.
        self.page.set_can_pop(shown == OVER);

        let (label, class) = if session.played {
            (gettext("_Stop"), "destructive-action")
        } else {
            (gettext("_Cancel"), "")
        };
        self.stop.set_label(&label);
        self.stop.set_css_classes(&["pill", class]);

        if self.stack.visible_child_name().as_deref() != Some(shown) {
            self.stack.set_visible_child_name(shown);
        }
    }

    pub fn has_player(&self) -> bool {
        self.player.widget.get_visible()
    }

    /// Makes room in `short` windows.
    pub fn adapt(&self, short: &adw::Breakpoint) {
        short.add_setter(&self.running.artwork, "visible", Some(&false.to_value()));
        set_classes(short, &self.running.title, &["title-3"]);
        set_classes(short, &self.over.status, &["compact"]);
        short.add_setter(&self.stop, "margin-bottom", Some(&12.to_value()));
        short.add_setter(&self.below, "spacing", Some(&12.to_value()));
    }

    /// Puts the focus on the one button that matters.
    pub fn focus(&self, session: &Session) {
        let button = if session.is_over() {
            &self.over.remedies[0]
        } else if session.playback.is_some() {
            &self.player.toggle
        } else {
            &self.stop
        };
        button.grab_focus();
    }
}

impl Running {
    fn new() -> (Running, gtk::ScrolledWindow) {
        let picture = gtk::Picture::builder()
            // It gets smaller when the details need the room.
            .height_request(56)
            .halign(gtk::Align::Center)
            .overflow(gtk::Overflow::Hidden)
            .css_classes(["card"])
            .build();
        let icon = gtk::Image::builder()
            .pixel_size(48)
            .halign(gtk::Align::Center)
            .css_classes(["artwork"])
            .build();
        let artwork = gtk::Box::new(gtk::Orientation::Vertical, 0);
        artwork.set_margin_bottom(12);
        for image in [picture.upcast_ref::<gtk::Widget>(), icon.upcast_ref()] {
            image.set_accessible_role(gtk::AccessibleRole::Presentation);
            artwork.append(image);
        }
        let title = centred(&["title-1"]);
        title.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        title.set_lines(3);
        title.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let receiver = centred(&["dim-label"]);
        let clock = centred(&["title-3", "numeric"]);
        clock.set_margin_top(12);

        let spinner = gtk::Spinner::new();
        let health_icon = gtk::Image::builder()
            .accessible_role(gtk::AccessibleRole::Presentation)
            .build();
        let health = centred(&[]);
        let health_line = gtk::Box::builder()
            .spacing(8)
            .halign(gtk::Align::Center)
            .build();
        health_line.append(&spinner);
        health_line.append(&health_icon);
        health_line.append(&health);
        let note = centred(&["dim-label"]);

        let frame_rate = number(&gettext("Frame Rate"));
        let data_rate = number(&gettext("Data Rate"));
        let lost = number(&gettext("Lost Pictures"));
        let (details, expander) = details();
        details.set_margin_top(12);
        for row in [&frame_rate, &data_rate, &lost] {
            expander.add_row(row);
        }

        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(6)
            .valign(gtk::Align::Center)
            .build();
        set_margins(&content, 12);
        content.append(&artwork);
        content.append(&title);
        content.append(&receiver);
        content.append(&clock);
        content.append(&health_line);
        content.append(&note);
        content.append(&narrow(&details));
        let page = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&super::clamp(&content))
            .build();
        let running = Running {
            artwork,
            picture,
            icon,
            title,
            receiver,
            clock,
            spinner,
            health_icon,
            health,
            note,
            details,
            frame_rate,
            data_rate,
            lost,
        };
        (running, page)
    }

    /// Returns the state in a few words.
    fn show(&self, session: &Session) -> String {
        self.picture.set_visible(session.artwork.is_some());
        self.picture.set_filename(session.artwork.as_ref());
        self.icon.set_visible(session.artwork.is_none());
        self.icon.set_icon_name(Some(icon(&session.media)));
        self.title.set_label(&session.media.title());
        let receiver = &session.receiver.name;
        self.receiver.set_label(&gettext_with("On {}", receiver));

        let playing = session.playback.map(|p| p.state);
        let (sign, health) = match (&session.phase, playing) {
            _ if session.asks() => (Sign::Busy, gettext("Allow CrabPlay on your TV")),
            (Phase::Connecting, _) => (Sign::Busy, gettext("Connecting…")),
            (Phase::Pairing { .. }, _) => (Sign::Busy, gettext("Pairing…")),
            (Phase::Reconnecting, _) => (Sign::Busy, gettext("Connection lost, reconnecting…")),
            (Phase::Stopping, _) => (Sign::Busy, gettext("Stopping…")),
            (_, Some(PlayState::Buffering)) => (Sign::Busy, gettext("Loading…")),
            (_, Some(PlayState::Paused)) => (Sign::Paused, gettext("Paused")),
            (_, Some(_)) => (Sign::Good, gettext("Playing")),
            _ if session.is_starting() => (Sign::Busy, gettext("Starting on the TV…")),
            _ => match session.health() {
                Health::Good => (Sign::Good, gettext("Playing smoothly")),
                Health::Lowered => (Sign::Bad, gettext("Slow network, quality lowered")),
                Health::Lossy => (
                    Sign::Bad,
                    gettext("The network is slow, the picture may stutter"),
                ),
            },
        };
        self.show_health(sign, &health);

        self.say(&self.note, &session.note());

        let plays_itself = session.playback.is_some();
        self.clock.set_visible(!plays_itself);
        reveal(&self.clock, session.played);
        self.clock
            .set_label(&session.rates.unwrap_or_default().clock());
        // A music file only has a still picture, whose numbers say nothing.
        self.details
            .set_visible(!plays_itself && !matches!(session.media, Media::Music(_)));
        reveal(&self.details, session.played);
        if let Some(rates) = &session.rates {
            self.show_numbers(rates);
        }

        if session.played {
            gettext_with("Playing on {}", receiver)
        } else {
            gettext_with("Connecting to {}", receiver)
        }
    }

    fn show_health(&self, sign: Sign, text: &str) {
        let busy = matches!(sign, Sign::Busy);
        self.spinner.set_visible(busy);
        self.spinner.set_spinning(busy);
        self.health_icon.set_visible(!busy);
        let (icon, class) = match sign {
            Sign::Bad => ("dialog-warning-symbolic", "warning"),
            Sign::Paused => ("media-playback-pause-symbolic", "dim-label"),
            _ => ("emblem-ok-symbolic", "success"),
        };
        self.health_icon.set_icon_name(Some(icon));
        self.health_icon.set_css_classes(&[class]);
        self.say(&self.health, text);
    }

    fn show_numbers(&self, rates: &Rates) {
        let fps = format!("{:.0} fps", rates.fps);
        self.frame_rate.set_subtitle(&fps);
        // With the decimal point of the user's language.
        let bits =
            glib::format_size_full((rates.mbit_per_s * 1e6) as u64, glib::FormatSizeFlags::BITS);
        self.data_rate.set_subtitle(&gettext_with("{}/s", &bits));
        let lost = rates.dropped.to_string();
        self.lost
            .set_subtitle(&gettext_with("{} in the last second", &lost));
    }

    /// Sets a text, aloud if it is a new one.
    fn say(&self, label: &gtk::Label, text: &str) {
        if label.label() != text {
            label.set_label(text);
            if !text.is_empty() {
                label.announce(text, gtk::AccessibleAnnouncementPriority::Medium);
            }
        }
    }
}

impl Over {
    fn new() -> Over {
        let remedies = [(); 2].map(|()| pill("", "win.try-again"));
        remedies[0].add_css_class("suggested-action");
        let buttons = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .halign(gtk::Align::Center)
            .build();
        for button in &remedies {
            // Both as wide as the wider one.
            button.set_halign(gtk::Align::Fill);
            buttons.append(button);
        }
        let message = adw::ActionRow::builder()
            .use_markup(false)
            .title_selectable(true)
            .build();
        let copy = gtk::Button::builder()
            .icon_name("edit-copy-symbolic")
            .tooltip_text(gettext("Copy"))
            .action_name("win.copy-details")
            .valign(gtk::Align::Center)
            .css_classes(["flat"])
            .build();
        message.add_suffix(&copy);
        let (details, expander) = details();
        expander.add_row(&message);
        let body = gtk::Box::new(gtk::Orientation::Vertical, 24);
        body.append(&buttons);
        body.append(&narrow(&details));
        let status = adw::StatusPage::builder().child(&body).build();
        Over {
            status,
            remedies,
            details,
            expander,
            message,
        }
    }

    /// Returns the title.
    fn show(&self, session: &Session, failure: &Failure) -> String {
        let (title, hint) = session.explain(failure.reason);
        let quiet = failure.reason == Reason::ReceiverLeft;
        self.status.set_icon_name(Some(if quiet {
            icon(&session.media)
        } else {
            "dialog-warning-symbolic"
        }));
        self.status
            .set_description(Some(&glib::markup_escape_text(&hint)));
        let remedies = session.remedies(failure.reason);
        for (i, button) in self.remedies.iter().enumerate() {
            button.set_visible(i < remedies.len());
            if let Some(remedy) = remedies.get(i) {
                let (label, action) = match remedy {
                    Remedy::TryAgain if quiet => (gettext("_Start Again"), "win.try-again"),
                    Remedy::TryAgain => (gettext("_Try Again"), "win.try-again"),
                    Remedy::Continue(from) => (
                        gettext_with("_Continue at {}", &clock(*from)),
                        "win.try-again",
                    ),
                    Remedy::TryAutomatic => (gettext("Try _Automatic"), "win.try-automatic"),
                    Remedy::ChooseFile => {
                        (gettext("Choose _Another File…"), "win.choose-other-file")
                    }
                };
                button.set_label(&label);
                button.set_action_name(Some(action));
            }
        }
        self.details.set_visible(!failure.detail.is_empty());
        self.message.set_title(&failure.detail);
        if self.status.title() != title {
            self.status.set_title(&title);
            self.expander.set_expanded(false);
            self.remedies[0].announce(&title, gtk::AccessibleAnnouncementPriority::Medium);
        }
        title
    }
}

fn details() -> (gtk::ListBox, adw::ExpanderRow) {
    let expander = adw::ExpanderRow::builder()
        .title(gettext("Details"))
        .build();
    let list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .build();
    list.append(&expander);
    (list, expander)
}

fn number(title: &str) -> adw::ActionRow {
    adw::ActionRow::builder()
        .title(title)
        .subtitle("–")
        .css_classes(["property", "numeric"])
        .build()
}

fn narrow(child: &impl IsA<gtk::Widget>) -> adw::Clamp {
    let clamp = super::clamp(child);
    clamp.set_maximum_size(360);
    clamp
}

fn centred(classes: &[&str]) -> gtk::Label {
    gtk::Label::builder()
        .wrap(true)
        .justify(gtk::Justification::Center)
        .css_classes(classes.to_vec())
        .build()
}

/// Shows a widget whose place is kept for it.
fn reveal(widget: &(impl IsA<gtk::Widget> + IsA<gtk::Accessible>), shown: bool) {
    widget.set_opacity(if shown { 1.0 } else { 0.0 });
    widget.set_sensitive(shown);
    widget.update_state(&[gtk::accessible::State::Hidden(!shown)]);
}
