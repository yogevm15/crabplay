//! The controls for a file that the receiver plays by itself.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use crabplay_client::clock;
use crabplay_core::PlayState;
use gtk::{gdk, glib};

use crate::i18n::gettext;
use crate::model::Session;

pub struct Player {
    pub widget: gtk::Box,
    pub toggle: gtk::Button,
    back: gtk::Button,
    forward: gtk::Button,
    /// Where the file is, and to go somewhere else in it.
    slider: gtk::Scale,
    /// The first of that alone.
    bar: gtk::ProgressBar,
    elapsed: gtk::Label,
    length: gtk::Label,
    drag: Rc<Drag>,
}

/// A pointer on the slider.
#[derive(Default)]
struct Drag {
    down: Cell<bool>,
    /// Where it was dragged to, in seconds.
    to: Cell<Option<f64>>,
}

impl Drag {
    fn end(&self) -> Option<f64> {
        self.down.set(false);
        self.to.take()
    }
}

/// The keys for its actions, while it is there.
pub fn keys() -> [(&'static str, &'static str); 3] {
    let (back, forward) = match gtk::Widget::default_direction() {
        // Time runs the other way there.
        gtk::TextDirection::Rtl => ("Right", "Left"),
        _ => ("Left", "Right"),
    };
    [
        ("win.play-pause", "space"),
        ("win.skip-back", back),
        ("win.skip-forward", forward),
    ]
}

impl Player {
    pub fn new() -> Player {
        let slider = gtk::Scale::new(gtk::Orientation::Horizontal, gtk::Adjustment::NONE);
        slider.set_increments(10.0, 60.0);
        // As wide as the times below it.
        slider.add_css_class("position");
        // In the same place.
        let bar = gtk::ProgressBar::builder()
            .margin_top(18)
            .margin_bottom(12)
            .build();
        let position = gettext("Position");
        slider.update_property(&[gtk::accessible::Property::Label(&position)]);
        bar.update_property(&[gtk::accessible::Property::Label(&position)]);

        let elapsed = time(gtk::Align::Start);
        let length = time(gtk::Align::End);
        let times = gtk::Box::builder().homogeneous(true).build();
        times.append(&elapsed);
        times.append(&length);

        let back = button("media-seek-backward-symbolic", "win.skip-back");
        back.set_tooltip_text(Some(&gettext("Back 10 Seconds")));
        let toggle = button("media-playback-pause-symbolic", "win.play-pause");
        toggle.add_css_class("play");
        let forward = button("media-seek-forward-symbolic", "win.skip-forward");
        forward.set_tooltip_text(Some(&gettext("Forward 10 Seconds")));
        let buttons = gtk::Box::builder()
            .spacing(18)
            .halign(gtk::Align::Center)
            .margin_top(6)
            .build();
        for button in [&back, &toggle, &forward] {
            buttons.append(button);
        }

        let widget = gtk::Box::new(gtk::Orientation::Vertical, 0);
        widget.append(&slider);
        widget.append(&bar);
        widget.append(&times);
        widget.append(&buttons);

        let drag = Rc::<Drag>::default();
        follow_pointer(&slider, &drag);
        let (d, label) = (drag.clone(), elapsed.clone());
        slider.connect_change_value(move |slider, _, to| {
            let to = to.clamp(0.0, slider.adjustment().upper());
            if d.down.get() {
                d.to.set(Some(to));
                slider.set_value(to);
                label.set_label(&clock(Duration::from_secs_f64(to)));
            } else {
                seek(slider, to);
            }
            glib::Propagation::Stop
        });
        Player {
            widget,
            toggle,
            back,
            forward,
            slider,
            bar,
            elapsed,
            length,
            drag,
        }
    }

    pub fn show(&self, session: &Session) {
        let playback = session.playback.unwrap_or_default();
        let paused = session.state() == Some(PlayState::Paused);
        let (icon, label) = if paused {
            ("media-playback-start-symbolic", gettext("Play"))
        } else {
            ("media-playback-pause-symbolic", gettext("Pause"))
        };
        self.toggle.set_icon_name(icon);
        self.toggle.set_tooltip_text(Some(&label));
        for button in [&self.back, &self.forward] {
            button.set_visible(playback.seekable);
        }

        let length = playback.duration.filter(|length| !length.is_zero());
        self.slider
            .set_visible(length.is_some() && playback.seekable);
        self.bar.set_visible(length.is_some() && !playback.seekable);
        self.length.set_visible(length.is_some());
        // The user has it.
        if self.drag.down.get() {
            return;
        }
        let position = session.position();
        self.elapsed.set_label(&clock(position));
        self.elapsed.set_halign(match length {
            Some(_) => gtk::Align::Start,
            None => gtk::Align::Center,
        });
        if let Some(length) = length {
            self.length.set_label(&clock(length));
            self.slider.set_range(0.0, length.as_secs_f64());
            self.slider.set_value(position.as_secs_f64());
            let part = position.as_secs_f64() / length.as_secs_f64();
            self.bar.set_fraction(part.min(1.0));
            let text = clock(position);
            for part in [
                self.slider.upcast_ref::<gtk::Accessible>(),
                self.bar.upcast_ref(),
            ] {
                part.update_property(&[gtk::accessible::Property::ValueText(&text)]);
            }
        }
    }
}

/// Notes when a pointer holds the slider, and goes where it lets go. Gestures
/// do not hear of that: the slider has its own, which claims the pointer.
fn follow_pointer(slider: &gtk::Scale, drag: &Rc<Drag>) {
    let events = gtk::EventControllerLegacy::new();
    events.set_propagation_phase(gtk::PropagationPhase::Capture);
    let (slider_, d) = (slider.downgrade(), drag.clone());
    events.connect_event(move |_, event| {
        use gdk::EventType::*;
        match event.event_type() {
            ButtonPress | TouchBegin => d.down.set(true),
            ButtonRelease | TouchEnd => {
                if let (Some(slider), Some(to)) = (slider_.upgrade(), d.end()) {
                    seek(&slider, to);
                }
            }
            TouchCancel | GrabBroken => {
                d.end();
            }
            _ => {}
        }
        glib::Propagation::Proceed
    });
    slider.add_controller(events);
    // When the session ends meanwhile, nobody hears of the release.
    let drag = drag.clone();
    slider.connect_unmap(move |_| {
        drag.end();
    });
}

fn seek(slider: &gtk::Scale, to: f64) {
    // It fails only for an action that is not there.
    let _ = slider.activate_action("win.seek", Some(&to.to_variant()));
}

fn time(align: gtk::Align) -> gtk::Label {
    gtk::Label::builder()
        .halign(align)
        .css_classes(["caption", "numeric", "dim-label"])
        .build()
}

fn button(icon: &str, action: &str) -> gtk::Button {
    gtk::Button::builder()
        .icon_name(icon)
        .action_name(action)
        .valign(gtk::Align::Center)
        .css_classes(["circular"])
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::tests::receiver;
    use crate::model::Media;
    use crate::ui::tests::on_display;
    use crabplay_client::Msg;
    use crabplay_core::{Playback, Protocol};

    /// At `position` of a film of 100 s.
    fn film(position: u64) -> Session {
        let tv = receiver("TV", &[Protocol::Dlna]);
        let mut session = Session::new(Media::Video("/films/a.mkv".into()), None, tv);
        let mut now = Playback::default();
        now.state = PlayState::Playing;
        now.position = Duration::from_secs(position);
        now.duration = Some(Duration::from_secs(100));
        now.seekable = true;
        session.update(&Msg::Playback(now));
        session
    }

    #[test]
    fn a_session_that_ends_takes_the_slider_from_the_user() {
        on_display(|| {
            let player = Player::new();
            let window = gtk::Window::builder().child(&player.widget).build();
            player.show(&film(10));
            window.present();
            assert!(player.slider.is_mapped());

            // The user drags it.
            player.drag.down.set(true);
            player.drag.to.set(Some(90.0));
            player.show(&film(11));
            assert_eq!(player.slider.value(), 10.0);

            player.widget.set_visible(false);
            player.widget.set_visible(true);
            player.show(&film(5));
            assert_eq!(player.slider.value(), 5.0);
            assert_eq!(player.drag.to.get(), None);
            window.destroy();
        });
    }
}
