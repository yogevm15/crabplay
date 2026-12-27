//! What the desktop's media controls and the keyboard's media keys see and
//! use, by the D-Bus interface MPRIS
//! (<https://specifications.freedesktop.org/mpris-spec/latest/>): the parts
//! of it that mean something for one file.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use crabplay_core::{PlayState, Playback};
use gtk::glib::Variant;
use gtk::{gio, glib};

use crate::i18n::gettext_with;
use crate::model::Session;
use crate::APP_ID;

const PATH: &str = "/org/mpris/MediaPlayer2";
const ROOT: &str = "org.mpris.MediaPlayer2";
const PLAYER: &str = "org.mpris.MediaPlayer2.Player";
const TRACK: &str = "/io/github/crabplay/Gnome/File";

const INTERFACES: &str = include_str!("mpris.xml");

/// Those that change.
const NEWS: [&str; 3] = ["PlaybackStatus", "Metadata", "CanSeek"];

/// The position may be off by this much without having been moved.
const JUMP: Duration = Duration::from_secs(3);

/// There for the desktop until dropped.
pub struct Mpris {
    bus: gio::DBusConnection,
    objects: Vec<gio::RegistrationId>,
    name: Option<gio::OwnerId>,
    session: Rc<RefCell<Session>>,
}

impl Mpris {
    /// For a `session` whose receiver plays the file. The wishes that come
    /// this way are `win.*` actions of `window`, too. `None` without a bus.
    pub fn new(
        application: &adw::Application,
        window: &adw::ApplicationWindow,
        session: Session,
    ) -> Option<Mpris> {
        let bus = application.dbus_connection()?;
        let node = gio::DBusNodeInfo::for_xml(INTERFACES).expect("the interfaces are valid");
        let session = Rc::new(RefCell::new(session));
        let mut mpris = Mpris {
            bus: bus.clone(),
            objects: Vec::new(),
            name: None,
            session: session.clone(),
        };
        for name in [ROOT, PLAYER] {
            let interface = node.lookup_interface(name)?;
            let (window, called, asked) = (window.clone(), session.clone(), session.clone());
            let object = bus
                .register_object(PATH, &interface)
                .method_call(move |_, _, _, _, method, arguments, call| {
                    // Not while it is carried out: that changes the session.
                    let action = action(&called.borrow(), method, &arguments);
                    match action {
                        Some((action, value)) => {
                            // One that is not possible now does nothing.
                            let _ = WidgetExt::activate_action(&window, action, value.as_ref());
                        }
                        None if method == "Raise" => window.present(),
                        None => {}
                    }
                    call.return_value(None);
                })
                .property(move |_, _, _, _, name| property(&asked.borrow(), name))
                .build();
            mpris.objects.push(object.ok()?);
        }
        let nothing = |_, _: &str| {};
        mpris.name = Some(gio::bus_own_name_on_connection(
            &bus,
            &format!("{ROOT}.{APP_ID}"),
            gio::BusNameOwnerFlags::NONE,
            nothing,
            nothing,
        ));
        Some(mpris)
    }

    /// Tells the desktop what is new.
    pub fn show(&self, now: &Session) {
        let before = self.session.replace(now.clone());
        let news = glib::VariantDict::new(None);
        let mut any = false;
        for name in NEWS {
            let value = property(now, name);
            if value != property(&before, name) {
                news.insert_value(name, &value);
                any = true;
            }
        }
        if any {
            let changed = (PLAYER, news.end(), Vec::<String>::new()).to_variant();
            self.emit(
                "org.freedesktop.DBus.Properties",
                "PropertiesChanged",
                &changed,
            );
        }
        if now.position().abs_diff(before.position()) > JUMP {
            let position = (micros(now.position()),).to_variant();
            self.emit(PLAYER, "Seeked", &position);
        }
    }

    fn emit(&self, interface: &str, signal: &str, value: &Variant) {
        // It fails only without the bus: nobody listens then.
        let _ = self
            .bus
            .emit_signal(None, PATH, interface, signal, Some(value));
    }
}

impl Drop for Mpris {
    fn drop(&mut self) {
        if let Some(name) = self.name.take() {
            gio::bus_unown_name(name);
        }
        for object in self.objects.drain(..) {
            let _ = self.bus.unregister_object(object);
        }
    }
}

fn playback(session: &Session) -> Playback {
    session.playback.unwrap_or_default()
}

fn micros(time: Duration) -> i64 {
    time.as_micros() as i64
}

/// The action for a method, if there is something to do.
fn action(
    session: &Session,
    method: &str,
    arguments: &Variant,
) -> Option<(&'static str, Option<Variant>)> {
    let paused = session.state() == Some(PlayState::Paused);
    let to = |micros: i64| {
        let seconds = micros.max(0) as f64 / 1e6;
        Some(("win.seek", Some(seconds.to_variant())))
    };
    match method {
        "PlayPause" => Some(("win.play-pause", None)),
        "Play" if paused => Some(("win.play-pause", None)),
        "Pause" if !paused => Some(("win.play-pause", None)),
        "Stop" => Some(("win.stop", None)),
        "Seek" => {
            let (by,) = arguments.get::<(i64,)>()?;
            to(micros(session.position()).saturating_add(by))
        }
        "SetPosition" => {
            let (_, position) = arguments.get::<(glib::variant::ObjectPath, i64)>()?;
            to(position)
        }
        _ => None,
    }
}

fn property(session: &Session, name: &str) -> Variant {
    let playback = playback(session);
    match name {
        "Identity" => "CrabPlay".to_variant(),
        "DesktopEntry" => APP_ID.to_variant(),
        "PlaybackStatus" => match session.state() {
            Some(PlayState::Paused) => "Paused".to_variant(),
            _ => "Playing".to_variant(),
        },
        "Metadata" => {
            let data = glib::VariantDict::new(None);
            let track = glib::variant::ObjectPath::try_from(TRACK).expect("a path");
            data.insert("mpris:trackid", track);
            data.insert("xesam:title", session.media.title());
            // Where the desktop shows who made it.
            let receiver = gettext_with("On {}", &session.receiver.name);
            data.insert("xesam:artist", vec![receiver]);
            if let Some(length) = playback.duration {
                data.insert("mpris:length", micros(length));
            }
            if let Some(artwork) = &session.artwork {
                let url = gio::File::for_path(artwork).uri();
                data.insert("mpris:artUrl", url.as_str());
            }
            data.end()
        }
        "Position" => micros(session.position()).to_variant(),
        "CanSeek" => playback.seekable.to_variant(),
        "CanRaise" | "CanControl" | "CanPlay" | "CanPause" => true.to_variant(),
        // CanQuit, HasTrackList, CanGoNext, CanGoPrevious.
        _ => false.to_variant(),
    }
}

#[cfg(test)]
mod tests {
    use crabplay_client::Msg;
    use crabplay_core::Protocol;

    use super::*;
    use crate::model::tests::receiver;
    use crate::model::Media;

    /// At 0:30 of a film of 1:40.
    fn session(state: PlayState) -> Session {
        let film = Media::Video("/films/Tom & Jerry.mkv".into());
        let mut session = Session::new(film, None, receiver("Den", &[Protocol::Dlna]));
        let mut playback = Playback::default();
        playback.state = state;
        playback.position = Duration::from_secs(30);
        playback.duration = Some(Duration::from_secs(100));
        session.update(&Msg::Playback(playback));
        session
    }

    #[test]
    fn a_wish_that_is_fulfilled_does_nothing() {
        let nothing = ().to_variant();
        let does = |state, method| action(&session(state), method, &nothing).is_some();
        for (state, play, pause) in [
            (PlayState::Playing, false, true),
            (PlayState::Paused, true, false),
        ] {
            assert_eq!(does(state, "Play"), play);
            assert_eq!(does(state, "Pause"), pause);
            assert!(does(state, "PlayPause"));
        }
        assert!(!does(PlayState::Playing, "Raise"));
    }

    #[test]
    fn goes_to_a_place_in_the_file() {
        let to = |method, arguments: Variant| {
            let (name, to) = action(&session(PlayState::Playing), method, &arguments)?;
            assert_eq!(name, "win.seek");
            to?.get::<f64>()
        };
        assert_eq!(to("Seek", (5_000_000i64,).to_variant()), Some(35.0));
        assert_eq!(to("Seek", (-90_000_000i64,).to_variant()), Some(0.0));
        let track = glib::variant::ObjectPath::try_from(TRACK).unwrap();
        let position = (track, 1_500_000i64).to_variant();
        assert_eq!(to("SetPosition", position), Some(1.5));
        assert_eq!(to("Seek", ().to_variant()), None);
    }

    #[test]
    fn says_what_plays_where() {
        let session = session(PlayState::Paused);
        let status = property(&session, "PlaybackStatus");
        assert_eq!(status.str(), Some("Paused"));
        assert_eq!(property(&session, "Position").get(), Some(30_000_000i64));
        let data = glib::VariantDict::new(Some(&property(&session, "Metadata")));
        let text = |key| data.lookup_value(key, None).unwrap().print(false);
        assert_eq!(text("xesam:title"), "'Tom & Jerry'");
        assert_eq!(text("xesam:artist"), "['On Den']");
        assert_eq!(text("mpris:length"), "100000000");
    }
}
