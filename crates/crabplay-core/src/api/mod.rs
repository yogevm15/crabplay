//! The public API: discovery, pairing, and sessions that stream to
//! receivers.

mod discovery;
mod options;
mod session;
pub(crate) mod stream;

use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;

pub use discovery::{choose_protocol, discover, discover_with, Discovery};
pub use options::{Input, Options, PixelFormat};
pub use session::{ReceiverInfo, Session, SessionState, Stopper};
pub use stream::{AudioWriter, ConfigFormat, Frame, FrameBuffer, Stream, Written, H264};

use crate::error::{Error, Result};
use crate::events::{Event, Paired, PinRequest, Unpaired};
use crate::media::item::Item;
use crate::net::discover::DeviceInfo;
use crate::net::probe;
use crate::net::target::{parse_addr, protocol_at, Wanted};
use crate::opts::{InputSpec, PlayOptions, ScreenTarget};
use crate::session::Frames;

/// The session callback of `options`, if any.
fn callback(options: &Options) -> Option<session::Callback> {
    let f = options.on_event.clone()?;
    Some(Box::new(move |e: &Event| {
        (f.lock().unwrap_or_else(|e| e.into_inner()))(e)
    }))
}

// ---------------------------------------------------------------------------
// Pairing

/// Pairs with an AirPlay receiver (`airplay`): the TV shows a PIN, which
/// `on_pin` returns (`None`: give up). Blocks until done. The pairing is
/// kept in the default storage; see [`pair_with`].
pub fn pair(target: &str, on_pin: impl FnMut(&PinRequest) -> Option<String>) -> Result<Paired> {
    pair_with(target, &Options::new(), on_pin)
}

/// [`pair`] with the storage (and events) of `options`.
pub fn pair_with(
    target: &str,
    options: &Options,
    on_pin: impl FnMut(&PinRequest) -> Option<String>,
) -> Result<Paired> {
    pair_wanted(&Wanted::Name(target.to_owned()), options, on_pin)
}

fn pair_wanted(
    target: &Wanted,
    options: &Options,
    mut on_pin: impl FnMut(&PinRequest) -> Option<String>,
) -> Result<Paired> {
    let ctx = options.ctx();
    let paired = crate::airplay::pair::pair(target, None, &ctx, &mut |req| {
        on_pin(req).ok_or_else(|| Error::usage("no PIN entered").with_code("pin-missing"))
    })?;
    if let Some(mut on_event) = callback(options) {
        on_event(&Event::Paired(paired.clone()));
    }
    Ok(paired)
}

/// Asks the receiver at `address` who it is and what it speaks, for one that
/// discovery does not find. An `ip:port` is asked for one protocol only, as in
/// [`Options::to`]. One that does not say its name has the address for it.
/// Blocks for up to a few seconds.
pub fn probe(address: &str, options: &Options) -> Result<DeviceInfo> {
    let receiver = match (address.parse(), parse_addr(address)) {
        (Ok(ip), _) => probe::probe(ip)?,
        (_, Some(addr)) => probe::ask(protocol_at(&addr), addr)?,
        _ => return Err(Error::usage(format!("{address:?} is not an IP address"))),
    };
    Ok(discovery::info(receiver, &options.ctx().storage))
}

/// Forgets the pairing with `target` (a name or an address) in the
/// storage of `options`.
pub fn unpair(target: &str, options: &Options) -> Result<Vec<Unpaired>> {
    crate::airplay::pair::unpair(target, &options.ctx())
}

/// Where a [`Pairing`] is.
#[derive(Debug)]
#[non_exhaustive]
pub enum PairingState {
    /// Finding the receiver, starting pair-setup.
    Connecting,
    /// The TV shows a PIN: pass it to [`Pairing::submit_pin`].
    NeedPin(PinRequest),
    /// Paired and verified.
    Done(Paired),
    /// It failed.
    Failed(Error),
}

/// Pairing over several frames of a program's UI: [`state`](Pairing::state)
/// says what it needs.
pub struct Pairing {
    state: Arc<Mutex<PairingState>>,
    pin: mpsc::Sender<Option<String>>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for Pairing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pairing")
            .field("state", &*self.lock())
            .finish_non_exhaustive()
    }
}

impl Pairing {
    /// Starts pairing with `target` on a thread of its own.
    pub fn start(target: &str, options: &Options) -> Result<Pairing> {
        let state = Arc::new(Mutex::new(PairingState::Connecting));
        let (tx, rx) = mpsc::channel::<Option<String>>();
        let (s, target, opts) = (state.clone(), target.to_owned(), options.clone());
        let thread = std::thread::Builder::new()
            .name("crabplay-pairing".into())
            .spawn(move || {
                let set = |st: PairingState| *s.lock().unwrap_or_else(|e| e.into_inner()) = st;
                let r = pair_with(&target, &opts, |req| {
                    set(PairingState::NeedPin(req.clone()));
                    let pin = rx.recv().ok().flatten();
                    set(PairingState::Connecting);
                    pin
                });
                set(match r {
                    Ok(p) => PairingState::Done(p),
                    Err(e) => PairingState::Failed(e),
                });
            })
            .map_err(|e| Error::io("spawn the pairing thread", e))?;
        Ok(Pairing {
            state,
            pin: tx,
            thread: Some(thread),
        })
    }

    fn lock(&self) -> MutexGuard<'_, PairingState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The current state (a copy).
    pub fn state(&self) -> PairingState {
        match &*self.lock() {
            PairingState::Connecting => PairingState::Connecting,
            PairingState::NeedPin(r) => PairingState::NeedPin(r.clone()),
            PairingState::Done(p) => PairingState::Done(p.clone()),
            PairingState::Failed(e) => PairingState::Failed(e.clone_lossy()),
        }
    }

    /// The PIN the TV shows.
    pub fn submit_pin(&self, pin: &str) -> Result<()> {
        if !matches!(*self.lock(), PairingState::NeedPin(_)) {
            return Err(Error::usage("the pairing does not wait for a PIN"));
        }
        self.pin
            .send(Some(pin.trim().to_owned()))
            .map_err(|_| Error::closed("the pairing ended"))
    }

    /// Gives up (when it waits for a PIN; a running exchange ends by
    /// itself).
    pub fn cancel(&self) {
        let _ = self.pin.send(None);
    }

    /// Waits until the pairing is done.
    pub fn wait(mut self) -> Result<Paired> {
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        match self.state() {
            PairingState::Done(p) => Ok(p),
            PairingState::Failed(e) => Err(e),
            _ => Err(Error::closed("the pairing ended")),
        }
    }
}

impl Drop for Pairing {
    fn drop(&mut self) {
        self.cancel();
    }
}

// ---------------------------------------------------------------------------
// Sessions

/// Starts a [`Session`] or a [`Stream`] and waits until its receivers are
/// connected; pairs an AirPlay receiver that needs it first when `options`
/// has `on_pin`.
fn connected<S>(
    options: &Options,
    start: impl Fn() -> Result<S>,
    wait_connected: impl Fn(&mut S) -> Result<()>,
) -> Result<S> {
    options.check()?;
    let stopped = || options.stopper.as_ref().is_some_and(Stopper::stopped);
    if stopped() {
        return Err(session::stopped_error());
    }
    let mut s = start()?;
    let Err(e) = wait_connected(&mut s) else {
        return Ok(s);
    };
    drop(s);
    let paired = pair_on_demand(options, e);
    if stopped() {
        return Err(session::stopped_error());
    }
    paired?;
    let mut s = start()?;
    wait_connected(&mut s)?;
    Ok(s)
}

fn start_session(
    options: &Options,
    start: impl Fn(&Options) -> Result<Session>,
) -> Result<Session> {
    connected(options, || start(options), Session::wait_connected)
}

/// When `e` says a receiver needs pairing and `options` can ask for the
/// PIN, pairs it (`Ok`: try again); otherwise `e`.
fn pair_on_demand(options: &Options, e: Error) -> Result<()> {
    if let (Some("pairing-required"), Some(device), Some(f)) =
        (e.code(), e.device(), options.on_pin.clone())
    {
        info!("{device} needs pairing");
        let named = Wanted::Name(device.to_owned());
        let wanted = match options.to.as_slice() {
            // Discovery may not know one that was given by its address.
            [only] => Some(only),
            several => several.iter().find(|w| w.to_string() == device),
        };
        pair_wanted(wanted.unwrap_or(&named), options, |req| {
            (f.lock().unwrap_or_else(|e| e.into_inner()))(req)
        })?;
        return Ok(());
    }
    Err(e)
}

/// Streams the program's own frames and sound ([`Stream`]); blocks until
/// the receivers are connected (seconds). See [`Stream::start`] to keep
/// rendering meanwhile.
pub fn stream(options: Options) -> Result<Stream> {
    connected(
        &options,
        || Stream::start(options.clone()),
        Stream::wait_connected,
    )
}

/// Starts a session that plays `opts` (its frames from `frames`).
fn spawn(options: &Options, opts: PlayOptions, frames: Frames) -> Result<Session> {
    Session::spawn(
        move |ctx| crate::session::play(opts, frames, ctx),
        options.ctx(),
        callback(options),
    )
}

/// Plays a file, a URL or an ffmpeg input to the receivers; blocks until
/// they are connected. A receiver that plays files by itself gets the file as
/// it is, if it is the only one, and [`Event::Playback`] tells how it goes; the
/// others, or one that refuses it, get a picture encoded here.
pub fn play(input: Input, options: Options) -> Result<Session> {
    start_session(&options, |o| {
        spawn(o, o.play_options(input.spec()), Frames::none())
    })
}

/// The built-in test pattern (colour bars, a clock and a beep every
/// second, for measuring latency); blocks until the receivers are
/// connected.
pub fn test_pattern(options: Options) -> Result<Session> {
    start_session(&options, |o| {
        spawn(o, o.play_options(InputSpec::TestPattern), Frames::none())
    })
}

/// Plays an audio file or URL until it ends: as [`play`] does, but the picture
/// is a generated title card.
pub fn play_audio(path: impl AsRef<std::path::Path>, options: Options) -> Result<Session> {
    let path = path.as_ref();
    if options.no_audio {
        return Err(Error::usage("audio playback requires audio"));
    }
    if !path.is_file() && !path.to_string_lossy().contains("://") {
        return Err(
            Error::not_found(format!("{}: no such file", path.display()))
                .with_code("input-not-found"),
        );
    }
    start_session(&options, |o| {
        spawn(
            o,
            o.play_options(InputSpec::Audio(path.as_os_str().to_owned())),
            Frames::none(),
        )
    })
}

/// Has the receiver play `item` by itself: it fetches the file from here, in
/// its own quality, and can pause and seek ([`Options::remote`]). Blocks until
/// the receiver is connected. Fails when it can only be sent a picture that is
/// encoded here, for which there is [`play`].
pub fn play_item(item: Item, options: Options) -> Result<Session> {
    let item = Arc::new(item);
    start_session(&options, |o| {
        let (item, to, opts) = (item.clone(), o.to.clone(), o.file_options());
        Session::spawn(
            move |ctx| crate::session::play_item(&item, &to, &opts, ctx),
            o.ctx(),
            callback(o),
        )
    })
}

/// What [`screen`] captures.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum ScreenSource {
    /// The main screen. On Wayland, the screen or window the user chose in
    /// the desktop's dialog, which is asked only once.
    #[default]
    Main,
    /// Screen N (1 is the main one).
    Display(u32),
    /// The first window whose title contains this text, in any case (X11
    /// and Windows; on Wayland the desktop's dialog chooses).
    Window(String),
    /// The window with this ID: an X11 window ID or an `HWND`. Unlike its
    /// title, it stays the same ([`screen_sources`] has it).
    WindowId(u64),
    /// Ask the user (the desktop's picker; Wayland asks again even when a
    /// choice was remembered).
    Pick,
}

/// Something to share, for a program's own picker ([`screen_sources`]).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Shareable {
    /// A screen and its place on the desktop, in pixels.
    Screen {
        /// What to give to [`screen`].
        source: ScreenSource,
        /// The left edge.
        x: i32,
        /// The top edge.
        y: i32,
        /// The width.
        width: u32,
        /// The height.
        height: u32,
    },
    /// An open window.
    Window {
        /// What to give to [`screen`].
        source: ScreenSource,
        /// Its title.
        title: String,
    },
}

impl Shareable {
    /// What to give to [`screen`] to share it.
    pub fn source(&self) -> &ScreenSource {
        match self {
            Shareable::Screen { source, .. } | Shareable::Window { source, .. } => source,
        }
    }
}

/// The screens and the open windows, topmost first. Empty where the desktop
/// has a picker of its own ([`ScreenSource::Pick`]) or ffmpeg's capture has
/// none to offer: this lists them on Windows only.
pub fn screen_sources() -> Vec<Shareable> {
    #[cfg(all(windows, feature = "ffmpeg"))]
    {
        use crate::media::windows;
        let screens = windows::screens().into_iter().zip(1..);
        let screens = screens.map(|(s, n)| Shareable::Screen {
            source: ScreenSource::Display(n),
            x: s.x,
            y: s.y,
            width: s.width,
            height: s.height,
        });
        let windows = windows::open_windows().into_iter();
        let windows = windows.map(|w| Shareable::Window {
            source: ScreenSource::WindowId(w.handle as u64),
            title: w.title,
        });
        screens.chain(windows).collect()
    }
    #[cfg(not(all(windows, feature = "ffmpeg")))]
    Vec::new()
}

/// The ffmpeg that sessions use without [`Options::ffmpeg_path`], if there
/// is one: `$CRABPLAY_FFMPEG`, next to the program, or on `PATH`.
#[cfg(feature = "ffmpeg")]
pub fn find_ffmpeg() -> Option<std::path::PathBuf> {
    crate::media::ffmpeg::locate(None).ok()
}

/// Mirrors a screen or a window natively: the desktop's ScreenCast portal
/// and PipeWire on Wayland (feature `portal`), ffmpeg's screen capture
/// elsewhere (x11grab, ddagrab/gfxcapture, avfoundation). Blocks until the
/// receivers are connected, which on Wayland includes the user answering
/// the desktop's share dialog.
pub fn screen(source: ScreenSource, options: Options) -> Result<Session> {
    let target = match source {
        ScreenSource::Main => ScreenTarget::Display(1),
        ScreenSource::Display(n) => ScreenTarget::Display(n.max(1)),
        ScreenSource::Window(t) => ScreenTarget::Window(t),
        ScreenSource::WindowId(id) => ScreenTarget::WindowId(id),
        ScreenSource::Pick => ScreenTarget::Pick,
    };
    start_session(&options, |o| {
        // `session::screen` sets the input.
        let (opts, target) = (
            o.play_options(InputSpec::FfmpegArgs(Vec::new())),
            target.clone(),
        );
        Session::spawn(
            move |ctx| crate::session::screen(target, opts, ctx),
            o.ctx(),
            callback(o),
        )
    })
}

impl ScreenSource {
    /// Whether [`ScreenSource::Pick`] works: the desktop has a dialog to
    /// choose what to share.
    pub fn can_pick() -> bool {
        #[cfg(all(target_os = "linux", feature = "portal"))]
        return crate::media::portal::wayland_session();
        #[cfg(not(all(target_os = "linux", feature = "portal")))]
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::airplay::fake_mirror::{Behaviour, FakeMirror};
    use crate::airplay::pairing::fake::{Config, FakeReceiver};
    use crate::events::{ConnectedEvent, EndReason};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[test]
    fn the_receiver_at_an_address() {
        let fake = FakeMirror::start(Behaviour::default());
        let options = Options::new().storage(crate::Storage::memory());
        let tv = probe(&fake.addr.to_string(), &options).unwrap();
        assert_eq!(tv.name, "Fake TV");
        assert_eq!(
            tv.protocols(crate::Kind::Screen),
            [crate::Protocol::AirPlay]
        );
        let e = probe("Living Room", &options).unwrap_err();
        assert_eq!(e.kind(), crate::ErrorKind::Usage);
    }

    /// A receiver that accepts connections and never answers.
    fn silent_receiver() -> (std::net::TcpListener, String) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap().to_string();
        (l, addr)
    }

    #[test]
    fn a_stopper_cancels_connecting() {
        let (_listener, addr) = silent_receiver();
        let stopper = Stopper::new();
        let options = Options::new()
            .to(addr)
            .storage(crate::Storage::memory())
            .h264(640, 480, 30)
            .stopper(stopper.clone());
        let start = std::thread::spawn(move || stream(options).map(drop));
        std::thread::sleep(Duration::from_millis(200));
        assert!(!start.is_finished());
        let t0 = std::time::Instant::now();
        stopper.stop();
        let e = start.join().unwrap().unwrap_err();
        assert_eq!(e.code(), Some("stopped"));
        // Not the 15 s the connection would wait for its answer.
        assert!(t0.elapsed() < Duration::from_secs(10), "{:?}", t0.elapsed());
    }

    #[test]
    fn a_used_stopper_starts_nothing() {
        let stopper = Stopper::new();
        stopper.stop();
        let r = connected(
            &Options::new().stopper(stopper.clone()),
            || -> Result<Session> { panic!("started") },
            Session::wait_connected,
        );
        assert_eq!(r.unwrap_err().code(), Some("stopped"));
    }

    /// A session that needs a pairing first, then runs until stopped.
    fn unpaired_session(options: &Options, addr: &str, attempts: &AtomicUsize) -> Result<Session> {
        let paired = attempts.fetch_add(1, Ordering::SeqCst) > 0;
        let addr = addr.to_owned();
        let job = move |ctx: &crate::ctx::Ctx| {
            if !paired {
                return Err(Error::auth("not paired")
                    .with_code("pairing-required")
                    .with_device(addr));
            }
            ctx.events.emit(Event::Connected(ConnectedEvent {
                receivers: Vec::new(),
                picture: None,
            }));
            while !ctx.stop.requested() {
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(())
        };
        Session::spawn(job, options.ctx(), None)
    }

    #[test]
    fn the_stopper_outlives_the_retry_after_pairing() {
        let tv = FakeReceiver::start(Config::default());
        let addr = tv.addr.to_string();
        let stopper = Stopper::new();
        let options = Options::new()
            .storage(crate::Storage::memory())
            .stopper(stopper.clone())
            .on_pin(|_| Some("1234".into()));
        let attempts = AtomicUsize::new(0);
        let session = start_session(&options, |o| unpaired_session(o, &addr, &attempts)).unwrap();
        assert!(!stopper.stopped());
        assert!(!session.wait_timeout(Duration::from_millis(50)));
        stopper.stop();
        assert_eq!(session.wait().unwrap().reason, EndReason::Stopped);
    }

    #[test]
    fn stopping_at_the_pin_prompt_is_a_stop() {
        let tv = FakeReceiver::start(Config::default());
        let addr = tv.addr.to_string();
        let stopper = Stopper::new();
        let stop = stopper.clone();
        let options = Options::new()
            .storage(crate::Storage::memory())
            .stopper(stopper.clone())
            .on_pin(move |_| {
                stop.stop();
                None
            });
        let attempts = AtomicUsize::new(0);
        let r = start_session(&options, |o| unpaired_session(o, &addr, &attempts));
        assert_eq!(r.unwrap_err().code(), Some("stopped"));
        assert_eq!(attempts.into_inner(), 1);
    }

    /// A TV that announces AirPlay, but does not answer there.
    #[cfg(feature = "h264")]
    #[test]
    fn what_works_is_used_where_the_best_does_not() {
        use crate::cast::fake::FakeCast;
        use crate::events::{ConnectedReceiver, ReceiverState};
        use crate::net::device::Endpoint;
        use crate::net::receiver::{Kind, Receiver};
        use crate::net::target::UNREACHABLE;
        use crate::types::Protocol;

        let cast = FakeCast::tv();
        let nobody = ([127, 0, 0, 1], 9).into();
        let mut airplay = crate::net::device::tests::lan_devices().remove(0);
        let service = airplay.airplay.as_mut().unwrap();
        service.endpoint = Endpoint::at(nobody, "Living Room".into());
        (service.txt.features, service.txt.flags) = (Some(1 << 7), None);
        let tv = Receiver {
            airplay: Some(airplay),
            ..cast.receiver()
        };
        let storage = crate::Storage::memory();
        let tv = discovery::info(tv, &storage);
        assert_eq!(
            tv.protocols(Kind::Screen),
            [Protocol::AirPlay, Protocol::Cast]
        );

        let share = |options: Options| {
            let events = Arc::<Mutex<Vec<Event>>>::default();
            let seen = events.clone();
            let options = options
                .to_device(&tv)
                .size(640, 360)
                .fps(30)
                .storage(storage.clone())
                .on_event(move |e| seen.lock().unwrap().push(e.clone()));
            let session = test_pattern(options)?;
            let since = std::time::Instant::now();
            while cast.state().shown.pictures.is_empty() {
                assert!(since.elapsed() < Duration::from_secs(20));
                std::thread::sleep(Duration::from_millis(10));
            }
            cast.state().shown.pictures.clear();
            session.stop()?;
            let events = std::mem::take(&mut *events.lock().unwrap());
            Ok::<_, Error>(events)
        };
        let events = share(Options::new()).unwrap();
        let states = events.iter().filter_map(|e| match e {
            Event::Receiver(r) => Some((&*r.name, r.state, r.error.as_deref())),
            _ => None,
        });
        let expected = [ReceiverState::Connected, ReceiverState::Stopped];
        let expected = expected.map(|state| (&*tv.name, state, None));
        assert_eq!(states.collect::<Vec<_>>(), expected);
        // The program is told what it is.
        let connected = events.iter().filter_map(|e| match e {
            Event::Connected(c) => Some(&c.receivers),
            _ => None,
        });
        let cast = ConnectedReceiver {
            name: tv.name.clone(),
            protocol: Protocol::Cast,
        };
        assert_eq!(connected.collect::<Vec<_>>(), [&vec![cast]]);

        // The user may insist.
        let e = share(Options::new().protocol(Protocol::AirPlay)).unwrap_err();
        assert_eq!((e.code(), e.device()), (Some(UNREACHABLE), Some(&*tv.name)));
        let e = share(Options::new().protocol(Protocol::Dlna)).unwrap_err();
        assert!(e.to_string().contains("does not speak DLNA"), "{e}");
    }

    #[test]
    fn files_are_only_mirrored_with_airplay() {
        let file = std::fs::File::open(std::env::current_exe().unwrap()).unwrap();
        let item = Item::new("A film", Default::default(), file).unwrap();
        let options = Options::new().storage(crate::Storage::memory());
        let e = play_item(item, options.to("127.0.0.1:9")).unwrap_err();
        assert_eq!(e.kind(), crate::ErrorKind::Unsupported);
        assert_eq!(e.device(), Some("127.0.0.1:9"));
    }

    #[test]
    fn impossible_settings_are_refused() {
        for options in [Options::new().fps(0), Options::new().size(1280, 0)] {
            let e = test_pattern(options).unwrap_err();
            assert_eq!(e.kind(), crate::ErrorKind::Usage);
        }
    }
}
