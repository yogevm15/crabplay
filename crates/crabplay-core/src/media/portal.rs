//! Screen capture through the desktop's ScreenCast portal
//! (xdg-desktop-portal) and PipeWire: the capture path on Wayland (GNOME, KDE,
//! wlroots), where ffmpeg's `x11grab` sees nothing.
//!
//! - The portal asks the user once (its own picker) and hands back a
//!   PipeWire remote and a node; a restore token in the config directory
//!   skips the picker next time (`ScreenTarget::Pick` asks again).
//! - A PipeWire stream on a thread of its own receives raw frames (shared
//!   memory, BGRx/BGRA/RGBx/RGBA) and keeps only the newest one: the
//!   compositor sends frames only when something changes.
//! - The default output's monitor, through ffmpeg's PulseAudio input, on
//!   another thread. It is started again when it ends (the output was
//!   unplugged); the picture goes on meanwhile.
//! - [`PortalSource`] gives both to the session, each stamped with the
//!   time it was captured: frames as they arrive (at most the stream's
//!   rate; the newest again now and then when the screen is still).
//!
//! Sources: the XDG Desktop Portal ScreenCast interface
//! (flatpak.github.io/xdg-desktop-portal, org.freedesktop.portal.ScreenCast);
//! ashpd's `screen_cast_pw` example; PipeWire's video-capture tutorial.

use std::collections::VecDeque;
use std::io::{self, Read};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
use ashpd::desktop::{PersistMode, Session};
use pipewire as pw;
use pw::spa;

use crate::error::{Error, ErrorKind, Result};
use crate::media::ffmpeg::{self, Process};
use crate::media::pacer::FramePacer;
use crate::media::packet::{Buffer, Kind, Packet, PacketSource, Pool};
use crate::opts::ScreenTarget;
use crate::util::ratio::Ratio;
use crate::util::stop::Stop;

/// How long to wait for the first frame after the portal answered.
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(10);
/// The monitor's PCM format (what AirPlay takes; ffmpeg converts).
pub const AUDIO_RATE: u32 = 44_100;
pub const AUDIO_CHANNELS: u8 = 2;
/// Sound is read in pieces of 10 ms.
const AUDIO_INTERVAL: Duration = Duration::from_millis(10);
const AUDIO_SAMPLES: u32 = AUDIO_RATE / 100;
const AUDIO_CHUNK: usize = AUDIO_SAMPLES as usize * AUDIO_CHANNELS as usize * 2;
/// Pieces kept when the session does not take them.
const AUDIO_BACKLOG: usize = 20;
/// The sound server can take two seconds to deliver the first piece.
const AUDIO_START_TIMEOUT: Duration = Duration::from_secs(5);
/// The pause before the monitor is started again.
const AUDIO_RETRY: Duration = Duration::from_secs(1);
/// The error code when the user does not want to share after all.
const CANCELLED: &str = "cancelled";
/// The error code when a capture breaks, and when there cannot be one.
const CAPTURE_FAILED: &str = "capture-failed";
const CAPTURE_UNAVAILABLE: &str = "capture-unavailable";
/// The file holding the portal's restore token.
const TOKEN_FILE: &str = "screencast-restore-token";

/// Whether this is a desktop session the portal engine is for.
pub fn wayland_session() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some_and(|w| !w.is_empty())
        || std::env::var("XDG_SESSION_TYPE").as_deref() == Ok("wayland")
}

/// What the capture threads collected.
#[derive(Default)]
struct Latest {
    /// The newest frame, rows packed, in [`Shared::size`] pixels.
    frame: Option<Arc<Buffer>>,
    captured: Option<Instant>,
    /// Frames received.
    seq: u64,
    /// The first frame's size and pixel format; they stay (a window that
    /// is resized later is cut or gets a border).
    shape: Option<Shape>,
    sound: VecDeque<Sound>,
    /// Why the stream ended, once it did.
    ended: Option<Ended>,
}

struct Ended {
    why: String,
    /// It broke; otherwise the user stopped the share from the desktop.
    failed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Shape {
    width: u32,
    height: u32,
    /// ffmpeg's name of the pixel format (`bgr0`, ...).
    format: &'static str,
}

/// A piece of sound and when its first sample was captured.
struct Sound {
    at: Instant,
    pcm: Vec<u8>,
}

#[derive(Default)]
struct Shared {
    latest: Mutex<Latest>,
    cv: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Latest> {
        self.latest.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wait<'a>(&self, l: MutexGuard<'a, Latest>, timeout: Duration) -> MutexGuard<'a, Latest> {
        self.cv
            .wait_timeout(l, timeout)
            .unwrap_or_else(|e| e.into_inner())
            .0
    }

    fn end(&self, why: impl Into<String>, failed: bool) {
        let why = why.into();
        self.lock().ended.get_or_insert(Ended { why, failed });
        self.cv.notify_all();
    }

    fn fail(&self, why: String) {
        self.end(why, true);
    }

    /// Waits for the first frame, which fixes the stream's shape.
    fn first_shape(&self, stop: &Stop) -> Result<Shape> {
        let deadline = Instant::now() + FIRST_FRAME_TIMEOUT;
        let mut l = self.lock();
        loop {
            if let Some(e) = &l.ended {
                let code = if e.failed { CAPTURE_FAILED } else { CANCELLED };
                return Err(Error::closed(format!("screen: {}", e.why)).with_code(code));
            }
            if let Some(shape) = l.shape {
                return Ok(shape);
            }
            if stop.requested() {
                return Err(Error::closed("screen: stopped"));
            }
            if Instant::now() >= deadline {
                return Err(Error::closed(
                    "screen: the portal's PipeWire stream sent no frame within 10 s",
                )
                .with_code(CAPTURE_FAILED));
            }
            l = self.wait(l, Duration::from_millis(100));
        }
    }

    fn push_frame(&self, frame: Buffer, shape: Shape) {
        let captured = Instant::now();
        let mut l = self.lock();
        l.shape.get_or_insert(shape);
        // Dropped outside the lock.
        let old = l.frame.replace(Arc::new(frame));
        l.captured = Some(captured);
        l.seq += 1;
        drop(l);
        drop(old);
        self.cv.notify_all();
    }

    fn push_sound(&self, sound: Sound) {
        let mut l = self.lock();
        if l.sound.len() == AUDIO_BACKLOG {
            l.sound.pop_front();
        }
        l.sound.push_back(sound);
        drop(l);
        self.cv.notify_all();
    }
}

/// The portal session (kept open: closing the D-Bus connection ends the
/// screencast) and the PipeWire thread.
pub struct PortalCapture {
    shared: Arc<Shared>,
    shape: Shape,
    quit: Option<pw::channel::Sender<()>>,
    thread: Option<JoinHandle<()>>,
    // Dropped last, after the PipeWire stream.
    session: Option<Session<Screencast>>,
    runtime: Option<&'static tokio::runtime::Runtime>,
}

impl std::fmt::Debug for PortalCapture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PortalCapture")
            .field("shape", &self.shape)
            .finish_non_exhaustive()
    }
}

impl PortalCapture {
    /// Asks the portal for `target` (its picker, unless a remembered
    /// choice is restored), connects to PipeWire and waits for the first
    /// frame.
    pub fn start(target: &ScreenTarget, fps: u32, stop: &Stop) -> Result<PortalCapture> {
        let runtime = runtime()?;
        let token_path = token_path();
        let restore = match target {
            // Pick: ask again.
            ScreenTarget::Pick => None,
            _ => token_path
                .as_ref()
                .and_then(|p| std::fs::read_to_string(p).ok())
                .map(|t| t.trim().to_owned())
                .filter(|t| !t.is_empty()),
        };
        let sources = match target {
            ScreenTarget::Window(_) | ScreenTarget::WindowId(_) => SourceType::WINDOW,
            ScreenTarget::Display(2..) => SourceType::MONITOR,
            ScreenTarget::Display(_) | ScreenTarget::Pick => {
                SourceType::MONITOR | SourceType::WINDOW
            }
        };
        if !matches!(target, ScreenTarget::Display(1) | ScreenTarget::Pick) {
            warn!("screen: the desktop's picker chooses the screen or window (the portal cannot be told which)");
        }
        info!("screen: asking the desktop's screen-sharing portal (answer its dialog)");
        let open = |restore| runtime.block_on(open_portal(sources, restore, stop));
        let opened = match open(restore.as_deref()) {
            // A stale token (another monitor layout): ask again, unless the
            // user already said no.
            Err(e) if restore.is_some() && e.kind() != ErrorKind::Closed => {
                debug!("portal: restoring failed ({e}); asking again");
                open(None)?
            }
            r => r?,
        };
        if let (Some(p), Some(t)) = (&token_path, &opened.restore_token) {
            if let Some(dir) = p.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            if let Err(e) = std::fs::write(p, t) {
                debug!("portal: could not save the restore token: {e}");
            }
        }
        debug!("portal: node {} size {:?}", opened.node_id, opened.size);

        let shared = Arc::new(Shared::default());
        let (quit_tx, quit_rx) = pw::channel::channel::<()>();
        let thread = {
            let shared = shared.clone();
            let node = opened.node_id;
            std::thread::Builder::new()
                .name("crabplay-pipewire".into())
                .spawn(move || {
                    if let Err(e) = pipewire_loop(opened.fd, node, fps, shared.clone(), quit_rx) {
                        shared.fail(format!("pipewire: {e}"));
                    }
                })
                .map_err(|e| Error::io("portal: spawn the PipeWire thread", e))?
        };
        let mut cap = PortalCapture {
            shared,
            shape: Shape {
                width: 0,
                height: 0,
                format: "bgr0",
            },
            quit: Some(quit_tx),
            thread: Some(thread),
            session: Some(opened.session),
            runtime: Some(runtime),
        };
        cap.shape = cap.shared.first_shape(stop)?;
        let s = cap.shape;
        info!(
            "screen: capturing {}x{} ({}) through the portal",
            s.width, s.height, s.format
        );
        Ok(cap)
    }

    pub fn width(&self) -> u32 {
        self.shape.width
    }

    pub fn height(&self) -> u32 {
        self.shape.height
    }

    /// ffmpeg's name of the frames' pixel format.
    pub fn format(&self) -> &'static str {
        self.shape.format
    }
}

impl Drop for PortalCapture {
    fn drop(&mut self) {
        if let Some(q) = self.quit.take() {
            let _ = q.send(());
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        if let (Some(rt), Some(s)) = (self.runtime, self.session.take()) {
            let _ = rt
                .block_on(async { tokio::time::timeout(Duration::from_secs(2), s.close()).await });
        }
    }
}

/// The process's runtime for the portal's D-Bus calls. One for the whole
/// process, never shut down: ashpd keeps a process-wide D-Bus connection
/// whose tasks live on the runtime that first used it, so a runtime per
/// capture left the second share waiting forever on a dead connection.
fn runtime() -> Result<&'static tokio::runtime::Runtime> {
    static RUNTIME: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    if let Some(rt) = RUNTIME.get() {
        return Ok(rt);
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("airplay-portal")
        .enable_all()
        .build()
        .map_err(|e| Error::io("portal: tokio runtime", e))?;
    Ok(RUNTIME.get_or_init(|| rt))
}

/// `$CRABPLAY_CONFIG_DIR` (or the platform's)/screencast-restore-token.
fn token_path() -> Option<PathBuf> {
    crate::storage::config_dir()
        .ok()
        .map(|d| d.join(TOKEN_FILE))
}

struct Opened {
    session: Session<Screencast>,
    node_id: u32,
    size: Option<(i32, i32)>,
    fd: OwnedFd,
    restore_token: Option<String>,
}

/// Opens a screencast session; the user may take their time with its
/// dialog, so `stop` ends the wait (and closes the dialog).
async fn open_portal(sources: SourceType, restore: Option<&str>, stop: &Stop) -> Result<Opened> {
    let proxy = Screencast::new()
        .await
        .map_err(|e| portal_error("no ScreenCast portal (is xdg-desktop-portal running?)", e))?;
    let session = proxy
        .create_session(Default::default())
        .await
        .map_err(|e| portal_error("CreateSession", e))?;
    let chosen = {
        let mut choice = std::pin::pin!(choose(&proxy, &session, sources, restore));
        loop {
            match tokio::time::timeout(Duration::from_millis(50), choice.as_mut()).await {
                Ok(r) => break r,
                Err(_) if stop.requested() => break Err(Error::closed("screen: stopped")),
                Err(_) => {}
            }
        }
    };
    match chosen {
        Ok(c) => Ok(Opened {
            session,
            node_id: c.node_id,
            size: c.size,
            fd: c.fd,
            restore_token: c.restore_token,
        }),
        Err(e) => {
            // It lives as long as the process otherwise.
            let _ = session.close().await;
            Err(e)
        }
    }
}

fn portal_error(what: &str, e: ashpd::Error) -> Error {
    Error::protocol(format!("portal: {what}: {e}")).with_code(CAPTURE_UNAVAILABLE)
}

struct Choice {
    node_id: u32,
    size: Option<(i32, i32)>,
    fd: OwnedFd,
    restore_token: Option<String>,
}

async fn choose(
    proxy: &Screencast,
    session: &Session<Screencast>,
    sources: SourceType,
    restore: Option<&str>,
) -> Result<Choice> {
    let cursor = match proxy.available_cursor_modes().await {
        Ok(m) if m.contains(CursorMode::EMBEDDED) => CursorMode::EMBEDDED,
        _ => CursorMode::HIDDEN,
    };
    proxy
        .select_sources(
            session,
            SelectSourcesOptions::default()
                .set_cursor_mode(cursor)
                .set_sources(sources)
                .set_multiple(false)
                .set_restore_token(restore)
                .set_persist_mode(PersistMode::ExplicitlyRevoked),
        )
        .await
        .map_err(|e| portal_error("SelectSources", e))?;
    let response = proxy
        .start(session, None, Default::default())
        .await
        .map_err(|e| portal_error("Start", e))?
        .response()
        .map_err(|e| match e {
            ashpd::Error::Response(ashpd::desktop::ResponseError::Cancelled) => {
                Error::closed("screen: the screen-sharing dialog was cancelled")
                    .with_code(CANCELLED)
            }
            e => portal_error("Start", e),
        })?;
    let stream =
        response.streams().first().cloned().ok_or_else(|| {
            Error::closed("screen: nothing was chosen to share").with_code(CANCELLED)
        })?;
    let restore_token = response.restore_token().map(str::to_owned);
    let fd = proxy
        .open_pipe_wire_remote(session, Default::default())
        .await
        .map_err(|e| portal_error("OpenPipeWireRemote", e))?;
    Ok(Choice {
        node_id: stream.pipe_wire_node_id(),
        size: stream.size(),
        fd,
        restore_token,
    })
}

/// ffmpeg's name for a PipeWire video format we asked for.
fn format_name(f: spa::param::video::VideoFormat) -> Option<&'static str> {
    use spa::param::video::VideoFormat as F;
    Some(match f {
        F::BGRx => "bgr0",
        F::BGRA => "bgra",
        F::RGBx => "rgb0",
        F::RGBA => "rgba",
        _ => return None,
    })
}

struct StreamData {
    info: spa::param::video::VideoInfoRaw,
    shared: Arc<Shared>,
    /// What the frames that follow look like.
    incoming: Option<Shape>,
    /// What the session gets: the first frame's.
    shape: Option<Shape>,
    pool: Pool,
    logged_kind: bool,
}

/// Copies `src`'s frame (rows `stride` bytes apart) into `out`'s packed
/// rows; what `out` has beyond it is black.
fn copy_frame(src: &[u8], stride: usize, from: Shape, out: &mut [u8], to: Shape) -> bool {
    let (row, h) = (from.width as usize * 4, from.height as usize);
    if stride < row || src.len() < stride * (h - 1) + row {
        return false;
    }
    let out_row = to.width as usize * 4;
    let n = row.min(out_row);
    for (y, out) in out.chunks_exact_mut(out_row).enumerate() {
        let shared = if y < h { n } else { 0 };
        out[..shared].copy_from_slice(&src[y * stride..][..shared]);
        out[shared..].fill(0);
    }
    true
}

/// Runs PipeWire's loop until `quit` (or the stream fails).
fn pipewire_loop(
    fd: OwnedFd,
    node: u32,
    fps: u32,
    shared: Arc<Shared>,
    quit: pw::channel::Receiver<()>,
) -> std::result::Result<(), pw::Error> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_fd_rc(fd, None)?;
    let _quit = quit.attach(mainloop.loop_(), {
        let mainloop = mainloop.clone();
        move |()| mainloop.quit()
    });
    let stream = pw::stream::StreamRc::new(
        core,
        "crabplay-screen",
        pw::properties::properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        },
    )?;
    let data = StreamData {
        info: Default::default(),
        shared,
        incoming: None,
        shape: None,
        pool: Pool::default(),
        logged_kind: false,
    };
    let _listener = stream
        .add_local_listener_with_user_data(data)
        .state_changed({
            let mainloop = mainloop.clone();
            move |_, d, old, new| {
                debug!("pipewire: stream {old:?} -> {new:?}");
                match new {
                    pw::stream::StreamState::Error(e) => {
                        d.shared.fail(format!("the screencast failed: {e}"));
                        mainloop.quit();
                    }
                    pw::stream::StreamState::Unconnected => {
                        d.shared
                            .end("the screencast ended (\"Stop sharing\")", false);
                        mainloop.quit();
                    }
                    _ => {}
                }
            }
        })
        .param_changed(|stream, d, id, param| {
            let Some(param) = param else { return };
            if id != spa::param::ParamType::Format.as_raw() {
                return;
            }
            let Ok((mt, ms)) = spa::param::format_utils::parse_format(param) else {
                return;
            };
            if mt != spa::param::format::MediaType::Video
                || ms != spa::param::format::MediaSubtype::Raw
            {
                return;
            }
            if d.info.parse(param).is_err() {
                return;
            }
            let size = d.info.size();
            let fmt = format_name(d.info.format());
            debug!(
                "pipewire: format {:?} {}x{} @ {}/{} (max {}/{}, modifier {:#x})",
                d.info.format(),
                size.width,
                size.height,
                d.info.framerate().num,
                d.info.framerate().denom,
                d.info.max_framerate().num,
                d.info.max_framerate().denom,
                d.info.modifier()
            );
            let buffers = buffers_pod();
            if let Some(pod) = spa::pod::Pod::from_bytes(&buffers) {
                if let Err(e) = stream.update_params(&mut [pod]) {
                    debug!("pipewire: buffer params: {e}");
                }
            }
            match fmt {
                Some(format) if size.width > 0 && size.height > 0 => {
                    d.incoming = Some(Shape {
                        width: size.width,
                        height: size.height,
                        format,
                    });
                }
                _ => d.shared.fail(format!(
                    "PipeWire offered {:?}, not a format crabplay takes",
                    d.info.format()
                )),
            }
        })
        .process(|stream, d| {
            // Several may wait after a hiccup: only the newest counts, the
            // others go back at once. (An empty one is a cursor update.)
            let mut newest = None;
            while let Some(mut buffer) = stream.dequeue_buffer() {
                let plane = buffer.datas_mut().first_mut();
                if plane.is_some_and(|p| p.chunk().size() > 0) {
                    newest = Some(buffer);
                }
            }
            let Some(mut buffer) = newest else { return };
            let datas = buffer.datas_mut();
            let Some(plane) = datas.first_mut() else {
                return;
            };
            let chunk = plane.chunk();
            let (offset, stride) = (chunk.offset() as usize, chunk.stride());
            if !d.logged_kind {
                debug!("pipewire: frames arrive as {:?}", plane.type_());
                d.logged_kind = true;
            }
            let Some(incoming) = d.incoming else { return };
            let shape = *d.shape.get_or_insert(incoming);
            let row = incoming.width as usize * 4;
            let stride = usize::try_from(stride).ok().filter(|&s| s > 0);
            let mut frame = d.pool.get(shape.width as usize * shape.height as usize * 4);
            // Copied without the lock: the session is not held up, and the
            // compositor gets its buffer back soon.
            let copied = plane
                .data()
                .and_then(|b| b.get(offset..))
                .is_some_and(|src| {
                    copy_frame(src, stride.unwrap_or(row), incoming, &mut frame, shape)
                });
            if copied {
                d.shared.push_frame(frame, shape);
            }
        })
        .register()?;

    // Shared memory (GNOME's DMA-BUFs measured slower: 30 vs 44 of 60
    // frames/s on GNOME 50, timestamps landing on its limiter's boundary).
    //
    // First choice: no maximum frame rate (0/1, variable). GNOME skips a
    // frame stamped sooner than exactly 1/max after the last one, so a
    // maximum of the display's refresh rate loses a quarter to half of
    // the frames to timing jitter. GNOME 51 accepts 0/1 (mutter
    // a11392612b, made for Sunshine) and the reader paces to `fps`;
    // older GNOME rejects it and takes the second format, whose maximum
    // it pins to the refresh rate.
    let unlimited = format_pod(fps, true);
    let capped = format_pod(fps, false);
    let mut params = [
        spa::pod::Pod::from_bytes(&unlimited).expect("a format pod"),
        spa::pod::Pod::from_bytes(&capped).expect("a format pod"),
    ];
    stream.connect(
        spa::utils::Direction::Input,
        Some(node),
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut params,
    )?;
    mainloop.run();
    let _ = stream.disconnect();
    Ok(())
}

/// EnumFormat: raw video, 4 bytes per pixel, any size, variable rate.
/// With `unlimited`, the maximum frame rate is 0/1 (no limit).
fn format_pod(fps: u32, unlimited: bool) -> Vec<u8> {
    use spa::param::format::{FormatProperties, MediaSubtype, MediaType};
    use spa::param::video::VideoFormat;
    let mut obj = spa::pod::object!(
        spa::utils::SpaTypes::ObjectParamFormat,
        spa::param::ParamType::EnumFormat,
        spa::pod::property!(FormatProperties::MediaType, Id, MediaType::Video),
        spa::pod::property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
        spa::pod::property!(
            FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            VideoFormat::BGRx,
            VideoFormat::BGRx,
            VideoFormat::BGRA,
            VideoFormat::RGBx,
            VideoFormat::RGBA
        ),
        spa::pod::property!(
            FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            spa::utils::Rectangle {
                width: 1920,
                height: 1080
            },
            spa::utils::Rectangle {
                width: 1,
                height: 1
            },
            spa::utils::Rectangle {
                width: 8192,
                height: 8192
            }
        ),
        // Variable rate: a frame whenever the screen changes.
        spa::pod::property!(
            FormatProperties::VideoFramerate,
            Fraction,
            spa::utils::Fraction { num: 0, denom: 1 }
        ),
    );
    let max = if unlimited {
        spa::pod::Value::Fraction(spa::utils::Fraction { num: 0, denom: 1 })
    } else {
        spa::pod::Value::Choice(spa::pod::ChoiceValue::Fraction(spa::utils::Choice(
            spa::utils::ChoiceFlags::empty(),
            spa::utils::ChoiceEnum::Range {
                default: spa::utils::Fraction {
                    num: (fps * 4).max(240),
                    denom: 1,
                },
                min: spa::utils::Fraction { num: 1, denom: 1 },
                max: spa::utils::Fraction {
                    num: (fps * 4).max(240),
                    denom: 1,
                },
            },
        )))
    };
    obj.properties.push(spa::pod::Property {
        key: FormatProperties::VideoMaxFramerate.as_raw(),
        flags: spa::pod::PropertyFlags::empty(),
        value: max,
    });
    serialize_pod(obj)
}

fn serialize_pod(obj: spa::pod::Object) -> Vec<u8> {
    spa::pod::serialize::PodSerializer::serialize(
        io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(obj),
    )
    .expect("serialize a pod")
    .0
    .into_inner()
}

/// ParamBuffers: how many, in memory we can map (memfd, plain memory).
fn buffers_pod() -> Vec<u8> {
    let types = (1i32 << spa::buffer::DataType::MemFd.as_raw())
        | (1i32 << spa::buffer::DataType::MemPtr.as_raw());
    serialize_pod(spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamBuffers.as_raw(),
        id: spa::param::ParamType::Buffers.as_raw(),
        properties: vec![
            // Enough that the compositor always has a free one while we
            // copy the last frame out (with 1-2 it skips frames).
            spa::pod::Property {
                key: spa::sys::SPA_PARAM_BUFFERS_buffers,
                flags: spa::pod::PropertyFlags::empty(),
                value: spa::pod::Value::Choice(spa::pod::ChoiceValue::Int(spa::utils::Choice(
                    spa::utils::ChoiceFlags::empty(),
                    spa::utils::ChoiceEnum::Range {
                        default: 8,
                        min: 4,
                        max: 16,
                    },
                ))),
            },
            spa::pod::Property {
                key: spa::sys::SPA_PARAM_BUFFERS_dataType,
                flags: spa::pod::PropertyFlags::empty(),
                value: spa::pod::Value::Int(types),
            },
        ],
    })
}

/// Capture times for sound read in pieces.
///
/// The sound card's clock runs a little faster or slower than ours, and
/// pieces get lost while the computer is busy, so counting samples alone
/// drifts away from the picture; the time a piece was read is late by
/// however long the reader had to wait for the CPU. So: samples are
/// counted, and compared with the *least* delayed read of a while.
struct SoundClock {
    start: Instant,
    samples: u64,
    drift: DelayWindow,
    jump: DelayWindow,
}

/// The smallest delay within a stretch of time.
struct DelayWindow {
    length: Duration,
    /// Seconds off that are corrected; each correction is audible.
    limit: f64,
    /// When it began, and the smallest delay (seconds) since.
    current: Option<(Instant, f64)>,
}

impl DelayWindow {
    fn new(length: Duration, limit: f64) -> DelayWindow {
        DelayWindow {
            length,
            limit,
            current: None,
        }
    }

    /// What to correct by, at the end of the window.
    fn note(&mut self, now: Instant, delay: f64) -> Option<f64> {
        let (since, least) = self.current.get_or_insert((now, delay));
        *least = least.min(delay);
        if now - *since < self.length {
            return None;
        }
        let least = *least;
        self.current = None;
        (least.abs() > self.limit).then_some(least)
    }
}

impl SoundClock {
    fn new(now: Instant) -> SoundClock {
        SoundClock {
            start: now - AUDIO_INTERVAL,
            samples: 0,
            drift: DelayWindow::new(Duration::from_secs(2), 0.06),
            // After a gap (the output was switched) everything is late, and
            // not heard until this is noticed.
            jump: DelayWindow::new(Duration::from_millis(250), 0.1),
        }
    }

    fn counted(&self) -> Instant {
        self.start + Duration::from_secs_f64(self.samples as f64 / f64::from(AUDIO_RATE))
    }

    /// The capture time of the next `samples`, read at `now`.
    fn stamp(&mut self, samples: u32, now: Instant) -> Instant {
        let counted = self.counted();
        let read = now - AUDIO_INTERVAL;
        let delay = if read >= counted {
            (read - counted).as_secs_f64()
        } else {
            -(counted - read).as_secs_f64()
        };
        let jump = self.jump.note(now, delay);
        if let Some(off) = self.drift.note(now, delay).or(jump) {
            debug!("screen: sound is {:.0} ms off; corrected", off * 1000.0);
            if off < 0.0 {
                self.start -= Duration::from_secs_f64(-off);
            } else {
                self.start += Duration::from_secs_f64(off);
            }
            (self.drift.current, self.jump.current) = (None, None);
        }
        let at = self.counted();
        self.samples += u64::from(samples);
        at
    }
}

/// The default output's monitor through ffmpeg's PulseAudio input.
pub struct MonitorAudio {
    stop: Arc<AtomicBool>,
    /// ffmpeg ended (it is started again).
    ended: Arc<AtomicBool>,
    process: Arc<Mutex<Option<Process>>>,
    thread: Option<JoinHandle<()>>,
}

fn monitor_args() -> Vec<std::ffi::OsString> {
    let (rate, channels) = (AUDIO_RATE.to_string(), AUDIO_CHANNELS.to_string());
    // 10 ms at the 48 kHz stereo the servers run at.
    let fragment = (48_000 / 100 * 4).to_string();
    [
        "-hide_banner",
        "-nostdin",
        "-loglevel",
        "error",
        "-f",
        "pulse",
        "-fragment_size",
        &fragment,
        "-i",
        "@DEFAULT_MONITOR@",
        "-f",
        "s16le",
        "-ar",
        &rate,
        "-ac",
        &channels,
        "-flush_packets",
        "1",
        "pipe:1",
    ]
    .map(std::ffi::OsString::from)
    .into()
}

impl MonitorAudio {
    /// Reads the monitor on a thread of its own until dropped.
    fn run(
        shared: &Shared,
        bin: &Path,
        slot: &Mutex<Option<Process>>,
        stop: &AtomicBool,
        ended: &AtomicBool,
        first: Process,
    ) {
        let mut next = Some(first);
        while !stop.load(Ordering::Acquire) {
            let process = match next.take() {
                Some(p) => Ok(p),
                None => Process::spawn_logging(bin, &monitor_args(), crate::log::Level::Debug),
            };
            match process {
                Ok(mut p) => {
                    let out = p.take_stdout();
                    *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(p);
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    if let Some(out) = out {
                        Self::read(shared, out);
                    }
                    if !stop.load(Ordering::Acquire) && !ended.swap(true, Ordering::AcqRel) {
                        warn!("screen: the sound capture ended; trying to start it again");
                    }
                    shared.cv.notify_all();
                }
                Err(e) => debug!("screen: sound: {e}"),
            }
            let until = Instant::now() + AUDIO_RETRY;
            while Instant::now() < until && !stop.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    fn read(shared: &Shared, mut out: impl Read) {
        let mut clock = None;
        loop {
            let mut pcm = vec![0u8; AUDIO_CHUNK];
            if out.read_exact(&mut pcm).is_err() {
                return;
            }
            let now = Instant::now();
            let clock = clock.get_or_insert_with(|| SoundClock::new(now));
            let at = clock.stamp(AUDIO_SAMPLES, now);
            shared.push_sound(Sound { at, pcm });
        }
    }
}

impl PortalCapture {
    pub fn start_audio(&self, ffmpeg_path: Option<&Path>) -> Result<MonitorAudio> {
        let bin = ffmpeg::locate(ffmpeg_path)?;
        let first = Process::spawn_logging(&bin, &monitor_args(), crate::log::Level::Warn)?;
        let mut audio = MonitorAudio {
            stop: Arc::default(),
            ended: Arc::default(),
            process: Arc::default(),
            thread: None,
        };
        let (shared, slot, stop, ended) = (
            self.shared.clone(),
            audio.process.clone(),
            audio.stop.clone(),
            audio.ended.clone(),
        );
        audio.thread = Some(
            std::thread::Builder::new()
                .name("crabplay-monitor-audio".into())
                .spawn(move || MonitorAudio::run(&shared, &bin, &slot, &stop, &ended, first))
                .map_err(|e| Error::io("screen: spawn the sound reader", e))?,
        );
        let until = Instant::now() + AUDIO_START_TIMEOUT;
        let mut l = self.shared.lock();
        while l.sound.is_empty() {
            if Instant::now() >= until || audio.ended.load(Ordering::Acquire) {
                drop(l);
                return Err(Error::process("screen: ffmpeg produced no monitor audio"));
            }
            l = self.shared.wait(l, Duration::from_millis(100));
        }
        drop(l);
        Ok(audio)
    }
}

impl Drop for MonitorAudio {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(p) = &mut *self.process.lock().unwrap_or_else(|e| e.into_inner()) {
            p.kill();
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Frames given to the session per log period: new ones, repeats, captured
/// frames that were replaced before that, and the longest gap.
#[derive(Default)]
struct PaceStats {
    since: Option<Instant>,
    last: Option<Instant>,
    fresh: u32,
    repeated: u32,
    skipped: u64,
    max_gap: Duration,
}

impl PaceStats {
    const PERIOD: Duration = Duration::from_secs(5);

    /// `captured`: frames that arrived since the last one was taken.
    fn note(&mut self, now: Instant, captured: u64) {
        let since = *self.since.get_or_insert(now);
        if let Some(l) = self.last {
            self.max_gap = self.max_gap.max(now - l);
        }
        self.last = Some(now);
        if captured > 0 {
            self.fresh += 1;
            self.skipped += captured - 1;
        } else {
            self.repeated += 1;
        }
        if now - since >= Self::PERIOD {
            let secs = (now - since).as_secs_f64();
            debug!(
                "screen: {:.1} new frames/s, {:.1} repeats/s, {} captured frames replaced, \
                 longest gap {} ms",
                f64::from(self.fresh) / secs,
                f64::from(self.repeated) / secs,
                self.skipped,
                self.max_gap.as_millis()
            );
            *self = PaceStats {
                since: Some(now),
                last: Some(now),
                ..PaceStats::default()
            };
        }
    }
}

/// The capture as packets: see the module documentation. Ends when
/// stopped or when the user ends the screencast; fails when it breaks.
pub struct PortalSource {
    cap: PortalCapture,
    _monitor: Option<MonitorAudio>,
    stop: Stop,
    pacer: FramePacer,
    interval: Duration,
    /// A keyframe is wanted: they come by frame count, so do not let a
    /// still screen delay it.
    hurry: Arc<AtomicBool>,
    stats: PaceStats,
    epoch: Instant,
    last_sent: Option<Instant>,
    last_pts: u64,
    sent_seq: u64,
}

/// How often a still screen's frame is sent again (receivers and the
/// encoder want frames now and then).
const STILL: Duration = Duration::from_millis(100);

impl PortalSource {
    pub fn new(
        cap: PortalCapture,
        fps: u32,
        audio: Option<MonitorAudio>,
        hurry: Arc<AtomicBool>,
        stop: Stop,
    ) -> Self {
        let interval = Duration::from_secs(1) / fps.max(1);
        PortalSource {
            cap,
            _monitor: audio,
            stop,
            pacer: FramePacer::new(Ratio::integer(fps.max(1))),
            interval,
            hurry,
            stats: PaceStats::default(),
            epoch: Instant::now(),
            last_sent: None,
            last_pts: 0,
            sent_seq: 0,
        }
    }

    fn pts(&self, at: Instant) -> u64 {
        at.saturating_duration_since(self.epoch).as_micros() as u64
    }
}

impl PacketSource for PortalSource {
    fn epoch(&self) -> Option<Instant> {
        Some(self.epoch)
    }

    fn next_packet(&mut self) -> io::Result<Option<Packet>> {
        let shared = self.cap.shared.clone();
        let mut l = shared.lock();
        loop {
            if self.stop.requested() {
                return Ok(None);
            }
            if let Some(Ended { why, failed }) = &l.ended {
                if *failed {
                    let e = Error::closed(why.clone()).with_code(CAPTURE_FAILED);
                    return Err(io::Error::other(e));
                }
                info!("screen: {why}");
                return Ok(None);
            }
            // Sound first: it is little and always due.
            if let Some(s) = l.sound.pop_front() {
                drop(l);
                if s.at < self.epoch {
                    l = shared.lock();
                    continue;
                }
                return Ok(Some(Packet::new(Kind::Audio, self.pts(s.at), s.pcm)));
            }
            let now = Instant::now();
            let still = if self.hurry.load(Ordering::Relaxed) {
                self.interval
            } else {
                STILL.max(self.interval)
            };
            let fresh = l.seq != self.sent_seq;
            let due = if fresh {
                self.epoch + Duration::from_micros(self.pacer.next())
            } else {
                self.last_sent.map_or(now, |t| t + still)
            };
            if let (true, Some(frame)) = (now >= due, &l.frame) {
                let frame = frame.clone();
                let at = l.captured.filter(|_| fresh).unwrap_or(now);
                self.stats.note(now, l.seq - self.sent_seq);
                self.sent_seq = l.seq;
                drop(l);
                self.last_sent = Some(now);
                self.pacer.keep(self.pts(now));
                self.last_pts = self.pts(at).max(self.last_pts + 1);
                return Ok(Some(Packet {
                    kind: Kind::Video,
                    pts_us: self.last_pts,
                    payload: frame,
                }));
            }
            let wait = due
                .saturating_duration_since(now)
                .clamp(Duration::from_micros(100), Duration::from_millis(50));
            l = shared.wait(l, wait);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_pod_serializes() {
        for unlimited in [false, true] {
            assert!(spa::pod::Pod::from_bytes(&format_pod(30, unlimited)).is_some());
        }
        assert!(spa::pod::Pod::from_bytes(&buffers_pod()).is_some());
    }

    #[test]
    fn formats_have_names() {
        use spa::param::video::VideoFormat as F;
        assert_eq!(format_name(F::BGRx), Some("bgr0"));
        assert_eq!(format_name(F::RGBA), Some("rgba"));
        assert_eq!(format_name(F::I420), None);
    }

    fn shape(width: u32, height: u32) -> Shape {
        Shape {
            width,
            height,
            format: "bgr0",
        }
    }

    #[test]
    fn a_resized_window_keeps_the_stream_size() {
        // 3x2 pixels with 4 bytes of padding per row.
        let src: Vec<u8> = (0..32).collect();
        // Narrower and taller: cut on the right, black below.
        let mut out = vec![9u8; 2 * 3 * 4];
        assert!(copy_frame(&src, 16, shape(3, 2), &mut out, shape(2, 3)));
        assert_eq!(out[..8], src[..8]);
        assert_eq!(out[8..16], src[16..24]);
        assert_eq!(out[16..], [0; 8]);
        // Wider: black on the right.
        let mut out = vec![9u8; 4 * 2 * 4];
        assert!(copy_frame(&src, 16, shape(3, 2), &mut out, shape(4, 2)));
        assert_eq!(out[12..16], [0; 4]);
        assert_eq!(out[16..28], src[16..28]);
        // A buffer that is too short is not read past its end.
        assert!(!copy_frame(
            &src[..20],
            16,
            shape(3, 2),
            &mut out,
            shape(4, 2)
        ));
    }

    /// Captures the PipeWire node `$NODE` as if the portal had handed it
    /// over, with the sound of the default output if there is any.
    #[test]
    #[ignore = "needs PipeWire and a video node"]
    fn captures_a_pipewire_node() {
        crate::log::to_stderr(crate::log::Level::Debug);
        let env = |k: &str| std::env::var(k).unwrap();
        let socket = format!("{}/pipewire-0", env("XDG_RUNTIME_DIR"));
        let fd = std::os::unix::net::UnixStream::connect(socket).unwrap();
        let node = env("NODE").parse().unwrap();
        let shared = Arc::<Shared>::default();
        let (quit, quit_rx) = pw::channel::channel();
        let thread = std::thread::spawn({
            let shared = shared.clone();
            move || pipewire_loop(fd.into(), node, 60, shared, quit_rx).unwrap()
        });
        let stop = Stop::new();
        let shape = shared.first_shape(&stop).unwrap();
        let cap = PortalCapture {
            shared,
            shape,
            quit: Some(quit),
            thread: Some(thread),
            session: None,
            runtime: None,
        };
        let audio = cap.start_audio(None);
        println!("{cap:?}, sound: {:?}", audio.as_ref().err());
        let mut source = PortalSource::new(cap, 60, audio.ok(), Arc::default(), stop);
        let start = Instant::now();
        let (mut frames, mut sounds, mut latest) = (0, 0, Duration::ZERO);
        while start.elapsed() < Duration::from_secs(5) {
            let p = source.next_packet().unwrap().expect("the capture ended");
            let at = source.epoch + Duration::from_micros(p.pts_us);
            match p.kind {
                Kind::Video => {
                    assert_eq!(p.payload.len(), (shape.width * shape.height * 4) as usize);
                    frames += 1;
                    latest = latest.max(at.elapsed());
                }
                _ => sounds += 1,
            }
        }
        println!("{frames} frames (at most {latest:?} old), {sounds} pieces of sound");
        assert!(frames > 100);
    }

    #[test]
    fn sound_does_not_wait_for_the_picture() {
        let (desk, cap) = fake::Desktop::capture(2, 2);
        let mut source = PortalSource::new(cap, 60, None, Arc::default(), Stop::new());
        let mut next = || source.next_packet().unwrap().unwrap();
        assert_eq!(next().kind, Kind::Video);
        // The screen is still now; the sound comes at once.
        let t = Instant::now();
        desk.sound(1, t + Duration::from_millis(1));
        desk.sound(2, t + Duration::from_millis(11));
        let (a, b) = (next(), next());
        assert_eq!((a.kind, b.kind), (Kind::Audio, Kind::Audio));
        assert_eq!((a.payload[0], b.payload[0]), (1, 2));
        assert_eq!(b.pts_us - a.pts_us, 10_000);
        assert!(t.elapsed() < STILL);
        // And then the still picture again, later.
        assert_eq!(next().kind, Kind::Video);
        assert!(t.elapsed() >= Duration::from_millis(50));
    }

    #[test]
    fn stop_sharing_is_an_end_and_a_broken_capture_an_error() {
        for failed in [false, true] {
            let (_desk, cap) = fake::Desktop::capture(2, 2);
            cap.shared.end("over", failed);
            let mut source = PortalSource::new(cap, 60, None, Arc::default(), Stop::new());
            match source.next_packet() {
                Ok(packet) => assert!(packet.is_none() && !failed),
                Err(e) => {
                    let e = Error::io("capture", e);
                    assert!(failed);
                    assert_eq!(e.code(), Some(CAPTURE_FAILED));
                }
            }
        }
    }

    #[test]
    fn a_new_frame_is_sent_with_its_capture_time() {
        let (desk, cap) = fake::Desktop::capture(2, 2);
        let mut source = PortalSource::new(cap, 60, None, Arc::default(), Stop::new());
        let first = source.next_packet().unwrap().unwrap();
        std::thread::sleep(Duration::from_millis(1));
        desk.frame(&[7; 16]);
        let at = Instant::now();
        // The session comes back late: the time is the capture's.
        std::thread::sleep(Duration::from_millis(40));
        let p = source.next_packet().unwrap().unwrap();
        assert_eq!(p.payload[..], [7; 16]);
        assert!(p.pts_us > first.pts_us);
        assert!(p.pts_us <= source.pts(at));
    }

    #[test]
    fn sound_follows_the_clock() {
        let piece = AUDIO_INTERVAL;
        let t0 = Instant::now();
        let ahead = |a: Instant, b: Instant| {
            a.saturating_duration_since(b).as_secs_f64()
                - b.saturating_duration_since(a).as_secs_f64()
        };
        // Late reads now and then do not move it.
        let mut c = SoundClock::new(t0);
        for n in 0..1000u32 {
            let jitter = Duration::from_millis(if n % 7 == 0 { 90 } else { 0 });
            let at = c.stamp(AUDIO_SAMPLES, t0 + piece * n + jitter);
            assert!(ahead(at, t0 + piece * n - piece).abs() < 0.001, "{n}");
        }
        // Nothing for a second (the output was switched): the sound after it
        // is on time again soon.
        let mut c = SoundClock::new(t0);
        let mut late = 0;
        for n in 0..1000u32 {
            let gap = Duration::from_secs(u64::from(n >= 300));
            let now = t0 + piece * n + gap;
            late += u32::from(ahead(c.stamp(AUDIO_SAMPLES, now), now) < -0.1);
        }
        assert!(late <= 55, "{late} pieces are late");
        // A sound card 1 % slow or fast, for ten minutes.
        for speed in [0.99, 1.01] {
            let mut c = SoundClock::new(t0);
            for n in 0..60_000u32 {
                let now = t0 + (piece * n).mul_f64(speed);
                let at = c.stamp(AUDIO_SAMPLES, now);
                assert!(
                    ahead(at, now).abs() < 0.12,
                    "{speed} {n}: {}",
                    ahead(at, now)
                );
            }
        }
    }
}

/// A desktop to capture without a compositor: the tests push frames and
/// sound where the PipeWire threads would.
#[cfg(test)]
pub(crate) mod fake {
    use super::*;

    #[derive(Clone)]
    pub(crate) struct Desktop(Arc<Shared>, Pool, Shape);

    impl Desktop {
        /// A black screen.
        pub(crate) fn capture(width: u32, height: u32) -> (Desktop, PortalCapture) {
            let shape = Shape {
                width,
                height,
                format: "bgr0",
            };
            let desk = Desktop(Arc::default(), Pool::default(), shape);
            desk.frame(&vec![0; (width * height * 4) as usize]);
            let cap = PortalCapture {
                shared: desk.0.clone(),
                shape,
                quit: None,
                thread: None,
                session: None,
                runtime: None,
            };
            (desk, cap)
        }

        pub(crate) fn frame(&self, pixels: &[u8]) {
            let mut frame = self.1.get(pixels.len());
            frame.copy_from_slice(pixels);
            self.0.push_frame(frame, self.2);
        }

        /// 10 ms of a constant level, captured at `at`.
        pub(crate) fn sound(&self, level: u8, at: Instant) {
            let pcm = [level, 0].repeat(AUDIO_CHUNK / 2);
            self.0.push_sound(Sound { at, pcm });
        }
    }
}
