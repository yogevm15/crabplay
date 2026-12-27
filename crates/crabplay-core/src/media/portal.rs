//! Screen capture through the desktop's ScreenCast portal
//! (xdg-desktop-portal) and PipeWire: the capture path on Wayland (GNOME, KDE,
//! wlroots), where ffmpeg's `x11grab` sees nothing.
//!
//! - The portal asks the user once (its own picker) and hands back a
//!   PipeWire remote and a node; a restore token in the config directory
//!   skips the picker next time (`ScreenTarget::Pick` asks again).
//! - A PipeWire stream on a thread of its own receives raw frames (shared
//!   memory, BGRx/BGRA/RGBx/RGBA); the compositor sends them only when
//!   something changes. They go to a [`Desktop`], from where the session
//!   gets them, together with the sound (`media::monitor`).
//!
//! Sources: the XDG Desktop Portal ScreenCast interface
//! (flatpak.github.io/xdg-desktop-portal, org.freedesktop.portal.ScreenCast);
//! ashpd's `screen_cast_pw` example; PipeWire's video-capture tutorial.

use std::io;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
use ashpd::desktop::{PersistMode, Session};
use pipewire as pw;
use pw::spa;

use crate::error::{Error, ErrorKind, Result};
use crate::media::desktop::Desktop;
use crate::media::packet::Pool;
use crate::opts::ScreenTarget;
use crate::util::runtime::runtime;
use crate::util::stop::Stop;

/// How long to wait for the first frame after the portal answered.
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(10);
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Shape {
    width: u32,
    height: u32,
    /// ffmpeg's name of the pixel format (`bgr0`, ...).
    format: &'static str,
}

/// Something broke; [`Desktop::end`] with `Ok` is the user's end.
fn fail(desktop: &Desktop, why: String) {
    let why = format!("screen: {why}");
    desktop.end(Err(Error::closed(why).with_code(CAPTURE_FAILED)));
}

/// Waits for the first frame, which fixes the stream's shape.
fn first_shape(desktop: &Desktop, shape: &OnceLock<Shape>, stop: &Stop) -> Result<Shape> {
    let deadline = Instant::now() + FIRST_FRAME_TIMEOUT;
    let mut c = desktop.lock();
    loop {
        if let Some(end) = c.ended.take() {
            let cancelled = || {
                Error::closed("screen: the screencast ended (\"Stop sharing\")")
                    .with_code(CANCELLED)
            };
            return Err(end.err().unwrap_or_else(cancelled));
        }
        if let (Some(_), Some(shape)) = (&c.frame, shape.get()) {
            return Ok(*shape);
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
        c = desktop.wait(c, Duration::from_millis(100));
    }
}

/// The portal session (kept open: closing the D-Bus connection ends the
/// screencast) and the PipeWire thread.
pub struct PortalCapture {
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
    /// frame. They go to `desktop`.
    pub fn start(
        desktop: &Arc<Desktop>,
        target: &ScreenTarget,
        fps: u32,
        stop: &Stop,
    ) -> Result<PortalCapture> {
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

        let shape = Arc::<OnceLock<Shape>>::default();
        let (quit_tx, quit_rx) = pw::channel::channel::<()>();
        let thread = {
            let (desktop, shape) = (desktop.clone(), shape.clone());
            let node = opened.node_id;
            std::thread::Builder::new()
                .name("crabplay-pipewire".into())
                .spawn(move || {
                    let shown = desktop.clone();
                    let ended = pipewire_loop(opened.fd, node, fps, shown, shape, quit_rx);
                    if let Err(e) = ended {
                        fail(&desktop, format!("pipewire: {e}"));
                    }
                })
                .map_err(|e| Error::io("portal: spawn the PipeWire thread", e))?
        };
        let mut cap = PortalCapture {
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
        cap.shape = first_shape(desktop, &shape, stop)?;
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
    desktop: Arc<Desktop>,
    /// What the frames that follow look like.
    incoming: Option<Shape>,
    /// What the session gets: the first frame's (a window that is resized
    /// later is cut or gets a border).
    shape: Arc<OnceLock<Shape>>,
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
    desktop: Arc<Desktop>,
    shape: Arc<OnceLock<Shape>>,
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
        desktop,
        incoming: None,
        shape,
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
                        fail(&d.desktop, format!("the screencast failed: {e}"));
                        mainloop.quit();
                    }
                    pw::stream::StreamState::Unconnected => {
                        // "Stop sharing".
                        d.desktop.end(Ok(()));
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
                _ => fail(
                    &d.desktop,
                    format!(
                        "PipeWire offered {:?}, not a format crabplay takes",
                        d.info.format()
                    ),
                ),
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
            let shape = *d.shape.get_or_init(|| incoming);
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
                d.desktop.push_frame(Instant::now(), frame);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::desktop::DesktopSource;
    use crate::media::monitor::MonitorAudio;
    use crate::media::pacer::FramePacer;
    use crate::media::packet::{Kind, PacketSource};
    use crate::util::ratio::Ratio;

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
        let (desktop, shape) = (Arc::<Desktop>::default(), Arc::default());
        let (quit, quit_rx) = pw::channel::channel();
        let thread = std::thread::spawn({
            let (desktop, shape) = (desktop.clone(), Arc::clone(&shape));
            move || pipewire_loop(fd.into(), node, 60, desktop, shape, quit_rx).unwrap()
        });
        let stop = Stop::new();
        let shape = first_shape(&desktop, &shape, &stop).unwrap();
        let cap = PortalCapture {
            shape,
            quit: Some(quit),
            thread: Some(thread),
            session: None,
            runtime: None,
        };
        let audio = MonitorAudio::start(&desktop, None);
        println!("{cap:?}, sound: {:?}", audio.as_ref().err());
        let fps = Ratio::integer(60);
        let capture = (cap, audio.ok());
        let pacer = FramePacer::new(fps);
        let mut source = DesktopSource::new(desktop, capture, fps, pacer, Arc::default(), stop);
        let start = Instant::now();
        let (mut frames, mut sounds, mut latest) = (0, 0, Duration::ZERO);
        while start.elapsed() < Duration::from_secs(5) {
            let p = source.next_packet().unwrap().expect("the capture ended");
            let at = source.epoch().unwrap() + Duration::from_micros(p.pts_us);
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
}
