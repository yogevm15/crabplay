//! The public API: discovery, pairing, and sessions that stream to
//! receivers.

mod discovery;
mod options;
mod session;
pub(crate) mod stream;

use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;

pub use discovery::{discover, discover_with, Discovery};
pub use options::{Input, Options, PixelFormat};
pub use session::{ReceiverInfo, Session, SessionState, Stopper};
pub use stream::{AudioWriter, ConfigFormat, Frame, FrameBuffer, Stream, Written, H264};

use crate::airplay::pair::Wanted;
use crate::error::{Error, Result};
use crate::events::{Event, Paired, PinRequest, Unpaired};
use crate::net::discover::DeviceInfo;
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
    crate::airplay::pair::pair(target, None, &ctx, &mut |req| {
        on_pin(req).ok_or_else(|| Error::usage("no PIN entered").with_code("pin-missing"))
    })
}

/// The largest picture and frame rate an AirPlay receiver takes when
/// mirrored ([`display_limits`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct DisplayLimits {
    /// The largest picture it decodes, in pixels: what an explicit
    /// [`Options::size`] may use.
    pub width: u32,
    /// See [`width`](Self::width).
    pub height: u32,
    /// The highest frame rate.
    pub fps: u32,
}

/// Asks an AirPlay receiver for its [`DisplayLimits`] (a plain
/// `GET /info`, no pairing needed); `Ok(None)` when it does not say
/// (Apple TVs report their display only within a session). Blocks for up
/// to a few seconds.
pub fn display_limits(device: &DeviceInfo) -> Result<Option<DisplayLimits>> {
    use crate::airplay::{info, pair, policy};
    let ep = device
        .airplay
        .as_ref()
        .or(device.raop.as_ref())
        .map(|a| &a.endpoint)
        .ok_or_else(|| Error::unsupported(format!("{} does not speak AirPlay", device.name)))?;
    let ip: std::net::IpAddr = ep
        .address
        .parse()
        .map_err(|_| Error::malformed(format!("{}: bad address {:?}", device.name, ep.address)))?;
    let info = info::get_info(&mut pair::open((ip, ep.port).into())?)?;
    let canvas = policy::canvas(&info.raw, info.features);
    Ok(canvas.from_display.then(|| DisplayLimits {
        width: canvas.max_width,
        height: canvas.max_height,
        // As the mirroring session takes it.
        fps: canvas.max_fps.unwrap_or(60),
    }))
}

/// The name of the receiver at `address` (`ip` or `ip:port`), for one that
/// discovery does not find; `Ok(None)` when it does not say. Blocks for up to
/// a few seconds.
pub fn receiver_name(address: &str) -> Result<Option<String>> {
    use crate::airplay::{info, pair};
    let addr = pair::parse_addr(address)
        .ok_or_else(|| Error::usage(format!("{address:?} is not an IP address")))?;
    let name = info::get_info(&mut pair::open(addr)?)?.name;
    Ok(name.filter(|name| !name.trim().is_empty()))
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
        let wanted = options.to.iter().find(|w| w.to_string() == device);
        let named = Wanted::Name(device.to_owned());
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
/// they are connected.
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

/// Plays an audio file or URL with a generated title card until the audio ends.
pub fn play_audio(path: impl AsRef<std::path::Path>, options: Options) -> Result<Session> {
    let path = path.as_ref();
    if options.no_audio {
        return Err(Error::usage("audio playback requires audio"));
    }
    if !path.is_file() && !path.to_string_lossy().contains("://") {
        return Err(Error::not_found(format!(
            "{}: no such file",
            path.display()
        )));
    }
    start_session(&options, |o| {
        spawn(
            o,
            o.play_options(InputSpec::Audio(path.as_os_str().to_owned())),
            Frames::none(),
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
    use std::sync::Arc;
    use std::time::Duration;

    fn device_at(fake: &FakeMirror) -> DeviceInfo {
        let mut dev = crate::net::device::tests::lan_devices()
            .into_iter()
            .find(|d| d.airplay.is_some())
            .unwrap();
        let ep = &mut dev.airplay.as_mut().unwrap().endpoint;
        ep.port = fake.addr.port();
        ep.addrs = vec![fake.addr.ip()];
        DeviceInfo::new(&dev, None)
    }

    /// TEMPORARY: receivers to try an app with by hand.
    #[test]
    #[ignore]
    fn fake_tv() {
        let slow = Arc::new(AtomicUsize::new(0));
        let tv = FakeMirror::start(Behaviour {
            raw_pairing: Some([5; 32]),
            legacy: Some(([0; 16], [0; 16])),
            data_rate: Some(slow.clone()),
            ..Behaviour::default()
        });
        let pin = FakeReceiver::start(Config {
            allow_transient: false,
            ..Config::default()
        });
        let dir = std::path::PathBuf::from(std::env::var_os("FAKE_TV").unwrap());
        std::fs::write(dir.join("tv.txt"), tv.addr.to_string()).unwrap();
        std::fs::write(dir.join("pin.txt"), pin.addr.to_string()).unwrap();
        let start = std::time::Instant::now();
        while start.elapsed() < Duration::from_secs(600) && !dir.join("over").exists() {
            std::thread::sleep(Duration::from_millis(200));
            let rate = if dir.join("slow").exists() { 60_000 } else { 0 };
            slow.store(rate, Ordering::Relaxed);
            if std::fs::remove_file(dir.join("vanish")).is_ok() {
                tv.vanish();
            }
            let rec = tv.rec();
            let state = format!(
                "video {} audio {} teardown {}\n{:?}\npin {:?}",
                rec.video.len(),
                rec.audio.len(),
                rec.teardown,
                rec.requests,
                pin.log()
            );
            drop(rec);
            std::fs::write(dir.join("state.txt"), state).unwrap();
        }
    }

    #[test]
    fn display_limits_from_info() {
        // The fake's display: 1280x720, decoder up to 3840x2160, 60 fps.
        let fake = FakeMirror::start(Behaviour {
            display_before_session: true,
            ..Behaviour::default()
        });
        let limits = display_limits(&device_at(&fake)).unwrap().unwrap();
        assert_eq!((limits.width, limits.height, limits.fps), (3840, 2160, 60));
    }

    #[test]
    fn the_name_of_the_receiver_at_an_address() {
        let fake = FakeMirror::start(Behaviour::default());
        let name = receiver_name(&fake.addr.to_string()).unwrap();
        assert_eq!(name.as_deref(), Some("Fake TV"));
        assert!(receiver_name("Living Room").is_err());
    }

    #[test]
    fn display_limits_unknown_before_a_session() {
        let fake = FakeMirror::start(Behaviour::default());
        assert_eq!(display_limits(&device_at(&fake)).unwrap(), None);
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
                receivers: vec!["TV".into()],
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

    #[test]
    fn impossible_settings_are_refused() {
        for options in [Options::new().fps(0), Options::new().size(1280, 0)] {
            let e = test_pattern(options).unwrap_err();
            assert_eq!(e.kind(), crate::ErrorKind::Usage);
        }
    }
}
