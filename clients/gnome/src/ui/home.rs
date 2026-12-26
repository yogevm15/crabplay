//! Where to, then what.

use std::cell::RefCell;

use adw::prelude::*;
use gtk::{gio, glib};

use super::pill;
use crate::i18n::{gettext, gettext_with};
use crate::model::{Home, Receiver};

const SEARCH: &str = "search";
const CHOICE: &str = "choice";

pub struct HomeView {
    pub page: adw::NavigationPage,
    stack: gtk::Stack,

    search: adw::StatusPage,
    add_address: gtk::Button,

    group: adw::PreferencesGroup,
    rows: RefCell<Vec<(Receiver, adw::ActionRow)>>,
    actions: gtk::Box,
    /// Playing video and music, side by side if there is room.
    files: gtk::Box,
    file: gtk::Box,
}

impl HomeView {
    pub fn new() -> HomeView {
        let header = adw::HeaderBar::new();
        header.pack_end(&menu_button());

        // Searching.
        let spinner = gtk::Spinner::builder()
            .spinning(true)
            .width_request(32)
            .height_request(32)
            .build();
        let add_address = pill(&gettext("_Connect by Address…"), "win.add-address");
        let child = gtk::Box::new(gtk::Orientation::Vertical, 24);
        child.append(&spinner);
        child.append(&add_address);
        let search = adw::StatusPage::builder()
            .icon_name("tv-symbolic")
            .child(&child)
            .build();

        // Choosing a receiver.
        let add = gtk::Button::builder()
            .icon_name("list-add-symbolic")
            .tooltip_text(gettext("Connect by Address"))
            .action_name("win.add-address")
            .valign(gtk::Align::Center)
            .css_classes(["flat"])
            .build();
        let group = adw::PreferencesGroup::new();
        group.set_header_suffix(Some(&add));
        set_margins(&group, 12);
        let list = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_height(true)
            .min_content_height(120)
            .css_classes(["undershoot-top", "undershoot-bottom"])
            .child(&clamp(&group))
            .build();

        // What to send.
        let screen = action(
            &gettext("_Share Screen"),
            "screen-shared-symbolic",
            "win.share-screen",
        );
        screen.add_css_class("suggested-action");
        let files = gtk::Box::builder().spacing(12).homogeneous(true).build();
        files.append(&action(
            &gettext("Play _Video…"),
            "video-x-generic-symbolic",
            "win.play-video",
        ));
        files.append(&action(
            &gettext("Play _Music…"),
            "audio-x-generic-symbolic",
            "win.play-music",
        ));
        let actions = gtk::Box::new(gtk::Orientation::Vertical, 12);
        actions.append(&screen);
        actions.append(&files);

        // The same for a file the user opened.
        let play = action(
            &gettext("_Play"),
            "media-playback-start-symbolic",
            "win.play-file",
        );
        play.add_css_class("suggested-action");
        let file = gtk::Box::new(gtk::Orientation::Vertical, 12);
        file.append(&play);
        file.append(&action(&gettext("_Cancel"), "", "win.discard-file"));

        let below = gtk::Box::new(gtk::Orientation::Vertical, 0);
        set_margins(&below, 12);
        below.append(&actions);
        below.append(&file);
        let choice = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .valign(gtk::Align::Center)
            .margin_bottom(12)
            .build();
        choice.append(&list);
        choice.append(&clamp(&below));

        let stack = gtk::Stack::builder()
            .transition_type(gtk::StackTransitionType::Crossfade)
            .build();
        stack.add_named(&search, Some(SEARCH));
        stack.add_named(&choice, Some(CHOICE));

        let view = adw::ToolbarView::new();
        view.add_top_bar(&header);
        view.set_content(Some(&stack));
        let page = adw::NavigationPage::new(&view, "CrabPlay");
        HomeView {
            page,
            stack,
            search,
            add_address,
            group,
            rows: RefCell::default(),
            actions,
            files,
            file,
        }
    }

    /// Stacks the buttons when their labels need the width: in a narrow
    /// window or with large text.
    pub fn breakpoint(&self) -> adw::Breakpoint {
        let narrow = adw::BreakpointCondition::new_length(
            adw::BreakpointConditionLengthType::MaxWidth,
            380.0,
            adw::LengthUnit::Sp,
        );
        let breakpoint = adw::Breakpoint::new(narrow);
        let vertical = gtk::Orientation::Vertical.to_value();
        breakpoint.add_setter(&self.files, "orientation", Some(&vertical));
        breakpoint
    }

    pub fn show(&self, home: &Home) {
        self.show_search(home);
        self.show_receivers(&home.receivers);

        let title = match &home.file {
            Some(file) => gettext_with("Play “{}” On", &file.title()),
            None if home.selected.is_none() => gettext("Choose Where to Play"),
            None => gettext("Play On"),
        };
        self.group.set_title(&glib::markup_escape_text(&title));
        self.actions.set_visible(home.file.is_none());
        self.file.set_visible(home.file.is_some());

        let shown = if home.receivers.is_empty() {
            SEARCH
        } else {
            CHOICE
        };
        if self.stack.visible_child_name().as_deref() != Some(shown) {
            self.stack.set_visible_child_name(shown);
        }
    }

    fn show_search(&self, home: &Home) {
        let (title, description) = if home.help {
            (
                gettext("No TVs Found Yet"),
                gettext(
                    "Check that your TV is switched on and on the same network as this computer. Guest networks and VPNs can hide it.",
                ),
            )
        } else {
            let description = match &home.file {
                Some(file) => gettext_with("“{}” can play once one is found.", &file.title()),
                None => gettext("TVs and other AirPlay receivers on your network appear here."),
            };
            (gettext("Looking for TVs…"), description)
        };
        if self.search.title() != title {
            self.search.set_title(&title);
            if home.receivers.is_empty() {
                self.announce(&title);
            }
        }
        let description = glib::markup_escape_text(&description);
        self.search.set_description(Some(&description));
        self.add_address.set_visible(home.help);
    }

    /// Changes only the rows that have to: the others may be in use.
    fn show_receivers(&self, receivers: &[Receiver]) {
        let mut rows = self.rows.borrow_mut();
        if rows.iter().map(|(r, _)| r).eq(receivers) {
            return;
        }
        let mut old = std::mem::take(&mut *rows);
        for receiver in receivers {
            let row = match old.iter().position(|(r, _)| r == receiver) {
                Some(i) => old.remove(i).1,
                None => {
                    self.announce(&receiver.name);
                    row(receiver)
                }
            };
            rows.push((receiver.clone(), row));
        }
        for (_, row) in old {
            self.group.remove(&row);
        }
        // The group can only append. Where a new row comes in between, those
        // after it move.
        let mut in_order = true;
        for (i, (_, row)) in rows.iter().enumerate() {
            in_order &= row.parent().is_some() && row.index() == i as i32;
            if !in_order {
                if row.parent().is_some() {
                    self.group.remove(row);
                }
                self.group.add(row);
            }
        }
    }

    fn announce(&self, text: &str) {
        self.stack
            .announce(text, gtk::AccessibleAnnouncementPriority::Low);
    }
}

fn row(receiver: &Receiver) -> adw::ActionRow {
    let row = adw::ActionRow::builder()
        .title(&receiver.name)
        .use_markup(false)
        .build();
    let name = receiver.name.to_variant();
    // The target makes it a radio button.
    let radio = gtk::CheckButton::builder()
        .valign(gtk::Align::Center)
        .action_name("win.receiver")
        .action_target(&name)
        .build();
    radio.update_property(&[gtk::accessible::Property::Label(&receiver.name)]);
    if receiver.needs_pin {
        row.set_subtitle(&gettext("Needs a PIN"));
    }
    row.add_prefix(&radio);
    row.set_activatable_widget(Some(&radio));
    if receiver.added {
        let remove = gtk::Button::builder()
            .icon_name("user-trash-symbolic")
            .tooltip_text(gettext("Remove"))
            .valign(gtk::Align::Center)
            .css_classes(["flat"])
            .action_name("win.remove-address")
            .action_target(&name)
            .build();
        row.add_suffix(&remove);
    }
    row
}

fn menu_button() -> gtk::MenuButton {
    let menu = gio::Menu::new();
    menu.append(Some(&gettext("_Preferences")), Some("win.preferences"));
    menu.append(
        Some(&gettext("_Keyboard Shortcuts")),
        Some("win.show-help-overlay"),
    );
    menu.append(Some(&gettext("_About CrabPlay")), Some("win.about"));
    gtk::MenuButton::builder()
        .icon_name("open-menu-symbolic")
        .tooltip_text(gettext("Main Menu"))
        .menu_model(&menu)
        .primary(true)
        .build()
}

fn action(label: &str, icon: &str, action: &str) -> gtk::Button {
    let button = pill("", action);
    button.set_halign(gtk::Align::Fill);
    if icon.is_empty() {
        button.set_label(label);
    } else {
        let content = adw::ButtonContent::builder()
            .label(label)
            .icon_name(icon)
            .use_underline(true)
            .build();
        button.set_child(Some(&content));
    }
    button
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
