//! The small dialogs.

use std::cell::Cell;

use adw::prelude::*;
use crabplay_core::Protocol;

use super::player;
use crate::i18n::{gettext, gettext_with};
use crate::model::Receiver;
use crate::APP_ID;

const REPOSITORY: &str = "https://github.com/yogevm15/crabplay";

/// Asks for the PIN `receiver` shows, `again` after a wrong one. `answer`
/// gets it, or is dropped when the user gives up.
pub fn pin(receiver: &str, again: bool, answer: impl FnOnce(String) + 'static) -> adw::AlertDialog {
    let entry = gtk::Entry::builder()
        .input_purpose(gtk::InputPurpose::Digits)
        .activates_default(true)
        .css_classes(["pin", "numeric"])
        .build();
    gtk::prelude::EntryExt::set_alignment(&entry, 0.5);
    let label = gettext("PIN");
    entry.update_property(&[gtk::accessible::Property::Label(&label)]);
    // Receivers have PINs of different lengths.
    let complete = |pin: &str| !pin.is_empty() && pin.chars().all(|c| c.is_ascii_digit());
    ask(
        &gettext_with("Pair With {}", receiver),
        &if again {
            gettext("Wrong PIN. Enter the one your TV shows now.")
        } else {
            gettext("Enter the PIN your TV shows.")
        },
        &gettext("_Pair"),
        entry,
        complete,
        answer,
    )
}

/// Offers the ways to connect to `receiver`; `choose` gets each choice, `None`
/// for the automatic one.
pub fn method(
    receiver: &Receiver,
    choose: impl Fn(Option<Protocol>) + Clone + 'static,
) -> adw::Dialog {
    let group = adw::PreferencesGroup::new();
    let automatic = (
        None,
        gettext("Automatic (recommended)"),
        gettext("Uses what works best."),
    );
    let methods = receiver.methods().into_iter().map(|method| {
        let text = receiver.trade_off(method);
        (Some(method), method.to_string(), text)
    });
    // Not one that it does not have now.
    let choice = receiver.choice();
    let mut first: Option<gtk::CheckButton> = None;
    for (method, name, text) in std::iter::once(automatic).chain(methods) {
        let radio = gtk::CheckButton::builder()
            .valign(gtk::Align::Center)
            .active(method == choice)
            .build();
        radio.set_group(first.as_ref());
        radio.update_property(&[
            gtk::accessible::Property::Label(&name),
            gtk::accessible::Property::Description(&text),
        ]);
        let choose = choose.clone();
        radio.connect_toggled(move |radio| {
            if radio.is_active() {
                choose(method);
            }
        });
        let row = adw::ActionRow::builder()
            .title(&name)
            .subtitle(&text)
            .activatable_widget(&radio)
            .build();
        row.add_prefix(&radio);
        group.add(&row);
        first.get_or_insert(radio);
    }
    super::set_margins(&group, 12);
    group.set_margin_bottom(24);
    // The window's least: the dialog is as high as the texts are at that width.
    group.set_width_request(336);
    let page = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .propagate_natural_height(true)
        .child(&group)
        .build();
    let view = adw::ToolbarView::new();
    view.add_top_bar(&adw::HeaderBar::new());
    view.set_content(Some(&page));
    adw::Dialog::builder()
        .title(gettext_with("How to Connect to {}", &receiver.name))
        .content_width(420)
        .child(&view)
        .build()
}

/// Asks for the address of a receiver that is not found.
pub fn address(answer: impl FnOnce(String) + 'static) -> adw::AlertDialog {
    let entry = gtk::Entry::builder()
        .placeholder_text("192.168.1.20")
        .activates_default(true)
        .build();
    let label = gettext("IP address");
    entry.update_property(&[gtk::accessible::Property::Label(&label)]);
    ask(
        &gettext("Add by Address"),
        &gettext(
            "TVs and speakers appear by themselves when they are switched on and on the same network as this computer. Guest networks and VPNs can hide them.\n\nYou can also enter the IP address. It is in the network settings of your TV.",
        ),
        &gettext("_Add"),
        entry,
        is_address,
        answer,
    )
}

/// `192.168.1.20`, `192.168.1.20:7000`, `fe80::1` or `[fe80::1]:7000`.
fn is_address(text: &str) -> bool {
    text.parse::<std::net::IpAddr>().is_ok() || text.parse::<std::net::SocketAddr>().is_ok()
}

fn ask(
    heading: &str,
    body: &str,
    accept: &str,
    entry: gtk::Entry,
    valid: fn(&str) -> bool,
    answer: impl FnOnce(String) + 'static,
) -> adw::AlertDialog {
    let dialog = adw::AlertDialog::new(Some(heading), Some(body));
    dialog.set_extra_child(Some(&entry));
    dialog.set_focus(Some(&entry));
    dialog.add_responses(&[("cancel", &gettext("_Cancel")), ("accept", accept)]);
    dialog.set_response_appearance("accept", adw::ResponseAppearance::Suggested);
    dialog.set_response_enabled("accept", false);
    dialog.set_default_response(Some("accept"));
    dialog.set_close_response("cancel");

    let weak = dialog.downgrade();
    entry.connect_changed(move |entry| {
        if let Some(dialog) = weak.upgrade() {
            dialog.set_response_enabled("accept", valid(entry.text().trim()));
        }
    });
    let answer = Cell::new(Some(answer));
    dialog.connect_response(None, move |_, response| {
        let answer = answer.take();
        if let (Some(answer), "accept") = (answer, response) {
            answer(entry.text().trim().to_owned());
        }
    });
    dialog
}

pub fn about() -> adw::AboutDialog {
    let about = adw::AboutDialog::builder()
        .application_name("CrabPlay")
        .application_icon(APP_ID)
        .version(env!("CARGO_PKG_VERSION"))
        .developer_name(gettext("The CrabPlay contributors"))
        .comments(gettext(
            "Shares the screen and plays videos and music on TVs and speakers.",
        ))
        .website(REPOSITORY)
        .issue_url(format!("{REPOSITORY}/issues"))
        .license_type(gtk::License::Apache20)
        .build();
    about.add_legal_section("crabplay-fairplay", None, gtk::License::Lgpl30, None);
    about
}

pub fn shortcuts() -> gtk::ShortcutsWindow {
    let groups = [
        (
            gettext("Playing"),
            vec![
                (gettext("Share the screen"), "win.share-screen"),
                (gettext("Play a video"), "win.play-video"),
                (gettext("Play music"), "win.play-music"),
                (gettext("Pause or play on"), "win.play-pause"),
                (gettext("Back 10 seconds"), "win.skip-back"),
                (gettext("Forward 10 seconds"), "win.skip-forward"),
                (gettext("Stop"), "win.stop"),
                (gettext("Try again"), "win.try-again"),
            ],
        ),
        (
            gettext("General"),
            vec![
                (gettext("Add a TV or speaker by address"), "win.add-address"),
                (gettext("Preferences"), "win.preferences"),
                (gettext("Keyboard shortcuts"), "win.show-help-overlay"),
                (gettext("Quit"), "app.quit"),
            ],
        ),
    ];
    let section = gtk::ShortcutsSection::builder().visible(true).build();
    for (title, shortcuts) in groups {
        let group = gtk::ShortcutsGroup::builder().title(title).build();
        for (title, action) in shortcuts {
            let shortcut = gtk::ShortcutsShortcut::builder().title(title).build();
            match player::keys().into_iter().find(|(name, _)| *name == action) {
                Some((_, key)) => shortcut.set_accelerator(Some(key)),
                None => shortcut.set_action_name(Some(action)),
            }
            group.add_shortcut(&shortcut);
        }
        section.add_group(&group);
    }
    let window = gtk::ShortcutsWindow::builder().modal(true).build();
    window.add_section(&section);
    window
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::tests::receiver;
    use crate::ui::tests::on_display;

    /// Under `widget`.
    fn chosen(widget: &gtk::Widget) -> usize {
        let radio = widget.downcast_ref::<gtk::CheckButton>();
        let own = radio.is_some_and(CheckButtonExt::is_active);
        let children = std::iter::successors(widget.first_child(), |w| w.next_sibling());
        usize::from(own) + children.map(|w| chosen(&w)).sum::<usize>()
    }

    #[test]
    fn one_method_is_always_chosen() {
        on_display(|| {
            use Protocol::*;
            for method in [None, Some(Dlna), Some(Miracast)] {
                let tv = Receiver {
                    chosen: method,
                    ..receiver("TV", &[AirPlay, Dlna])
                };
                let dialog = super::method(&tv, |_| {});
                assert_eq!(chosen(&dialog.child().unwrap()), 1, "{method:?}");
            }
        });
    }

    #[test]
    fn addresses() {
        for good in ["192.168.1.20", "10.0.0.7:7000", "fe80::1", "[fe80::1]:7000"] {
            assert!(is_address(good), "{good}");
        }
        for bad in ["", "192.168.1", "Living Room", "10.0.0.7:x"] {
            assert!(!is_address(bad), "{bad}");
        }
    }
}
