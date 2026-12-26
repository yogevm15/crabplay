//! Where to, then what.

use std::cell::RefCell;

use adw::prelude::*;
use gtk::{gio, glib, pango};

use super::{clamp, icon, pill, set_classes, set_margins};
use crate::i18n::gettext;
use crate::model::{Home, Receiver};

const SEARCH: &str = "search";
const CHOICE: &str = "choice";

pub struct HomeView {
    pub page: adw::NavigationPage,
    pub toasts: adw::ToastOverlay,
    view: adw::ToolbarView,
    stack: gtk::Stack,

    /// The file the user opened, if there is one.
    file: adw::Clamp,
    file_icon: gtk::Image,
    file_name: gtk::Label,

    search: adw::StatusPage,
    add_address: gtk::Button,

    group: adw::PreferencesGroup,
    list: gtk::ListBox,
    rows: RefCell<Vec<(Receiver, adw::ActionRow)>>,
    /// The last row: the search goes on, or what to do about it.
    more: adw::ActionRow,
    more_spinner: gtk::Spinner,
    more_help: gtk::Image,

    below: gtk::Box,
    /// What to do with a receiver.
    actions: gtk::Box,
    /// The two actions for files, side by side if there is room.
    files: gtk::Box,
    /// All of them, with their CSS class in windows with room.
    buttons: Vec<(gtk::Button, Option<&'static str>)>,
    play_file: gtk::Button,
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
        let add_address = pill(&gettext("_Add by Address…"), "win.add-address");
        let child = gtk::Box::new(gtk::Orientation::Vertical, 24);
        child.append(&spinner);
        child.append(&add_address);
        let search = adw::StatusPage::builder()
            .icon_name("tv-symbolic")
            .child(&child)
            .build();

        // Choosing a receiver.
        let more = adw::ActionRow::new();
        let more_spinner = gtk::Spinner::new();
        let more_help = gtk::Image::from_icon_name("list-add-symbolic");
        for sign in [
            more_spinner.upcast_ref::<gtk::Widget>(),
            more_help.upcast_ref(),
        ] {
            // Below the radio buttons.
            sign.set_margin_start(5);
            sign.set_margin_end(5);
            more.add_prefix(sign);
        }
        let list = boxed_list();
        list.append(&more);
        let group = adw::PreferencesGroup::new();
        group.add(&list);
        set_margins(&group, 12);
        let choice = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&clamp(&group))
            .build();

        let stack = gtk::Stack::builder()
            .transition_type(gtk::StackTransitionType::Crossfade)
            .vexpand(true)
            .build();
        stack.add_named(&search, Some(SEARCH));
        stack.add_named(&choice, Some(CHOICE));

        let (file, file_icon, file_name) = file_row();
        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.append(&file);
        content.append(&stack);
        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&content));

        // What to send. Below the list, so that no button moves when a
        // receiver comes or goes.
        let screen = action(
            &gettext("_Share Screen"),
            "screen-shared-symbolic",
            "win.share-screen",
        );
        let video = action(
            &gettext("Play _Video…"),
            "video-x-generic-symbolic",
            "win.play-video",
        );
        let music = action(
            &gettext("Play _Music…"),
            "audio-x-generic-symbolic",
            "win.play-music",
        );
        let play_file = action(
            &gettext("_Play"),
            "media-playback-start-symbolic",
            "win.play-file",
        );
        let files = gtk::Box::builder().spacing(12).homogeneous(true).build();
        files.append(&video);
        files.append(&music);
        let actions = gtk::Box::new(gtk::Orientation::Vertical, 12);
        actions.append(&screen);
        actions.append(&files);
        let below = gtk::Box::new(gtk::Orientation::Vertical, 0);
        set_margins(&below, 12);
        below.set_margin_bottom(24);
        below.append(&actions);
        below.append(&play_file);

        let view = adw::ToolbarView::new();
        view.add_top_bar(&header);
        view.set_content(Some(&toasts));
        view.add_bottom_bar(&clamp(&below));
        let page = adw::NavigationPage::new(&view, "CrabPlay");
        let primary = Some("suggested-action");
        let buttons = vec![
            (screen, primary),
            (video, None),
            (music, None),
            (play_file.clone(), primary),
        ];
        for (button, class) in &buttons {
            button.set_css_classes(&classes(Some("pill"), *class));
        }
        HomeView {
            page,
            toasts,
            view,
            stack,
            file,
            file_icon,
            file_name,
            search,
            add_address,
            group,
            list,
            rows: RefCell::default(),
            more,
            more_spinner,
            more_help,
            below,
            actions,
            files,
            buttons,
            play_file,
        }
    }

    /// Makes room in `narrow` and in `short` windows.
    pub fn adapt(&self, narrow: &adw::Breakpoint, short: &adw::Breakpoint) {
        // One below the other when the labels need the width.
        let vertical = gtk::Orientation::Vertical.to_value();
        narrow.add_setter(&self.files, "orientation", Some(&vertical));
        for (button, class) in &self.buttons {
            set_classes(short, button, &classes(None, *class));
        }
        set_classes(short, &self.search, &["compact"]);
        short.add_setter(&self.below, "margin-bottom", Some(&12.to_value()));
    }

    pub fn show(&self, home: &Home) {
        self.file.set_visible(home.file.is_some());
        if let Some(file) = &home.file {
            self.file_icon.set_icon_name(Some(icon(file)));
            let name = file.title();
            self.file_name.set_label(&name);
            self.file_name.set_tooltip_text(Some(&name));
        }
        self.show_search(home);
        self.show_receivers(&home.receivers);
        self.show_more(home.help);

        let title = if home.selected().is_none() {
            gettext("Choose Where to Play")
        } else {
            gettext("Play On")
        };
        self.group.set_title(&title);
        self.list
            .update_property(&[gtk::accessible::Property::Label(&title)]);
        self.actions.set_visible(home.file.is_none());
        self.play_file.set_visible(home.file.is_some());

        let found = !home.receivers.is_empty();
        self.view.set_reveal_bottom_bars(found);
        let shown = if found { CHOICE } else { SEARCH };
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
            (
                gettext("Looking for TVs…"),
                gettext("TVs and other AirPlay receivers on your network appear here."),
            )
        };
        if self.search.title() != title {
            self.search.set_title(&title);
            self.search.set_description(Some(&description));
            if home.receivers.is_empty() {
                self.announce(&title);
            }
        }
        self.add_address.set_visible(home.help);
    }

    /// Changes only the rows that have to: the others may be in use.
    fn show_receivers(&self, receivers: &[Receiver]) {
        let mut rows = self.rows.borrow_mut();
        rows.retain(|(receiver, row)| {
            let stays = receivers.contains(receiver);
            if !stays {
                self.list.remove(row);
            }
            stays
        });
        for (i, receiver) in receivers.iter().enumerate() {
            if rows.get(i).map(|(r, _)| r) != Some(receiver) {
                let row = row(receiver);
                self.list.insert(&row, i as i32);
                rows.insert(i, (receiver.clone(), row));
                self.announce(&receiver.name);
            }
        }
    }

    fn show_more(&self, help: bool) {
        self.more.set_title(&if help {
            gettext("TV Not Listed?")
        } else {
            gettext("Looking for More TVs…")
        });
        self.more_spinner.set_visible(!help);
        self.more_spinner.set_spinning(!help);
        self.more_help.set_visible(help);
        self.more.set_activatable(help);
        self.more.set_action_name(help.then_some("win.add-address"));
        if help {
            self.more.remove_css_class("dim-label");
        } else {
            self.more.add_css_class("dim-label");
        }
    }

    pub fn announce(&self, text: &str) {
        self.stack
            .announce(text, gtk::AccessibleAnnouncementPriority::Low);
    }
}

fn row(receiver: &Receiver) -> adw::ActionRow {
    let row = adw::ActionRow::builder()
        .title(&receiver.name)
        .use_markup(false)
        .build();
    let id = receiver.id().to_variant();
    // The target makes it a radio button.
    let radio = gtk::CheckButton::builder()
        .valign(gtk::Align::Center)
        .action_name("win.receiver")
        .action_target(&id)
        .build();
    radio.update_property(&[gtk::accessible::Property::Label(&receiver.name)]);
    row.add_prefix(&radio);
    row.set_activatable_widget(Some(&radio));
    if receiver.needs_pin {
        row.set_subtitle(&gettext("Needs a PIN"));
    }
    if let Some(address) = &receiver.address {
        if *address != receiver.name {
            row.set_subtitle(address);
        }
        row.add_suffix(&flat_button(
            "user-trash-symbolic",
            &gettext("Remove"),
            "win.remove-address",
            Some(&id),
        ));
    }
    row
}

/// The file to play. Not an `AdwActionRow`: the end of a file's name says as
/// much as its beginning.
fn file_row() -> (adw::Clamp, gtk::Image, gtk::Label) {
    let icon = gtk::Image::new();
    let name = gtk::Label::builder()
        .ellipsize(pango::EllipsizeMode::Middle)
        .hexpand(true)
        .xalign(0.0)
        .build();
    let content = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    content.append(&icon);
    content.append(&name);
    content.append(&flat_button(
        "window-close-symbolic",
        &gettext("Do Not Play This File"),
        "win.discard-file",
        None,
    ));
    content.set_margin_start(12);
    content.set_margin_end(6);
    let row = gtk::ListBoxRow::builder()
        .activatable(false)
        .focusable(false)
        .height_request(50)
        .child(&content)
        .build();
    let list = boxed_list();
    list.append(&row);
    set_margins(&list, 12);
    (clamp(&list), icon, name)
}

fn boxed_list() -> gtk::ListBox {
    gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .build()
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
    let content = adw::ButtonContent::builder()
        .label(label)
        .icon_name(icon)
        .use_underline(true)
        .can_shrink(true)
        .build();
    gtk::Button::builder()
        .child(&content)
        .action_name(action)
        .build()
}

fn flat_button(
    icon: &str,
    tooltip: &str,
    action: &str,
    target: Option<&glib::Variant>,
) -> gtk::Button {
    let button = gtk::Button::builder()
        .icon_name(icon)
        .tooltip_text(tooltip)
        .action_name(action)
        .valign(gtk::Align::Center)
        .css_classes(["flat"])
        .build();
    button.set_action_target_value(target);
    button
}

fn classes(shape: Option<&'static str>, class: Option<&'static str>) -> Vec<&'static str> {
    shape.into_iter().chain(class).collect()
}
