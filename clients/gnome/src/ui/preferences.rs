//! The options. All of them are saved at once and count from the next start
//! of a session.

use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;
use crabplay_core::ScreenSource;
use gtk::glib;

use crate::i18n::gettext;
use crate::settings::{Settings, FPS, LATENCIES, SIZES};

type Shared = Rc<RefCell<Settings>>;

pub fn preferences(settings: &Shared) -> adw::PreferencesDialog {
    let now = settings.borrow().clone();

    let sizes: Vec<Option<(u32, u32)>> = std::iter::once(None)
        .chain(SIZES.iter().map(|(_, pixels)| Some(*pixels)))
        .collect();
    let names = std::iter::once(gettext("Automatic"))
        .chain(SIZES.iter().map(|(name, _)| name.to_string()))
        .collect();
    let size = choice(
        settings,
        &gettext("Resolution"),
        names,
        sizes,
        now.size,
        |s, size| s.size = size,
    );

    size.set_subtitle(&gettext("Larger films cannot be paused"));
    let names = LATENCIES.map(|ms| match ms {
        0 => gettext("Automatic"),
        100 => gettext("Shortest (0.1 s)"),
        250 => gettext("Short (0.25 s)"),
        500 => gettext("Medium (0.5 s)"),
        _ => gettext("Long (1 s)"),
    });
    let latency = choice(
        settings,
        &gettext("Delay"),
        names.to_vec(),
        LATENCIES.to_vec(),
        now.latency_ms,
        |s, ms| s.latency_ms = ms,
    );
    latency.set_subtitle(&gettext("Longer is smoother, shorter is faster"));
    let sound = switch(
        settings,
        &gettext("Send _Sound"),
        &gettext("For screen sharing and videos"),
        now.sound,
        |s, on| s.sound = on,
    );
    let general = adw::PreferencesGroup::new();
    general.add(&size);
    general.add(&latency);
    general.add(&sound);

    let fps = choice(
        settings,
        &gettext("Frame Rate"),
        FPS.map(|fps| format!("{fps} fps")).to_vec(),
        FPS.to_vec(),
        now.fps,
        |s, fps| s.fps = fps,
    );
    let screen = adw::PreferencesGroup::builder()
        .title(gettext("Screen Sharing"))
        .build();
    screen.add(&fps);
    // Elsewhere there is no dialog that could ask.
    if ScreenSource::can_pick() {
        screen.add(&switch(
            settings,
            &gettext("_Always Ask What to Share"),
            &gettext(
                "Choose a screen or window each time. When off, your last choice is shared again.",
            ),
            now.pick,
            |s, on| s.pick = on,
        ));
    }

    let hardware = switch(
        settings,
        &gettext("_Hardware Encoding"),
        &gettext("Uses the graphics card if it can. Turn it off if the picture is broken."),
        now.hardware_encoding,
        |s, on| s.hardware_encoding = on,
    );
    let last = adw::PreferencesGroup::new();
    last.add(&hardware);

    let page = adw::PreferencesPage::new();
    page.add(&general);
    page.add(&screen);
    page.add(&last);
    let dialog = adw::PreferencesDialog::new();
    dialog.add(&page);
    dialog
}

/// One of `values`, which have these `names`.
fn choice<T: PartialEq + Copy + 'static>(
    settings: &Shared,
    title: &str,
    names: Vec<String>,
    values: Vec<T>,
    now: T,
    set: fn(&mut Settings, T),
) -> adw::ComboRow {
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let selected = values.iter().position(|v| *v == now).unwrap_or(0);
    let row = adw::ComboRow::builder()
        .title(title)
        .model(&gtk::StringList::new(&names))
        .selected(selected as u32)
        .build();
    // The texts beside the value wrap before it is cut off.
    row.set_list_factory(row.factory().as_ref());
    row.set_factory(Some(&value()));
    let settings = settings.clone();
    row.connect_selected_notify(move |row| {
        if let Some(value) = values.get(row.selected() as usize) {
            change(&settings, |s| set(s, *value));
        }
    });
    row
}

/// Shows a name in full.
fn value() -> gtk::SignalListItemFactory {
    let item = |object: &glib::Object| object.clone().downcast::<gtk::ListItem>();
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(move |_, object| {
        if let Ok(item) = item(object) {
            item.set_child(Some(&gtk::Label::new(None)));
        }
    });
    factory.connect_bind(move |_, object| {
        let Ok(item) = item(object) else { return };
        let name = item.item().and_downcast::<gtk::StringObject>();
        if let (Some(label), Some(name)) = (item.child().and_downcast::<gtk::Label>(), name) {
            label.set_label(&name.string());
        }
    });
    factory
}

fn switch(
    settings: &Shared,
    title: &str,
    subtitle: &str,
    now: bool,
    set: fn(&mut Settings, bool),
) -> adw::SwitchRow {
    let row = adw::SwitchRow::builder()
        .title(title)
        .use_underline(true)
        .subtitle(subtitle)
        .active(now)
        .build();
    let settings = settings.clone();
    row.connect_active_notify(move |row| change(&settings, |s| set(s, row.is_active())));
    row
}

fn change(settings: &Shared, change: impl FnOnce(&mut Settings)) {
    let mut settings = settings.borrow_mut();
    change(&mut settings);
    settings.save();
}
