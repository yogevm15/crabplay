//! The public API: discovery, pairing, and sessions that stream to
//! receivers.

mod options;
mod session;
pub(crate) mod stream;

use std::collections::BTreeMap;
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

pub use options::{Input, Options, PixelFormat};
pub use session::{ReceiverInfo, Session, SessionState, Stopper};
pub use stream::{AudioWriter, ConfigFormat, Frame, FrameBuffer, Stream, Written, H264};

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
// Discovery

/// The receivers on the local network, after browsing for `timeout`
/// (the AirPlay and RAOP records of one TV are one
/// [`Device`](DeviceInfo)). `paired` comes from the default storage.
pub fn discover(timeout: Duration) -> Result<Vec<DeviceInfo>> {
    discover_with(&Options::new(), timeout)
}

/// [`discover`] with the storage of `options` for `paired`.
pub fn discover_with(options: &Options, timeout: Duration) -> Result<Vec<DeviceInfo>> {
    let devices = crate::net::discover::discover(timeout, &[])?;
    let store = crate::net::discover::stored_pairings(&options.ctx().storage);
    Ok(devices
        .iter()
        .map(|d| DeviceInfo::new(d, store.as_ref()))
        .collect())
}

/// Discovery in the background, for a program's receiver menu:
/// [`devices`](Discovery::devices) is what was found so far. Stops when
/// dropped.
pub struct Discovery {
    shared: Arc<DiscoveryShared>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for Discovery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Discovery").finish_non_exhaustive()
    }
}

/// What [`Discovery`] found, and whether it should stop.
type DiscoveryShared = (Mutex<(Vec<DeviceInfo>, bool)>, Condvar);

/// How long one browse round of [`Discovery`] lasts.
const DISCOVERY_ROUND: Duration = Duration::from_secs(3);

impl Discovery {
    /// Starts browsing (repeatedly, so devices that come later appear).
    pub fn start(options: &Options) -> Result<Discovery> {
        let shared: Arc<DiscoveryShared> =
            Arc::new((Mutex::new((Vec::new(), false)), Condvar::new()));
        let s = shared.clone();
        let opts = options.clone();
        let thread = std::thread::Builder::new()
            .name("crabplay-discovery".into())
            .spawn(move || loop {
                let found = discover_with(&opts, DISCOVERY_ROUND);
                let (lock, cv) = &*s;
                let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                if g.1 {
                    return;
                }
                match found {
                    Ok(list) => {
                        let mut by_name: BTreeMap<String, DeviceInfo> =
                            g.0.drain(..).map(|d| (d.name.clone(), d)).collect();
                        for d in list {
                            by_name.insert(d.name.clone(), d);
                        }
                        g.0 = by_name.into_values().collect();
                    }
                    Err(e) => debug!("discovery: {e}"),
                }
                // A short pause between rounds; stop wakes it.
                let (g, _) = cv
                    .wait_timeout(g, Duration::from_millis(500))
                    .unwrap_or_else(|e| e.into_inner());
                if g.1 {
                    return;
                }
            })
            .map_err(|e| Error::io("spawn the discovery thread", e))?;
        Ok(Discovery {
            shared,
            thread: Some(thread),
        })
    }

    /// Every device found so far, by name.
    pub fn devices(&self) -> Vec<DeviceInfo> {
        self.shared
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .0
            .clone()
    }
}

impl Drop for Discovery {
    fn drop(&mut self) {
        self.shared.0.lock().unwrap_or_else(|e| e.into_inner()).1 = true;
        self.shared.1.notify_all();
        // The thread ends after its browse round; do not wait for it.
        drop(self.thread.take());
    }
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
        pair_with(device, options, |req| {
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
    /// The main screen.
    #[default]
    Main,
    /// Screen N (1 is the main one).
    Display(u32),
    /// The first window whose title contains this text, in any case (X11
    /// and Windows; on Wayland the desktop's dialog chooses).
    Window(String),
    /// Ask the user (the desktop's picker; Wayland asks again even when a
    /// choice was remembered).
    Pick,
}

/// Mirrors a screen or a window natively: the desktop's ScreenCast portal
/// and PipeWire on Wayland (feature `portal`), ffmpeg's screen capture
/// elsewhere (x11grab, ddagrab/gdigrab, avfoundation). Blocks until the
/// receivers are connected, which on Wayland includes the user answering
/// the desktop's share dialog.
pub fn screen(source: ScreenSource, options: Options) -> Result<Session> {
    let target = match source {
        ScreenSource::Main => ScreenTarget::Display(1),
        ScreenSource::Display(n) => ScreenTarget::Display(n.max(1)),
        ScreenSource::Window(t) => ScreenTarget::Window(t),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::airplay::fake_mirror::{Behaviour, FakeMirror};
    use crate::airplay::pairing::fake::{Config, FakeReceiver};
    use crate::events::{ConnectedEvent, EndReason};
    use std::sync::atomic::{AtomicUsize, Ordering};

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
