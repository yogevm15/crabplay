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

/// Starts a session and waits until its receivers are connected; pairs an
/// AirPlay receiver that needs it first when `options` has `on_pin`.
fn start_session(
    options: &Options,
    start: impl Fn(&Options) -> Result<Session>,
) -> Result<Session> {
    let s = start(options)?;
    match s.wait_connected() {
        Ok(()) => Ok(s),
        Err(e) => {
            drop(s);
            pair_on_demand(options, e)?;
            let s = start(options)?;
            s.wait_connected()?;
            Ok(s)
        }
    }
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
    let s = Stream::start(options.clone())?;
    match s.wait_connected() {
        Ok(()) => Ok(s),
        Err(e) => {
            drop(s);
            pair_on_demand(&options, e)?;
            let s = Stream::start(options)?;
            s.wait_connected()?;
            Ok(s)
        }
    }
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
    /// The window whose title contains this text (X11 and Windows; on
    /// Wayland the desktop's dialog chooses).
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
}
