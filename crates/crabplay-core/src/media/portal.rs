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
//! - [`PortalReader`] turns that into SLRW game input (docs/slrw.md):
//!   each new frame as it arrives (at most the stream's rate; the newest
//!   repeated when the screen is still), plus the default output's monitor as PCM
//!   when sound is on. The session encodes it like `--raw-video` input
//!   (ffmpeg's x264 tuned for latency, or the built-in encoder).
//!
//! Sources: the XDG Desktop Portal ScreenCast interface
//! (flatpak.github.io/xdg-desktop-portal, org.freedesktop.portal.ScreenCast);
//! ashpd's `screen_cast_pw` example; PipeWire's video-capture tutorial.

use std::collections::VecDeque;
use std::io::{self, Read};
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
use ashpd::desktop::{PersistMode, Session};
use pipewire as pw;
use pw::spa;

use crate::error::{Error, Result};
use crate::media::ffmpeg::{self, Process};
use crate::media::slrw::{self, Kind, MAGIC};
use crate::opts::ScreenTarget;
use crate::util::stop::Stop;

/// How long to wait for the first frame after the portal answered.
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(10);
/// The monitor's PCM format and capture interval.
pub const AUDIO_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u8 = 2;
const AUDIO_INTERVAL: Duration = Duration::from_millis(10);
const AUDIO_CHUNK: usize = (AUDIO_RATE as usize / 100) * AUDIO_CHANNELS as usize * 2;
const AUDIO_BACKLOG: usize = 10;
const AUDIO_START_TIMEOUT: Duration = Duration::from_secs(2);
/// The file holding the portal's restore token.
const TOKEN_FILE: &str = "screencast-restore-token";

/// Whether this is a desktop session the portal engine is for.
pub fn wayland_session() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some_and(|w| !w.is_empty())
        || std::env::var("XDG_SESSION_TYPE").as_deref() == Ok("wayland")
}

/// The newest frame and what the stream negotiated.
#[derive(Default)]
struct Latest {
    audio: AudioQueue,
    /// Packed rows, `width * 4` bytes each.
    frame: Vec<u8>,
    width: u32,
    height: u32,
    /// The SLRW pixel format name (`bgr0`, ...).
    format: Option<&'static str>,
    /// Frames received.
    seq: u64,
    /// Why the stream ended, once it did.
    ended: Option<String>,
}

#[derive(Default)]
struct Shared {
    latest: Mutex<Latest>,
    cv: Condvar,
}

impl Shared {
    fn end(&self, why: String) {
        let mut l = self.latest.lock().unwrap();
        if l.ended.is_none() {
            l.ended = Some(why);
        }
        self.cv.notify_all();
    }
}

/// The portal session (kept open: closing the D-Bus connection ends the
/// screencast) and the PipeWire thread.
pub struct PortalCapture {
    shared: Arc<Shared>,
    width: u32,
    height: u32,
    format: &'static str,
    quit: Option<pw::channel::Sender<()>>,
    thread: Option<JoinHandle<()>>,
    // Dropped last, after the PipeWire stream.
    session: Option<Session<Screencast>>,
    runtime: Option<&'static tokio::runtime::Runtime>,
}

impl std::fmt::Debug for PortalCapture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PortalCapture")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("format", &self.format)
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
            ScreenTarget::Window(_) => SourceType::WINDOW,
            ScreenTarget::Pick => SourceType::MONITOR | SourceType::WINDOW,
            _ => SourceType::MONITOR,
        };
        if matches!(target, ScreenTarget::Window(_) | ScreenTarget::Display(2..)) {
            warn!("screen: the desktop's picker chooses the screen or window (the portal cannot be told which)");
        }
        info!("screen: asking the desktop's screen-sharing portal (answer its dialog)");
        let opened = runtime.block_on(open_portal(sources, restore.as_deref()));
        let opened = match opened {
            Err(e) if restore.is_some() => {
                // A stale token (another monitor layout): ask again.
                debug!("portal: restoring failed ({e}); asking again");
                runtime.block_on(open_portal(sources, None))?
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
                        shared.end(format!("pipewire: {e}"));
                    }
                })
                .map_err(|e| Error::io("portal: spawn the PipeWire thread", e))?
        };
        let mut cap = PortalCapture {
            shared,
            width: 0,
            height: 0,
            format: "bgr0",
            quit: Some(quit_tx),
            thread: Some(thread),
            session: Some(opened.session),
            runtime: Some(runtime),
        };

        // The first frame fixes the stream's size and pixel format.
        let deadline = Instant::now() + FIRST_FRAME_TIMEOUT;
        let mut l = cap.shared.latest.lock().unwrap();
        loop {
            if let Some(why) = &l.ended {
                return Err(Error::closed(format!("screen: {why}")));
            }
            if l.seq > 0 {
                break;
            }
            let now = Instant::now();
            if stop.requested() {
                return Err(Error::closed("screen: stopped"));
            }
            if now >= deadline {
                return Err(Error::closed(
                    "screen: the portal's PipeWire stream sent no frame within 10 s",
                ));
            }
            l = cap
                .shared
                .cv
                .wait_timeout(l, (deadline - now).min(Duration::from_millis(100)))
                .unwrap()
                .0;
        }
        let (w, h, f) = (l.width, l.height, l.format.unwrap_or("bgr0"));
        drop(l);
        cap.width = w;
        cap.height = h;
        cap.format = f;
        info!("screen: capturing {w}x{h} ({f}) through the portal");
        Ok(cap)
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    /// The SLRW pixel format of the frames.
    pub fn format(&self) -> &'static str {
        self.format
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
    crate::storage::cli_dir().ok().map(|d| d.join(TOKEN_FILE))
}

struct Opened {
    session: Session<Screencast>,
    node_id: u32,
    size: Option<(i32, i32)>,
    fd: OwnedFd,
    restore_token: Option<String>,
}

async fn open_portal(sources: SourceType, restore: Option<&str>) -> Result<Opened> {
    let err = |what: &str, e: ashpd::Error| Error::protocol(format!("portal: {what}: {e}"));
    let proxy = Screencast::new()
        .await
        .map_err(|e| err("no ScreenCast portal (is xdg-desktop-portal running?)", e))?;
    let cursor = match proxy.available_cursor_modes().await {
        Ok(m) if m.contains(CursorMode::EMBEDDED) => CursorMode::EMBEDDED,
        _ => CursorMode::HIDDEN,
    };
    let session = proxy
        .create_session(Default::default())
        .await
        .map_err(|e| err("CreateSession", e))?;
    proxy
        .select_sources(
            &session,
            SelectSourcesOptions::default()
                .set_cursor_mode(cursor)
                .set_sources(sources)
                .set_multiple(false)
                .set_restore_token(restore)
                .set_persist_mode(PersistMode::ExplicitlyRevoked),
        )
        .await
        .map_err(|e| err("SelectSources", e))?;
    let response = proxy
        .start(&session, None, Default::default())
        .await
        .map_err(|e| err("Start", e))?
        .response()
        .map_err(|e| match e {
            ashpd::Error::Response(_) => {
                Error::closed("screen: the screen-sharing dialog was cancelled")
            }
            e => err("Start", e),
        })?;
    let stream = response
        .streams()
        .first()
        .cloned()
        .ok_or_else(|| Error::closed("screen: nothing was chosen to share"))?;
    let restore_token = response.restore_token().map(str::to_owned);
    let fd = proxy
        .open_pipe_wire_remote(&session, Default::default())
        .await
        .map_err(|e| err("OpenPipeWireRemote", e))?;
    Ok(Opened {
        node_id: stream.pipe_wire_node_id(),
        size: stream.size(),
        session,
        fd,
        restore_token,
    })
}

/// SLRW's name for a PipeWire video format we asked for.
fn slrw_format(f: spa::param::video::VideoFormat) -> Option<&'static str> {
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
    logged_kind: bool,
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
        shared: shared.clone(),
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
                        d.shared.end(format!("the screencast failed: {e}"));
                        mainloop.quit();
                    }
                    pw::stream::StreamState::Unconnected => {
                        d.shared
                            .end("the screencast ended (\"Stop sharing\")".into());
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
            let fmt = slrw_format(d.info.format());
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
            let mut l = d.shared.latest.lock().unwrap();
            match fmt {
                Some(f) => {
                    l.format = Some(f);
                    l.width = size.width;
                    l.height = size.height;
                }
                None => {
                    l.ended = Some(format!(
                        "PipeWire offered {:?}, not a format crabplay takes",
                        d.info.format()
                    ));
                    d.shared.cv.notify_all();
                }
            }
        })
        .process(|stream, d| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let datas = buffer.datas_mut();
            let Some(plane) = datas.first_mut() else {
                return;
            };
            let chunk = plane.chunk();
            let (offset, size, stride) = (
                chunk.offset() as usize,
                chunk.size() as usize,
                chunk.stride(),
            );
            if size == 0 {
                // A cursor-only or empty update.
                return;
            }
            let kind = plane.type_();
            let mut l = d.shared.latest.lock().unwrap();
            let (w, h) = (l.width as usize, l.height as usize);
            if w == 0 || h == 0 || l.format.is_none() {
                return;
            }
            let row = w * 4;
            let stride = if stride > 0 { stride as usize } else { row };
            let mut frame = std::mem::take(&mut l.frame);
            frame.resize(row * h, 0);
            let pack = |src: &[u8], frame: &mut [u8]| -> bool {
                let Some(src) = src.get(offset..) else {
                    return false;
                };
                if stride < row || src.len() < stride * (h - 1) + row {
                    return false;
                }
                for y in 0..h {
                    frame[y * row..(y + 1) * row]
                        .copy_from_slice(&src[y * stride..y * stride + row]);
                }
                true
            };
            if !d.logged_kind {
                debug!("pipewire: frames arrive as {kind:?}");
                d.logged_kind = true;
            }
            let ok = match plane.data() {
                Some(bytes) => pack(bytes, &mut frame),
                None => false,
            };
            l.frame = frame;
            if !ok {
                return;
            }
            l.seq += 1;
            d.shared.cv.notify_all();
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

/// A monitor read and the time its first sample was captured.
struct AudioChunk {
    captured: Instant,
    pcm: [u8; AUDIO_CHUNK],
}

#[derive(Default)]
struct AudioQueue {
    chunks: VecDeque<AudioChunk>,
    ended: bool,
}

impl AudioQueue {
    fn push(&mut self, chunk: AudioChunk) {
        if self.chunks.len() == AUDIO_BACKLOG {
            self.chunks.pop_front();
            trace!("screen: discarded old monitor audio");
        }
        self.chunks.push_back(chunk);
    }
}

/// The default output's monitor through ffmpeg's PulseAudio input.
pub struct MonitorAudio {
    process: Process,
    thread: Option<JoinHandle<()>>,
}

impl PortalCapture {
    pub fn start_audio(&self, ffmpeg_path: Option<&std::path::Path>) -> Result<MonitorAudio> {
        let bin = ffmpeg::locate(ffmpeg_path)?;
        let rate = AUDIO_RATE.to_string();
        let channels = AUDIO_CHANNELS.to_string();
        let fragment = AUDIO_CHUNK.to_string();
        let args = [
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
        .map(std::ffi::OsString::from);
        let mut process = Process::spawn_logging(&bin, &args, crate::log::Level::Warn)?;
        let mut out = process
            .take_stdout()
            .ok_or_else(|| Error::process("monitor stdout not piped"))?;
        let shared = self.shared.clone();
        let thread = std::thread::Builder::new()
            .name("crabplay-monitor-audio".into())
            .spawn(move || {
                loop {
                    let mut pcm = [0u8; AUDIO_CHUNK];
                    if out.read_exact(&mut pcm).is_err() {
                        break;
                    }
                    let captured = Instant::now() - AUDIO_INTERVAL;
                    shared
                        .latest
                        .lock()
                        .unwrap()
                        .audio
                        .push(AudioChunk { captured, pcm });
                    shared.cv.notify_all();
                }
                shared.latest.lock().unwrap().audio.ended = true;
                shared.cv.notify_all();
            })
            .map_err(|e| Error::io("screen: spawn the sound reader", e))?;
        let audio = MonitorAudio {
            process,
            thread: Some(thread),
        };
        let (latest, _) = self
            .shared
            .cv
            .wait_timeout_while(
                self.shared.latest.lock().unwrap(),
                AUDIO_START_TIMEOUT,
                |latest| latest.audio.chunks.is_empty() && !latest.audio.ended,
            )
            .unwrap();
        if latest.audio.chunks.is_empty() || latest.audio.ended {
            // The guard must be dropped before joining the reader.
            drop(latest);
            return Err(Error::process("screen: ffmpeg produced no monitor audio"));
        }
        drop(latest);
        Ok(audio)
    }
}

impl Drop for MonitorAudio {
    fn drop(&mut self) {
        self.process.kill();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Frames sent per log period: new ones, repeats, captured frames that
/// were replaced before they could be sent, and the longest gap.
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

    fn note(&mut self, fresh: bool, now: Instant, captured: u64) {
        let since = *self.since.get_or_insert(now);
        if let Some(l) = self.last {
            self.max_gap = self.max_gap.max(now - l);
        }
        self.last = Some(now);
        if fresh {
            self.fresh += 1;
            self.skipped += captured.saturating_sub(1);
        } else {
            self.repeated += 1;
        }
        if now - since >= Self::PERIOD {
            let secs = (now - since).as_secs_f64();
            debug!(
                "screen: {:.1} new frames/s, {:.1} repeats/s, {} captured frames replaced \
                 before sending, longest gap {} ms",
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

/// SLRW game input from a [`PortalCapture`] (and sound): see the module
/// documentation. EOF when stopped or when the screencast ends.
pub struct PortalReader {
    cap: PortalCapture,
    monitor: Option<MonitorAudio>,
    stop: Stop,
    /// The shortest gap between frames (a little under the frame
    /// interval, so a compositor at exactly the stream's rate is never
    /// held back).
    min_gap: Duration,
    /// How long the screen stays still before the newest frame is sent
    /// again (receivers and the encoder want frames now and then).
    idle: Duration,
    stats: PaceStats,
    t0: Instant,
    last_sent: Option<Instant>,
    sent_seq: u64,
    buf: Vec<u8>,
    pos: usize,
    started: bool,
    ended: bool,
    frame: Vec<u8>,
}

impl PortalReader {
    pub fn new(cap: PortalCapture, fps: u32, audio: Option<MonitorAudio>, stop: Stop) -> Self {
        let frame = vec![0u8; cap.width as usize * cap.height as usize * 4];
        PortalReader {
            cap,
            monitor: audio,
            stop,
            min_gap: Duration::from_nanos(800_000_000 / u64::from(fps.max(1))),
            idle: Duration::from_nanos(3_000_000_000 / u64::from(fps.max(1)))
                .max(Duration::from_millis(50)),
            stats: PaceStats::default(),
            t0: Instant::now(),
            last_sent: None,
            sent_seq: 0,
            buf: Vec::new(),
            pos: 0,
            started: false,
            ended: false,
            frame,
        }
    }

    fn push_audio(&mut self, chunk: AudioChunk) {
        let pts = chunk.captured.saturating_duration_since(self.t0);
        slrw::write_packet(
            &mut self.buf,
            Kind::Audio,
            pts.as_micros() as u64,
            &chunk.pcm,
        )
        .expect("writing to a Vec");
    }

    fn refill(&mut self) -> io::Result<bool> {
        self.buf.clear();
        self.pos = 0;
        if !self.started {
            self.started = true;
            self.t0 = Instant::now();
            self.buf.extend_from_slice(MAGIC);
            return Ok(true);
        }
        if self.ended {
            return Ok(false);
        }
        let shared = self.cap.shared.clone();
        let mut latest = shared.latest.lock().unwrap();
        loop {
            if self.stop.requested() {
                return Ok(false);
            }
            if let Some(why) = &latest.ended {
                info!("screen: {why}");
                self.ended = true;
                return Ok(false);
            }
            if self.monitor.is_some() && latest.audio.ended {
                warn!("screen: the audio monitor disconnected");
                self.ended = true;
                return Err(io::Error::other("screen: the audio monitor disconnected"));
            }

            let now = Instant::now();
            let (fresh_at, repeat_at) = match self.last_sent {
                Some(t) => (t + self.min_gap, t + self.idle),
                None => (now, now),
            };
            let fresh = latest.seq != self.sent_seq;
            if (fresh && now >= fresh_at) || now >= repeat_at {
                self.stats.note(fresh, now, latest.seq - self.sent_seq);
                self.sent_seq = latest.seq;
                if self.last_sent.is_none() {
                    latest.audio.chunks.clear();
                }
                self.last_sent = Some(now);
                self.copy_frame(&latest);
                drop(latest);
                slrw::write_packet(
                    &mut self.buf,
                    Kind::Video,
                    (now - self.t0).as_micros() as u64,
                    &self.frame,
                )
                .expect("writing to a Vec");
                return Ok(true);
            }

            // A static screen still needs a continuous audio stream.
            if let Some(chunk) = latest.audio.chunks.pop_front() {
                drop(latest);
                self.push_audio(chunk);
                return Ok(true);
            }
            let until = if fresh { fresh_at } else { repeat_at };
            let wait = (until - now).min(Duration::from_millis(50));
            latest = shared.cv.wait_timeout(latest, wait).unwrap().0;
        }
    }

    fn copy_frame(&mut self, latest: &Latest) {
        let (w, h) = (self.cap.width as usize, self.cap.height as usize);
        let (lw, lh) = (latest.width as usize, latest.height as usize);
        if (w, h) == (lw, lh) {
            self.frame.copy_from_slice(&latest.frame[..w * h * 4]);
            return;
        }
        // The window was resized. Copy the overlap and fill the rest with black.
        self.frame.fill(0);
        let cw = lw.min(w) * 4;
        for y in 0..lh.min(h) {
            self.frame[y * w * 4..y * w * 4 + cw]
                .copy_from_slice(&latest.frame[y * lw * 4..y * lw * 4 + cw]);
        }
    }
}

impl Read for PortalReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.buf.len() && !self.refill()? {
            return Ok(0);
        }
        let n = out.len().min(self.buf.len() - self.pos);
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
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
    fn formats_map_to_slrw() {
        use spa::param::video::VideoFormat as F;
        assert_eq!(slrw_format(F::BGRx), Some("bgr0"));
        assert_eq!(slrw_format(F::RGBA), Some("rgba"));
        assert_eq!(slrw_format(F::I420), None);
    }

    #[test]
    fn audio_flows_before_the_next_video_frame() {
        let shared = Arc::new(Shared::default());
        {
            let mut latest = shared.latest.lock().unwrap();
            latest.frame = vec![0; 16];
            latest.width = 2;
            latest.height = 2;
            latest.seq = 1;
            latest.audio.push(AudioChunk {
                captured: Instant::now(),
                pcm: [1; AUDIO_CHUNK],
            });
        }
        let cap = PortalCapture {
            shared: shared.clone(),
            width: 2,
            height: 2,
            format: "bgr0",
            quit: None,
            thread: None,
            session: None,
            runtime: None,
        };
        let mut reader = PortalReader::new(cap, 60, None, Stop::new());
        reader.idle = Duration::from_secs(10);
        let mut stream = slrw::SlrwReader::new(reader);
        assert_eq!(stream.next_packet().unwrap().unwrap().kind, Kind::Video);
        {
            let mut latest = shared.latest.lock().unwrap();
            assert!(latest.audio.chunks.is_empty());
            for i in 0..=AUDIO_BACKLOG {
                latest.audio.push(AudioChunk {
                    captured: Instant::now(),
                    pcm: [i as u8; AUDIO_CHUNK],
                });
            }
        }
        let packet = stream.next_packet().unwrap().unwrap();
        assert_eq!(packet.kind, Kind::Audio);
        assert_eq!(packet.payload, [1; AUDIO_CHUNK]);
    }
}
