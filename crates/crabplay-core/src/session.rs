//! Orchestration: connect → choose the input → fanout → teardown (PLAN §3).
//!
//! Owner: lead.
//!
//! `play` / `debug pattern`:
//!
//! 1. Probe the input: an MP4/MOV/Matroska file with our own demuxer
//!    (`media::passthrough::probe`), anything else with `ffprobe`: size,
//!    frame rate, audio or not, finite (paced) or live.
//! 2. Resolve every `--to` (discovery for names; `ADDR[:PORT]` skips it)
//!    and connect all sinks before any input starts. Cast sinks negotiate
//!    OFFER/ANSWER here, so their capabilities are final; the offer keeps
//!    a passable file's bitrate and AAC, and offers AAC for an encoding
//!    game.
//! 3. Choose the input (`media::input`): a file that fits every receiver
//!    is sent unchanged (`PassthroughInput`), `--raw-video ...:h264` reads
//!    the game's H.264 (`SlrwEncodedInput`), raw SLRW and the test pattern
//!    use the built-in encoder (`media::builtin`) with `--encoder builtin`
//!    or when ffmpeg is missing, everything else is encoded by ffmpeg
//!    (`FfmpegInput`) after planning the encode from the user's options
//!    and the sinks' capabilities. ffmpeg is only located when needed.
//! 4. Push every frame through the fanout; while a sink wants a keyframe,
//!    ask the input for one (only an encoding game can). A receiver that
//!    drops out is reconnected meanwhile (`rejoin`, `--reconnect`).
//! 5. Tear down on EOF (after one playout delay, so the tail plays), on
//!    Ctrl-C / SIGTERM / `q` (see `util::interrupt`, without draining), or
//!    when every receiver has ended the session. Every sink's `stop()` runs
//!    (Cast: STOP + CLOSE) and the input finishes (ffmpeg is reaped).

use std::ffi::OsString;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::process::{Command as StdCommand, Stdio};
use std::time::{Duration, Instant};

use crate::browser::player_options::PlayerOptions;
use crate::cast::CastOptions;
use crate::ctx::Ctx;
use crate::error::{Error, Result};
use crate::events::{
    self, AudioStarted, ConnectedEvent, EndInfo, Event, Events, Progress, ReceiverEnd,
    ReceiverEndInfo, ReceiverState, ReceiverStats, Started, Stats, Step, VideoStarted,
};
#[cfg(feature = "h264")]
use crate::media::builtin::{BuiltinInput, BuiltinOptions, VideoOut};
use crate::media::fanout::{Fanout, FanoutConfig, SinkEnd};
#[cfg(feature = "ffmpeg")]
use crate::media::ffmpeg::{self, Source};
#[cfg(feature = "ffmpeg")]
use crate::media::input::FfmpegInput;
#[cfg(feature = "files")]
use crate::media::input::PassthroughInput;
use crate::media::input::{self, EncodedOptions, Input, SlrwEncodedInput};
#[cfg(feature = "files")]
use crate::media::passthrough;
#[cfg(feature = "ffmpeg")]
use crate::media::rawin;
use crate::opts::{
    BrowserOptions, Command, InputSpec, PlayOptions, RawAudioSpec, Size, BROWSER_TARGET,
};
use crate::types::{
    AudioCodec, AudioFamily, AudioFormat, AudioPlan, Capabilities, EncodePlan, Encoder, Sink,
    TrackKind, VideoCodec, VideoPlan,
};
use crate::util::ratio::Ratio;

pub fn run(cmd: Command, ctx: &Ctx, io: GameIo) -> Result<()> {
    let cmd_name = cmd.name();
    match cmd {
        Command::Discover { .. }
        | Command::Pair { .. }
        | Command::Unpair { .. }
        | Command::Tunnel { .. }
        | Command::Qr { .. } => Err(Error::usage(format!("{} is not a session", cmd_name))),
        Command::Play(opts) | Command::TestPattern(opts) => play_io(opts, io, ctx),
        Command::Share(opts) if opts.page.is_some() => Err(Error::feature("headless", "share URL")),
        Command::Share(_) => Err(Error::feature("share", "share")),
        Command::Screen(opts) => screen::screen(opts, ctx),
        #[cfg(feature = "ffmpeg")]
        Command::DebugPipeline(o) => crate::media::debug::run(&o),
        #[cfg(not(feature = "ffmpeg"))]
        Command::DebugPipeline(_) => Err(Error::feature("ffmpeg", "debug pipeline")),
    }
}

/// How long `--to NAME` browses before giving up.
const DISCOVER_TIMEOUT: Duration = Duration::from_secs(4);
/// Cast control port.
const CAST_PORT: u16 = 8009;
/// AirPlay control port (for `ADDR:7000` and `airplay:ADDR`).
const AIRPLAY_PORT: u16 = 7000;
/// Target playout delay without `--latency`. Cast needs room for a
/// retransmission or two on Wi-Fi. openscreen's sender default is 200 ms,
/// but a Google TV on Wi-Fi has feedback gaps of ~220 ms, which overflow
/// the in-flight window a few times per 5 minutes at 200 ms (each costing
/// up to a GOP); docs/measurements.md. `--latency` goes lower on good networks.
pub const DEFAULT_LATENCY_MS: u32 = 300;
/// The least playout delay of a share over the tunnel (docs/tunnels.md).
pub const REMOTE_SHARE_LATENCY_MS: u32 = 300;
/// Largest default output (an input larger than this is scaled down).
const DEFAULT_MAX_SIZE: Size = Size {
    width: 1920,
    height: 1080,
};
/// Output size when neither `--size` nor the input says.
const FALLBACK_SIZE: Size = Size {
    width: 1280,
    height: 720,
};
const FALLBACK_FPS: Ratio = Ratio::integer(30);
const MAX_DEFAULT_FPS: u32 = 60;
/// Default bitrate: bits per pixel per frame, clamped below.
const DEFAULT_BITS_PER_PIXEL: f64 = 0.1;
const MIN_DEFAULT_KBPS: u32 = 1_000;
const MAX_DEFAULT_KBPS: u32 = 20_000;
/// How long `ffprobe` may take before we go on without it.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// Opus frames: 10 ms (lowest latency libopus offers without overhead
/// blowing up).
const OPUS_FRAME_SAMPLES: u32 = 480;
const AAC_FRAME_SAMPLES: u32 = 1024;
const AUDIO_KBPS: u32 = 128;
/// How long the session waits for every sink's `start()` before it pulls
/// the input anyway.
const SINK_START_WAIT: Duration = Duration::from_secs(5);

// ---------------------------------------------------------------------------
// Targets

/// A resolved `--to`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Target {
    Cast {
        addr: SocketAddr,
        name: String,
    },
    AirPlay {
        name: String,
        addr: SocketAddr,
        /// The discovered device (for the credentials lookup).
        device: Option<Box<crate::net::device::Device>>,
    },
    /// `--to browser`: a player page on 127.0.0.1 (W14). The options
    /// are filled in once the budget is known ([`configure_browsers`]).
    Browser(Box<PlayerOptions>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Protocol {
    Cast,
    AirPlay,
}

/// `cast:` / `airplay:` prefixes force a protocol; `ADDR[:PORT]` skips
/// discovery (bare addresses are Cast on 8009, port 7000 is AirPlay).
fn parse_target(query: &str) -> (Option<Protocol>, &str) {
    for (prefix, proto) in [("cast:", Protocol::Cast), ("airplay:", Protocol::AirPlay)] {
        if query.len() > prefix.len() && query[..prefix.len()].eq_ignore_ascii_case(prefix) {
            return (Some(proto), &query[prefix.len()..]);
        }
    }
    (None, query)
}

fn address_target(forced: Option<Protocol>, rest: &str) -> Option<Target> {
    let addr = match rest.parse::<SocketAddr>() {
        Ok(a) => a,
        Err(_) => {
            let ip = rest
                .trim_start_matches('[')
                .trim_end_matches(']')
                .parse::<IpAddr>()
                .ok()?;
            let port = match forced {
                Some(Protocol::AirPlay) => AIRPLAY_PORT,
                _ => CAST_PORT,
            };
            SocketAddr::new(ip, port)
        }
    };
    let proto = forced.unwrap_or(if addr.port() == AIRPLAY_PORT {
        Protocol::AirPlay
    } else {
        Protocol::Cast
    });
    let name = addr.to_string();
    Some(match proto {
        Protocol::Cast => Target::Cast { addr, name },
        Protocol::AirPlay => Target::AirPlay {
            name,
            addr,
            device: None,
        },
    })
}

fn device_target(dev: &crate::net::device::Device, forced: Option<Protocol>) -> Result<Target> {
    let name = dev.name.clone();
    let cast = dev
        .cast
        .as_ref()
        .filter(|_| forced != Some(Protocol::AirPlay));
    match cast {
        // AirPlay mirroring is not implemented yet, so a device with both
        // (Samsung, LG) goes over Cast.
        Some(c) if dev.cast_video() => Ok(Target::Cast {
            addr: SocketAddr::new(c.endpoint.addr(), c.endpoint.port),
            name,
        }),
        Some(_) if dev.airplay.is_none() => Err(Error::unsupported(format!(
            "{name} is a Cast audio device (no video output)"
        ))),
        _ if dev.airplay.is_some() && forced != Some(Protocol::Cast) => {
            let ep = dev
                .airplay
                .as_ref()
                .or(dev.raop.as_ref())
                .map(|a| &a.endpoint)
                .ok_or_else(|| Error::not_found(format!("{name} has no AirPlay endpoint")))?;
            Ok(Target::AirPlay {
                name,
                addr: SocketAddr::new(ep.addr(), ep.port),
                device: Some(Box::new(dev.clone())),
            })
        }
        _ => Err(Error::not_found(format!(
            "{name} has no {} endpoint",
            if forced == Some(Protocol::AirPlay) {
                "AirPlay"
            } else {
                "Cast"
            }
        ))),
    }
}

fn resolve_target(query: &str) -> Result<Target> {
    if query.eq_ignore_ascii_case(BROWSER_TARGET) {
        return Ok(Target::Browser(Box::default()));
    }
    let (forced, rest) = parse_target(query);
    if let Some(t) = address_target(forced, rest) {
        return Ok(t);
    }
    let dev = crate::net::discover::resolve(rest, DISCOVER_TIMEOUT, &[])?.ok_or_else(|| {
        Error::not_found(format!("no receiver named {rest:?}"))
            .with_code("no-receiver")
            .with_device(rest)
    })?;
    let t = device_target(&dev, forced)?;
    debug!("resolved {query:?} to {t:?}");
    Ok(t)
}

// ---------------------------------------------------------------------------
// Input probing

/// What `ffprobe` says about the input. Every field is optional: unknown
/// inputs (capture devices, URLs that time out) keep the defaults.
#[derive(Debug, Clone, Default, PartialEq)]
struct InputInfo {
    width: Option<u32>,
    height: Option<u32>,
    fps: Option<Ratio>,
    /// `None`: unknown (ffmpeg maps `0:a:0?`, so a missing track is fine).
    has_audio: Option<bool>,
    has_video: Option<bool>,
    /// Finite media (a file): paced with `-re` by default.
    duration: Option<f64>,
}

/// Parses `ffprobe -of compact` output (`stream|codec_type=video|width=...`
/// and `format|duration=...` lines).
fn parse_ffprobe(text: &str) -> InputInfo {
    let mut info = InputInfo {
        has_audio: Some(false),
        has_video: Some(false),
        ..InputInfo::default()
    };
    for line in text.lines() {
        let mut fields = line.trim().split('|');
        let section = fields.next().unwrap_or("");
        let kv: Vec<(&str, &str)> = fields.filter_map(|f| f.split_once('=')).collect();
        let get = |k: &str| kv.iter().find(|(key, _)| *key == k).map(|(_, v)| *v);
        match section {
            "stream" => match get("codec_type") {
                Some("video") if info.has_video != Some(true) => {
                    // Cover art and the like are "video" with no frame rate.
                    let fps = get("avg_frame_rate")
                        .and_then(|r| r.parse::<Ratio>().ok())
                        .filter(|r| r.den > 0 && r.num > 0 && r.as_f64() <= 240.0);
                    info.has_video = Some(true);
                    info.width = get("width").and_then(|w| w.parse().ok()).filter(|&w| w > 0);
                    info.height = get("height")
                        .and_then(|h| h.parse().ok())
                        .filter(|&h| h > 0);
                    info.fps = fps;
                }
                Some("audio") => info.has_audio = Some(true),
                _ => {}
            },
            "format" => {
                info.duration = get("duration")
                    .and_then(|d| d.parse::<f64>().ok())
                    .filter(|d| d.is_finite() && *d > 0.0);
            }
            _ => {}
        }
    }
    info
}

/// What ffprobe says about a file or URL, if there is an ffmpeg.
fn probe_with_ffmpeg(tools: &mut Tools<'_>, url: &OsString) -> InputInfo {
    match tools.get() {
        #[cfg(feature = "ffmpeg")]
        Ok((bin, _)) => probe_input(bin, url),
        #[cfg(not(feature = "ffmpeg"))]
        Ok((_, never)) => match *never {},
        Err(e) => {
            debug!("not probing the input: {e}");
            InputInfo::default()
        }
    }
}

#[cfg(feature = "ffmpeg")]
/// Runs ffprobe on a file or URL. Any failure means "unknown".
fn probe_input(ffmpeg: &Path, url: &OsString) -> InputInfo {
    let Some(ffprobe) = ffmpeg::locate_sibling(ffmpeg, "ffprobe") else {
        debug!("ffprobe not found; not probing the input");
        return InputInfo::default();
    };
    let child = StdCommand::new(&ffprobe)
        .args(["-v", "error", "-show_entries"])
        .arg("stream=codec_type,width,height,avg_frame_rate:format=duration")
        .args(["-of", "compact"])
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => {
            debug!("cannot run {}: {e}", ffprobe.display());
            return InputInfo::default();
        }
    };
    let read = |pipe: Option<Box<dyn std::io::Read + Send>>| {
        std::thread::spawn(move || {
            let mut s = Vec::new();
            if let Some(mut p) = pipe {
                let _ = p.read_to_end(&mut s);
            }
            String::from_utf8_lossy(&s).into_owned()
        })
    };
    let out = read(child.stdout.take().map(|p| Box::new(p) as _));
    let err = read(child.stderr.take().map(|p| Box::new(p) as _));
    let deadline = Instant::now() + PROBE_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                warn!("ffprobe did not finish; going on without it");
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let out = out.join().unwrap_or_default();
    let err = err.join().unwrap_or_default();
    match status {
        Some(s) if s.success() => {
            let info = parse_ffprobe(&out);
            debug!("ffprobe: {info:?}");
            info
        }
        Some(s) => {
            let last = err.lines().last().unwrap_or("").trim();
            warn!("ffprobe failed ({s}): {last}");
            InputInfo::default()
        }
        None => InputInfo::default(),
    }
}

// ---------------------------------------------------------------------------
// Planning

/// What we would like to send, before the receivers had their say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Desired {
    size: Size,
    fps: Ratio,
    bitrate_kbps: u32,
    latency_ms: u32,
}

/// The largest even size with `w:h`'s aspect ratio that fits `max`.
fn fit(w: u32, h: u32, max_w: u32, max_h: u32) -> Size {
    let even = |x: u64| (x.max(2) & !1) as u32;
    let (w64, h64) = (w.max(1) as u64, h.max(1) as u64);
    if w <= max_w && h <= max_h {
        return Size {
            width: even(w64),
            height: even(h64),
        };
    }
    // Scale by the tighter of the two limits.
    if w64 * max_h as u64 >= h64 * max_w as u64 {
        Size {
            width: even(max_w as u64),
            height: even(h64 * max_w as u64 / w64),
        }
    } else {
        Size {
            width: even(w64 * max_h as u64 / h64),
            height: even(max_h as u64),
        }
    }
}

fn default_bitrate(size: Size, fps: Ratio) -> u32 {
    let kbps =
        size.width as f64 * size.height as f64 * fps.as_f64() * DEFAULT_BITS_PER_PIXEL / 1000.0;
    (kbps as u32).clamp(MIN_DEFAULT_KBPS, MAX_DEFAULT_KBPS)
}

fn ratio_min(a: Ratio, b: Ratio) -> Ratio {
    if b.as_f64() < a.as_f64() {
        b
    } else {
        a
    }
}

fn desired(opts: &PlayOptions, input: &InputInfo) -> Desired {
    let raw = opts.raw_video.as_ref();
    let size = opts.size.unwrap_or_else(|| {
        let (w, h) = match (raw, input.width, input.height) {
            (Some(r), _, _) => (r.size.width, r.size.height),
            (None, Some(w), Some(h)) => (w, h),
            _ => (FALLBACK_SIZE.width, FALLBACK_SIZE.height),
        };
        fit(w, h, DEFAULT_MAX_SIZE.width, DEFAULT_MAX_SIZE.height)
    });
    let fps = opts.fps.unwrap_or_else(|| {
        let f = raw.map(|r| r.fps).or(input.fps).unwrap_or(FALLBACK_FPS);
        ratio_min(f, Ratio::integer(MAX_DEFAULT_FPS))
    });
    Desired {
        size,
        fps,
        bitrate_kbps: opts
            .bitrate_kbps
            .unwrap_or_else(|| default_bitrate(size, fps)),
        latency_ms: opts.latency_ms.unwrap_or(DEFAULT_LATENCY_MS),
    }
}

fn cast_options(d: &Desired, audio: bool) -> CastOptions {
    CastOptions {
        latency_ms: d.latency_ms,
        max_width: d.size.width,
        max_height: d.size.height,
        max_fps: d.fps,
        max_bitrate_kbps: d.bitrate_kbps,
        audio,
        ..CastOptions::default()
    }
}

/// The first audio format of the family that every sink of it accepts.
fn common_audio(caps: &[&Capabilities]) -> Option<AudioFormat> {
    let first = caps.first()?;
    first
        .audio_formats
        .iter()
        .find(|f| caps.iter().all(|c| c.accepts_audio(f)))
        .copied()
}

fn audio_plan(family: AudioFamily, f: AudioFormat) -> Option<AudioPlan> {
    if family == AudioFamily::AirPlay && f.codec == AudioCodec::Alac {
        // ffmpeg's ALAC encoder only makes 4096-sample frames; the AirPlay
        // sink wraps 352-sample PCM frames as verbatim ALAC instead.
        return Some(AudioPlan {
            family,
            codec: AudioCodec::PcmS16le,
            sample_rate: f.sample_rate,
            channels: f.channels,
            frame_samples: crate::airplay::ALAC_FRAME_SAMPLES,
            bitrate_kbps: None,
        });
    }
    let (frame_samples, bitrate) = match f.codec {
        AudioCodec::Opus => (OPUS_FRAME_SAMPLES, Some(AUDIO_KBPS)),
        AudioCodec::AacLc => (AAC_FRAME_SAMPLES, Some(AUDIO_KBPS)),
        _ => return None,
    };
    Some(AudioPlan {
        family,
        codec: f.codec,
        sample_rate: f.sample_rate,
        channels: f.channels,
        frame_samples,
        bitrate_kbps: bitrate,
    })
}

/// "PCM 48000 Hz 2 ch": an audio track by its codec, not its family (the
/// AirPlay family's PCM also feeds browsers).
fn audio_label(codec: AudioCodec, sample_rate: u32, channels: u8) -> String {
    let name = match codec {
        AudioCodec::PcmS16le => "PCM",
        AudioCodec::AacLc => "AAC-LC",
        AudioCodec::AacEld => "AAC-ELD",
        AudioCodec::Opus => "Opus",
        AudioCodec::Alac => "ALAC",
    };
    format!("{name} {sample_rate} Hz {channels} ch")
}

/// The encode plan: `d` clamped by every sink's capabilities.
fn plan(d: &Desired, encoder: Encoder, caps: &[&Capabilities], audio: bool) -> Result<EncodePlan> {
    if caps.is_empty() {
        return Err(Error::usage("no receivers"));
    }
    if let Some(c) = caps
        .iter()
        .find(|c| !c.video_codecs.contains(&VideoCodec::H264))
    {
        return Err(Error::unsupported(format!(
            "a receiver does not take H.264 (it offers {:?})",
            c.video_codecs
        )));
    }
    let max_w = caps.iter().map(|c| c.max_width).min().unwrap_or(0);
    let max_h = caps.iter().map(|c| c.max_height).min().unwrap_or(0);
    if max_w < 2 || max_h < 2 {
        return Err(Error::unsupported("a receiver allows no video size"));
    }
    let size = fit(d.size.width, d.size.height, max_w, max_h);
    let fps = caps
        .iter()
        .map(|c| c.max_fps)
        .filter(|f| f.num > 0 && f.den > 0)
        .fold(d.fps, ratio_min);
    // A Cast receiver's maxPixelsPerSecond: a smaller picture, the same
    // frame rate.
    let rate = caps.iter().filter_map(|c| c.max_pixels_per_second).min();
    let fitted = fit_pixel_rate(size, fps, rate);
    if fitted != size {
        info!(
            "plan: {}x{}@{fps} is more than a receiver decodes ({} pixels/s): {}x{}",
            size.width,
            size.height,
            rate.unwrap_or(0),
            fitted.width,
            fitted.height
        );
    }
    let size = fitted;
    let mut bitrate = d.bitrate_kbps;
    for c in caps {
        if let Some(b) = c.max_bitrate_kbps.filter(|&b| b > 0) {
            bitrate = bitrate.min(b);
        }
    }
    let latency_ms = latency(d, caps);
    let mut audio_plans = Vec::new();
    if audio {
        for family in [AudioFamily::Cast, AudioFamily::AirPlay] {
            let of: Vec<&Capabilities> = caps
                .iter()
                .copied()
                .filter(|c| c.audio_family == family)
                .collect();
            if of.is_empty() {
                continue;
            }
            match common_audio(&of).and_then(|f| audio_plan(family, f)) {
                Some(p) => audio_plans.push(p),
                None => warn!("no audio format all {family:?} receivers take; video only"),
            }
        }
    }
    Ok(EncodePlan {
        video: VideoPlan {
            codec: VideoCodec::H264,
            encoder,
            width: size.width,
            height: size.height,
            fps,
            bitrate_kbps: bitrate.max(100),
            // AirPlay receivers want an IDR at least every ~0.5 s.
            gop: if caps.iter().any(|c| c.audio_family == AudioFamily::AirPlay) {
                fps.ceil().div_ceil(2).max(1)
            } else {
                fps.ceil().max(1)
            },
        },
        audio: audio_plans,
        latency_ms,
    })
}

// ---------------------------------------------------------------------------
// The session

/// Connects one target (the tests substitute fakes).
type Connector<'a> = &'a (dyn Fn(&Target, &CastOptions, &crate::airplay::MirrorOptions) -> Result<Box<dyn Sink>>
         + Sync);

fn connect_one(
    t: &Target,
    _opts: &CastOptions,
    mirror: &crate::airplay::MirrorOptions,
    ctx: &Ctx,
) -> Result<Box<dyn Sink>> {
    match t {
        Target::Cast { name, .. } => Err(Error::feature("cast", name)),
        #[cfg(not(feature = "airplay"))]
        Target::AirPlay { name, .. } => Err(Error::feature("airplay", name)),
        #[cfg(feature = "airplay")]
        Target::AirPlay { addr, device, .. } => {
            let target = crate::airplay::pair::Target {
                addr: *addr,
                device: device.as_deref().cloned(),
            };
            Ok(Box::new(crate::airplay::sink::connect_mirror(
                &target,
                mirror,
                &ctx.storage,
            )?))
        }
        Target::Browser(o) => Err(Error::feature("player", &o.name)),
    }
}

fn target_name(t: &Target) -> &str {
    match t {
        Target::Cast { name, .. } | Target::AirPlay { name, .. } => name,
        Target::Browser(o) => &o.name,
    }
}

/// Sets up the `--to browser` targets: the page's options, the session's
/// playout budget and whether audio goes there.
fn configure_browsers(
    targets: &mut [Target],
    opts: &BrowserOptions,
    latency_ms: u32,
    audio: bool,
    storage: &crate::storage::Storage,
) {
    if !targets.iter().any(|t| matches!(t, Target::Browser(_))) {
        return;
    }
    // One URL across runs on a fixed port (docs/player-protocol.md); a
    // storage we cannot write only costs that. Any free port (0) makes a
    // new URL anyway, so nothing is kept.
    let token = match opts.port {
        Some(0) => None,
        _ => match crate::browser::player_options::persistent_token(storage, opts.new_token) {
            Ok(t) => Some(t),
            Err(e) => {
                warn!("browser: cannot keep the page's token ({e}); the URL is new this time");
                None
            }
        },
    };
    for t in targets {
        if let Target::Browser(o) = t {
            **o = PlayerOptions {
                name: BROWSER_TARGET.into(),
                port: opts.port,
                token: token.clone(),
                open: opts.open,
                wait_for_viewer: opts.wait_for_viewer,
                latency_ms,
                audio,
                tunnel: opts.tunnel,
                tunnel_ttl: opts.tunnel_ttl,
            };
        }
    }
}

/// Keeps what worked: with several receivers, one that cannot be resolved
/// or connected is logged and left out, and the session goes on with the
/// others; it fails only when none is left (ARCHITECTURE.md).
fn keep_working<T>(what: &str, results: Vec<(String, Result<T>)>) -> Result<Vec<T>> {
    let total = results.len();
    let mut ok = Vec::new();
    let mut first_err = None;
    for (name, r) in results {
        match r {
            Ok(v) => ok.push(v),
            Err(e) => {
                error!("{name}: {e}");
                first_err.get_or_insert(e);
            }
        }
    }
    match first_err {
        Some(e) if ok.is_empty() => Err(e),
        Some(_) => {
            warn!(
                "{} of {total} receivers {what}; going on without the others",
                ok.len()
            );
            Ok(ok)
        }
        None => Ok(ok),
    }
}

/// Resolves every `--to` in parallel (discovery browses for names), with
/// the reconnect hooks' resolver when there are some.
fn resolve_all(
    queries: &[String],
    rejoin: Option<&Rejoin>,
    events: &Events,
) -> Result<Vec<Target>> {
    let resolve: &(dyn Fn(&str) -> Result<Target> + Sync) = match rejoin {
        Some(r) => &*r.resolve,
        None => &resolve_target,
    };
    // Names are looked up on the network (seconds); `browser` and
    // addresses are not.
    let finds = |q: &str| {
        !q.eq_ignore_ascii_case(BROWSER_TARGET) && {
            let (forced, rest) = parse_target(q);
            address_target(forced, rest).is_none()
        }
    };
    let results = std::thread::scope(|s| {
        let handles: Vec<_> = queries
            .iter()
            .map(|q| {
                if finds(q) {
                    events.progress(Progress::Begin(Step::Find(q.clone())));
                }
                s.spawn(move || resolve(q))
            })
            .collect();
        queries
            .iter()
            .zip(handles)
            .map(|(q, h)| {
                let r = h
                    .join()
                    .unwrap_or_else(|_| Err(Error::process("resolve thread panicked")));
                match &r {
                    Err(e) => events.receiver(q, None, ReceiverState::Failed, Some(e)),
                    Ok(_) if finds(q) => {
                        events.progress(Progress::Done(Step::Find(q.clone()), None))
                    }
                    Ok(_) => {}
                }
                (q.clone(), r)
            })
            .collect()
    });
    keep_working("resolved", results)
}

/// Connects every target in parallel; with `rejoin`, the sinks reconnect
/// when their receiver drops out (`session::rejoin`).
fn connect_all(
    targets: &[Target],
    connect: Connector<'_>,
    opts: &CastOptions,
    mirror: &crate::airplay::MirrorOptions,
    rejoin: Option<&Rejoin>,
    events: &Events,
) -> Result<Vec<Box<dyn Sink>>> {
    let results: Vec<(String, Result<Box<dyn Sink>>)> = std::thread::scope(|s| {
        let handles: Vec<_> = targets
            .iter()
            .map(|t| {
                // The browser's page binds at once (its `player` event
                // says where).
                if !matches!(t, Target::Browser(_)) {
                    events.progress(Progress::Begin(Step::Connect(target_name(t).to_owned())));
                }
                s.spawn(move || {
                    let sink = connect(t, opts, mirror)?;
                    Ok(match rejoin {
                        Some(r) => rejoin::wrap(t, sink, r, opts, mirror),
                        None => sink,
                    })
                })
            })
            .collect();
        targets
            .iter()
            .zip(handles)
            .map(|(t, h)| {
                let r = h
                    .join()
                    .unwrap_or_else(|_| Err(Error::process("connect thread panicked")));
                let name = target_name(t).to_owned();
                match &r {
                    Ok(_) => events.receiver(
                        &name,
                        Some(target_protocol(t)),
                        ReceiverState::Connected,
                        None,
                    ),
                    Err(e) => events.receiver(
                        &name,
                        Some(target_protocol(t)),
                        ReceiverState::Failed,
                        Some(e),
                    ),
                }
                (name, r)
            })
            .collect()
    });
    let sinks = keep_working("connected", results)?;
    events.emit(Event::Connected(ConnectedEvent {
        receivers: sinks.iter().map(|s| s.name().to_owned()).collect(),
    }));
    Ok(sinks)
}

/// The receiver's protocol in events.
fn target_protocol(t: &Target) -> events::Protocol {
    match t {
        Target::Cast { .. } => events::Protocol::Cast,
        Target::AirPlay { .. } => events::Protocol::AirPlay,
        Target::Browser(_) => events::Protocol::Browser,
    }
}

fn stop_all(sinks: Vec<Box<dyn Sink>>) {
    for mut s in sinks {
        if let Err(e) = s.stop() {
            warn!("{}: stop: {e}", s.name());
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EndReason {
    Eof,
    Interrupted,
    ReceiversGone,
}

#[cfg(feature = "ffmpeg")]
type FfProbe = ffmpeg::Probe;
/// Without the `ffmpeg` feature there is no ffmpeg to find.
#[cfg(not(feature = "ffmpeg"))]
enum FfProbe {}

/// ffmpeg, located and probed on first use: passthrough, encoded SLRW and
/// the built-in test pattern never need it.
struct Tools<'a> {
    explicit: Option<&'a Path>,
    found: Option<(std::path::PathBuf, FfProbe)>,
}

impl<'a> Tools<'a> {
    fn new(explicit: Option<&'a Path>) -> Tools<'a> {
        Tools {
            explicit,
            found: None,
        }
    }

    fn get(&mut self) -> Result<(&Path, &FfProbe)> {
        #[cfg(not(feature = "ffmpeg"))]
        return Err(Error::feature("ffmpeg", "this input"));
        #[cfg(feature = "ffmpeg")]
        if self.found.is_none() {
            let bin = ffmpeg::locate(self.explicit)?;
            let probe = ffmpeg::Probe::run(&bin)?;
            self.found = Some((bin, probe));
        }
        match &self.found {
            Some((bin, probe)) => Ok((bin, probe)),
            None => Err(Error::not_found("ffmpeg")),
        }
    }
}

#[cfg(feature = "files")]
/// What a probed file says, in the form `desired` takes.
fn file_input_info(fi: &passthrough::FileInfo) -> InputInfo {
    InputInfo {
        width: Some(fi.video.width).filter(|&w| w > 0),
        height: Some(fi.video.height).filter(|&h| h > 0),
        fps: Some(fi.video.fps).filter(|f| f.num > 0 && f.den > 0),
        has_audio: Some(fi.audio.is_some() || fi.unsupported_audio.is_some()),
        has_video: Some(true),
        duration: fi.duration,
    }
}

/// Where the frames come from, decided once the receivers are known.
enum Route {
    #[cfg(feature = "files")]
    Passthrough(std::path::PathBuf, passthrough::PassPlan),
    Encoded,
    /// Raw SLRW or the test pattern through `media::h264enc`.
    Builtin,
    Ffmpeg,
}

/// Whether raw SLRW input or the test pattern goes through the built-in
/// encoder instead of ffmpeg. The test pattern always does unless an
/// ffmpeg encoder is named (`--encoder x264` etc. selects ffmpeg's
/// `testsrc2`); raw input does when asked (`--encoder builtin`), or with
/// `--encoder auto` when ffmpeg is missing.
fn use_builtin(opts: &PlayOptions, encoded: bool, tools: &mut Tools<'_>) -> Result<bool> {
    let raw = opts.input == InputSpec::Stdin && !encoded;
    let pattern = opts.input == InputSpec::TestPattern;
    let builtin = match opts.encoder {
        _ if encoded => false,
        Encoder::Builtin if raw || pattern => true,
        Encoder::Builtin => {
            return Err(Error::usage(
                "--encoder builtin encodes raw SLRW input (-) and the test pattern; \
                 files, URLs and capture devices need ffmpeg",
            ))
        }
        Encoder::Auto if raw => match tools.get() {
            Ok(_) => false,
            Err(e) => {
                debug!("{e}; encoding the raw input with the built-in H.264 encoder");
                true
            }
        },
        Encoder::Auto if pattern => true,
        _ => false,
    };
    if builtin && !cfg!(feature = "h264") {
        return Err(Error::feature("h264", "the built-in H.264 encoder"));
    }
    if builtin && raw {
        let v = opts
            .raw_video
            .as_ref()
            .ok_or_else(|| Error::usage("raw input (-) needs --raw-video WxH@FPS:PIXFMT"))?;
        if crate::media::convert::PixelFormat::from_name(&v.pix_fmt).is_none() {
            return Err(Error::unsupported(format!(
                "the built-in encoder cannot read {:?} frames (rgba, bgra, rgb0, bgr0, rgb24, \
                 bgr24, nv12, yuv420p) and ffmpeg is {}",
                v.pix_fmt,
                if opts.encoder == Encoder::Builtin {
                    "not used with --encoder builtin"
                } else {
                    "not available"
                }
            )));
        }
    }
    Ok(builtin)
}

/// The game's ends of our stdio (SLRW in, keyframe requests out): the
/// CLI's stdin and stdout, or the machine interface's router.
pub struct GameIo {
    pub stdin: Box<dyn std::io::Read + Send>,
    pub stdout: Box<dyn std::io::Write + Send>,
    /// Whether a share from over the tunnel may reach the receivers
    /// (without `--yes`).
    pub approve: Box<RemoteApprover>,
}

impl GameIo {
    /// No game: an empty input, requests go nowhere.
    pub fn none() -> GameIo {
        GameIo {
            stdin: Box::new(std::io::empty()),
            stdout: Box::new(std::io::sink()),
            approve: Box::new(|_, _| false),
        }
    }
}

fn play(opts: PlayOptions, ctx: &Ctx) -> Result<()> {
    play_io(opts, GameIo::none(), ctx)
}

fn play_io(opts: PlayOptions, io: GameIo, ctx: &Ctx) -> Result<()> {
    let rejoin = Rejoin::system(opts.reconnect, ctx);
    let connect =
        |t: &Target, o: &CastOptions, m: &crate::airplay::MirrorOptions| connect_one(t, o, m, ctx);
    play_rejoin(opts, io, &connect, ctx, Some(&rejoin))
}

/// `play` with the connector and the stop request (Ctrl-C, SIGTERM, `q`)
/// given: the tests use fakes and their own stop flag.
fn play_with(opts: PlayOptions, io: GameIo, connect: Connector<'_>, ctx: &Ctx) -> Result<()> {
    play_rejoin(opts, io, connect, ctx, None)
}

/// `play_with` with the reconnect hooks (`None`: no reconnecting; names
/// are resolved by discovery).
fn play_rejoin(
    opts: PlayOptions,
    io: GameIo,
    connect: Connector<'_>,
    ctx: &Ctx,
    rejoin: Option<&Rejoin>,
) -> Result<()> {
    // Also here for the tests, which do not go through `main`.
    crate::util::timer::raise_resolution();
    let stop = &ctx.stop;
    let mut tools = Tools::new(opts.ffmpeg.as_deref());

    // 1. The input. A missing local file fails before any TV is touched.
    if let InputSpec::Path(p) = &opts.input {
        let looks_like_url = p.to_string_lossy().contains("://");
        if !looks_like_url && !Path::new(p).exists() {
            return Err(
                Error::not_found(format!("{}: no such file", Path::new(p).display()))
                    .with_code("input-not-found"),
            );
        }
    }
    let encoded = opts
        .raw_video
        .as_ref()
        .is_some_and(|v| v.pix_fmt == crate::media::slrw::ENCODED_PIX_FMT);
    if encoded && opts.input != InputSpec::Stdin {
        return Err(Error::usage(
            "--raw-video ...:h264 reads SLRW from stdin (-)",
        ));
    }
    let builtin = use_builtin(&opts, encoded, &mut tools)?;
    #[cfg(feature = "files")]
    let candidate = input::passthrough_candidate(&opts);
    #[cfg(feature = "files")]
    let probed = candidate.as_deref().map(passthrough::probe);
    #[cfg(feature = "files")]
    let file_info = match &probed {
        Some(Ok(fi)) => Some(file_input_info(fi)),
        _ => None,
    };
    #[cfg(not(feature = "files"))]
    let file_info: Option<InputInfo> = None;
    let input = match &opts.input {
        InputSpec::Path(p) => match file_info {
            Some(i) => i,
            None => probe_with_ffmpeg(&mut tools, p),
        },
        InputSpec::TestPattern => InputInfo {
            has_audio: Some(true),
            has_video: Some(true),
            ..InputInfo::default()
        },
        InputSpec::Stdin => InputInfo {
            has_audio: Some(opts.raw_audio.is_some()),
            has_video: Some(true),
            ..InputInfo::default()
        },
        InputSpec::FfmpegArgs(_) => InputInfo::default(),
    };
    if input.has_video == Some(false) {
        return Err(Error::unsupported("the input has no video stream"));
    }
    let audio = !opts.no_audio && input.has_audio != Some(false);
    if !opts.no_audio && !audio {
        info!("the input has no audio; streaming video only");
    }
    let mut d = desired(&opts, &input);

    // 2. Receivers, before ffmpeg. Offers follow what we can send: a file
    // that may pass keeps its bitrate and its AAC; an encoding game's PCM
    // becomes AAC for Cast.
    let mut cast_opts = cast_options(&d, audio);
    #[cfg(feature = "files")]
    let check = passthrough::CheckOptions {
        audio,
        ..Default::default()
    };
    #[cfg(feature = "files")]
    if let Some(Ok(fi)) = &probed {
        if input::encode_forced_by(&opts).is_none() && passthrough::file_ok(fi, check) {
            if let Some(k) = fi.peak_video_kbps.or(fi.video_kbps) {
                cast_opts.max_bitrate_kbps =
                    cast_opts.max_bitrate_kbps.max(k.min(MAX_DEFAULT_KBPS));
            }
            if let Some(a) = fi
                .audio
                .as_ref()
                .filter(|a| audio && a.codec == AudioCodec::AacLc)
            {
                cast_opts.audio_codecs = vec![AudioCodec::AacLc];
                cast_opts.audio_sample_rate = a.sample_rate;
                cast_opts.audio_channels = a.channels;
            }
        }
    }
    let mut targets = resolve_all(&opts.to, rejoin, &ctx.events)?;
    // The built-in test pattern's beep: 44.1 kHz when AirPlay listens.
    let pattern_audio =
        RawAudioSpec::session_pcm(targets.iter().any(|t| matches!(t, Target::AirPlay { .. })));
    let pattern_rate = pattern_audio.sample_rate;
    let game_audio = match &opts.input {
        InputSpec::TestPattern if builtin => Some(&pattern_audio),
        InputSpec::Stdin if encoded || builtin => opts.raw_audio.as_ref(),
        _ => None,
    };
    if audio {
        // In-process audio for Cast is AAC (media::aacenc).
        if let Some(f) = game_audio.and_then(|a| input::encoded_cast_audio(Some(a))) {
            cast_opts.audio_codecs = vec![AudioCodec::AacLc];
            cast_opts.audio_sample_rate = f.sample_rate;
            cast_opts.audio_channels = f.channels;
        }
    }
    let budget = shared_budget(opts.latency_ms, &targets);
    cast_opts.latency_ms = budget.cast_ms;
    configure_browsers(
        &mut targets,
        &opts.browser,
        budget.browser_ms,
        audio,
        &ctx.storage,
    );
    d.latency_ms = budget.session_ms;
    let mirror = crate::airplay::MirrorOptions {
        latency_ms: budget.airplay_ms,
        audio,
        ..Default::default()
    };
    let sinks = connect_all(&targets, connect, &cast_opts, &mirror, rejoin, &ctx.events)?;
    if stop.requested() {
        stop_all(sinks);
        return Ok(());
    }

    // 3. The route, then the input.
    let caps: Vec<&Capabilities> = sinks.iter().map(|s| s.capabilities()).collect();
    let named: Vec<(&str, &Capabilities)> =
        sinks.iter().map(|s| (s.name(), s.capabilities())).collect();
    #[cfg(not(feature = "files"))]
    let route = match () {
        _ if encoded => Route::Encoded,
        _ if builtin => Route::Builtin,
        _ => Route::Ffmpeg,
    };
    #[cfg(feature = "files")]
    let route = match (&candidate, &probed) {
        _ if encoded => Route::Encoded,
        _ if builtin => Route::Builtin,
        (Some(path), Some(probed)) => match input::decide_file(probed, &opts, &named) {
            input::FileDecision::Passthrough { info: fi, plan } => {
                info!(
                    "passthrough: sending {} unchanged ({:?} {}x{}@{}{})",
                    path.display(),
                    fi.video.codec,
                    fi.video.width,
                    fi.video.height,
                    fi.video.fps,
                    match (&fi.audio, plan.audio_families.is_empty()) {
                        (Some(a), false) => format!(", {:?} audio", a.codec),
                        _ => String::new(),
                    }
                );
                Route::Passthrough(path.clone(), plan)
            }
            input::FileDecision::Ffmpeg { why } => {
                info!("{why}");
                Route::Ffmpeg
            }
        },
        _ => Route::Ffmpeg,
    };
    let route_name = match &route {
        #[cfg(feature = "files")]
        Route::Passthrough(..) => events::Route::Passthrough,
        Route::Encoded => events::Route::Encoded,
        Route::Builtin => events::Route::Builtin,
        Route::Ffmpeg => events::Route::Ffmpeg,
    };
    let opened: Result<(Box<dyn Input>, u32)> = (|| match route {
        #[cfg(feature = "files")]
        Route::Passthrough(path, plan) => {
            let realtime = opts.realtime.unwrap_or(true);
            let i = PassthroughInput::open(&path, &plan, realtime, opts.looped, stop.clone())?;
            Ok((Box::new(i) as Box<dyn Input>, latency(&d, &caps)))
        }
        Route::Encoded => {
            if let Some(c) = caps
                .iter()
                .find(|c| !c.video_codecs.contains(&VideoCodec::H264))
            {
                return Err(Error::unsupported(format!(
                    "a receiver does not take H.264 (it offers {:?})",
                    c.video_codecs
                )));
            }
            let raw_audio = opts.raw_audio.as_ref().filter(|_| audio);
            let (families, warnings) = input::encoded_audio_families(raw_audio, &named);
            for w in warnings {
                warn!("{w}");
            }
            let video = opts
                .raw_video
                .clone()
                .ok_or_else(|| Error::usage("--raw-video missing"))?;
            let i = SlrwEncodedInput::open(
                io.stdin,
                EncodedOptions {
                    video,
                    audio: raw_audio.cloned(),
                    audio_families: families,
                    back_channel: Some(io.stdout),
                },
                stop.clone(),
            )?;
            Ok((Box::new(i) as Box<dyn Input>, latency(&d, &caps)))
        }
        #[cfg(not(feature = "h264"))]
        Route::Builtin => Err(Error::feature("h264", "the built-in H.264 encoder")),
        #[cfg(feature = "h264")]
        Route::Builtin => {
            // Audio is planned like the encoded-SLRW path's, below.
            let plan = plan(&d, Encoder::Builtin, &caps, false)?;
            info!(
                "plan: {}x{}@{} {} kbit/s, gop {}, latency {} ms (built-in encoder)",
                plan.video.width,
                plan.video.height,
                plan.video.fps,
                plan.video.bitrate_kbps,
                plan.video.gop,
                plan.latency_ms
            );
            let out = VideoOut {
                size: Size {
                    width: plan.video.width,
                    height: plan.video.height,
                },
                fps: plan.video.fps,
                bitrate_kbps: plan.video.bitrate_kbps,
                gop: plan.video.gop,
            };
            let (families, warnings) =
                input::encoded_audio_families(game_audio.filter(|_| audio), &named);
            for w in warnings {
                warn!("{w}");
            }
            let i = if opts.input == InputSpec::TestPattern {
                BuiltinInput::test_pattern(out, pattern_rate, families, stop.clone())?
            } else {
                let video_in = opts
                    .raw_video
                    .clone()
                    .ok_or_else(|| Error::usage("--raw-video missing"))?;
                BuiltinInput::open_slrw(
                    io.stdin,
                    BuiltinOptions {
                        video_in,
                        video_out: out,
                        audio: opts.raw_audio.clone().filter(|_| audio),
                        audio_families: families,
                        threads: opts.threads.min(u32::MAX as usize) as u32,
                    },
                    stop.clone(),
                )?
            };
            Ok((Box::new(i) as Box<dyn Input>, plan.latency_ms))
        }
        #[cfg(not(feature = "ffmpeg"))]
        Route::Ffmpeg => Err(Error::feature("ffmpeg", "this input")),
        #[cfg(feature = "ffmpeg")]
        Route::Ffmpeg => {
            let plan = plan(&d, opts.encoder, &caps, audio)?;
            info!(
                "plan: {}x{}@{} {} kbit/s, gop {}, audio {}, latency {} ms",
                plan.video.width,
                plan.video.height,
                plan.video.fps,
                plan.video.bitrate_kbps,
                plan.video.gop,
                plan.audio
                    .iter()
                    .map(|a| audio_label(a.codec, a.sample_rate, a.channels))
                    .reduce(|a, b| format!("{a}, {b}"))
                    .unwrap_or_else(|| "none".into()),
                plan.latency_ms
            );
            let (bin, probe) = tools.get()?;
            let (source, raw) = ffmpeg_source(&opts, &input, io.stdin)?;
            let i = FfmpegInput::start(bin, probe, &source, &plan, raw, stop.clone())?;
            Ok((Box::new(i) as Box<dyn Input>, plan.latency_ms))
        }
    })();
    drop(caps);
    drop(named);
    let (input, latency_ms) = match opened {
        Ok(v) => v,
        Err(e) => {
            stop_all(sinks);
            if stop.requested() {
                info!("stopped");
                return Ok(());
            }
            return Err(e);
        }
    };
    match stream(input, route_name, latency_ms, sinks, ctx) {
        Ok(EndReason::Interrupted) => {
            info!("stopped");
            Ok(())
        }
        Ok(_) => Ok(()),
        Err(e) => Err(e),
    }
}

// ---------------------------------------------------------------------------
// Share a browser tab

/// The program's answer to a share from over the tunnel, given its
/// description ("203.0.113.9 (Chrome on macOS) wants to share a window");
/// the second argument says the question is moot. The CLI asks on the
/// terminal.
pub type RemoteApprover = dyn Fn(&str, &dyn Fn() -> bool) -> bool + Send + Sync;

/// `size` at `fps` made small enough (same shape, even sides) that its
/// pixel rate is at most `max` (a Cast receiver's `maxPixelsPerSecond`).
/// The frame rate stays: the encoder lowers the size instead.
fn fit_pixel_rate(size: Size, fps: Ratio, max: Option<u64>) -> Size {
    let Some(max) = max.filter(|&m| m > 0) else {
        return size;
    };
    let rate = size.width as f64 * size.height as f64 * fps.as_f64().max(1.0);
    if rate <= max as f64 {
        return size;
    }
    let k = (max as f64 / rate).sqrt();
    let w = ((size.width as f64 * k).floor() as u32).max(2);
    let h = ((size.height as f64 * k).floor() as u32).max(2);
    // The same shape, even sides.
    fit(size.width, size.height, w, h)
}

/// `--latency` bounds (AirPlay accepts 5–2000 ms, Cast 1–5000 ms; the
/// intersection keeps one budget valid for both).
const MIN_LATENCY_MS: u32 = 5;
const MAX_LATENCY_MS: u32 = 2000;

/// The playout budget each family is set up with (ARCHITECTURE.md).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Budget {
    /// Cast target delay (audio and video).
    cast_ms: u32,
    /// AirPlay leads: `Some(L)` = video and audio lead L; `None` = the
    /// automatic profile ("wireless": video 100 ms, audio 170 ms).
    airplay_ms: Option<u32>,
    /// Browser tabs' playout delay (`--to browser`).
    browser_ms: u32,
    /// The session's own delay, the same rule for `play`, `debug pattern`,
    /// `preview` and `share` (with or without URL): what the plan says
    /// and how long the tail plays out at the end. `--latency`, else the
    /// browsers' when only browsers watch, else [`DEFAULT_LATENCY_MS`].
    session_ms: u32,
}

/// The playout delay of a browser alone (`preview`): nothing between
/// crabplay and the tab but loopback, so it only has to absorb the input's
/// burstiness and decoding.
pub const BROWSER_LATENCY_MS: u32 = 100;

/// One budget for every receiver (PLAN §5.3): `--latency L` is the
/// delay from the shared capture instant to presentation on all of them.
/// Without it, Cast uses [`DEFAULT_LATENCY_MS`] and AirPlay-only sessions
/// keep the automatic profile; a session with both families gives
/// AirPlay [`DEFAULT_LATENCY_MS`] as well, so the screens show a frame at
/// the same time instead of 100 ms apart.
fn shared_budget(user: Option<u32>, targets: &[Target]) -> Budget {
    let cast = targets.iter().any(|t| matches!(t, Target::Cast { .. }));
    let airplay = targets.iter().any(|t| matches!(t, Target::AirPlay { .. }));
    let b = match user {
        Some(l) => {
            let c = l.clamp(MIN_LATENCY_MS, MAX_LATENCY_MS);
            if c != l {
                warn!("--latency {l} ms is out of range; using {c} ms");
            }
            Budget {
                cast_ms: c,
                airplay_ms: Some(c),
                browser_ms: c,
                session_ms: c,
            }
        }
        None if cast && airplay => Budget {
            cast_ms: DEFAULT_LATENCY_MS,
            airplay_ms: Some(DEFAULT_LATENCY_MS),
            browser_ms: DEFAULT_LATENCY_MS,
            session_ms: DEFAULT_LATENCY_MS,
        },
        // Browsers show frames when the TVs do: Cast's delay, or the
        // AirPlay automatic profile's video lead (which is the browser's
        // own default as well).
        None => Budget {
            cast_ms: DEFAULT_LATENCY_MS,
            airplay_ms: None,
            browser_ms: if cast {
                DEFAULT_LATENCY_MS
            } else {
                BROWSER_LATENCY_MS
            },
            session_ms: if !targets.is_empty() && !cast && !airplay {
                BROWSER_LATENCY_MS
            } else {
                DEFAULT_LATENCY_MS
            },
        },
    };
    if targets.len() > 1 {
        let ms = |v: u32| format!("{v} ms");
        let browser = targets.iter().any(|t| matches!(t, Target::Browser(_)));
        let auto = "AirPlay automatic (video 100 ms, audio 170 ms)";
        info!(
            "{} receivers on one timeline; playout budget {}",
            targets.len(),
            match (cast, airplay, b.airplay_ms) {
                (_, true, None) if browser => format!("{auto}, browser {}", ms(b.browser_ms)),
                (_, true, None) => auto.to_owned(),
                (_, true, Some(a)) => ms(a),
                (true, _, _) => ms(b.cast_ms),
                _ => ms(b.browser_ms),
            }
        );
    }
    b
}

/// The playout delay shared by all sinks: `--latency` or the default,
/// raised to every receiver's minimum.
fn latency(d: &Desired, caps: &[&Capabilities]) -> u32 {
    caps.iter()
        .filter_map(|c| c.min_latency_ms)
        .fold(d.latency_ms, u32::max)
}

#[cfg(feature = "ffmpeg")]
/// Raw SLRW for ffmpeg: the bound listeners and the game's stream.
type RawFeed = (rawin::RawInput, Box<dyn std::io::Read + Send>);

#[cfg(feature = "ffmpeg")]
/// The ffmpeg input for `opts`.
fn ffmpeg_source(
    opts: &PlayOptions,
    input: &InputInfo,
    stdin: Box<dyn std::io::Read + Send>,
) -> Result<(Source, Option<RawFeed>)> {
    Ok(match &opts.input {
        InputSpec::Path(p) => (
            Source::Url {
                url: p.clone(),
                realtime: opts
                    .realtime
                    .unwrap_or(input.duration.is_some() || Path::new(p).is_file()),
                looped: opts.looped,
            },
            None,
        ),
        InputSpec::FfmpegArgs(a) => (Source::Args(a.clone()), None),
        InputSpec::TestPattern => (Source::TestPattern { clock: true }, None),
        InputSpec::Stdin => {
            let r = rawin::RawInput::bind(opts.raw_video.as_ref(), opts.raw_audio.as_ref())?;
            let s = r.source();
            (s, Some((r, stdin)))
        }
    })
}

/// Steps 4 and 5: input → fanout, then teardown. Consumes the sinks; they
/// are stopped on every path.
fn stream(
    mut input: Box<dyn Input>,
    route: events::Route,
    latency_ms: u32,
    sinks: Vec<Box<dyn Sink>>,
    ctx: &Ctx,
) -> Result<EndReason> {
    let stop = &ctx.stop;
    let info = input.info().clone();
    let v = &info.video;
    debug!(
        "{}: {:?} {}x{}@{}{}",
        input.describe(),
        v.codec,
        v.width,
        v.height,
        v.fps,
        info.audio
            .iter()
            .map(|(_, a)| format!(
                ", audio {}",
                audio_label(a.codec, a.sample_rate, a.channels)
            ))
            .collect::<String>()
    );
    // On failure the sinks are dropped, which stops them.
    let config = FanoutConfig {
        events: ctx.events.clone(),
        ..FanoutConfig::default()
    };
    let fanout = match Fanout::new(sinks, &info, config) {
        Ok(f) => f,
        Err(e) => {
            let _ = input.finish(false);
            return Err(e);
        }
    };

    // Pull the first frame only once every sink is set up: live inputs
    // (the built-in encoder, games) start their clock with it, so nothing
    // piles up in the queues of sinks still in start().
    let ready = Instant::now();
    if !fanout.wait_started(SINK_START_WAIT, stop) && !stop.requested() {
        warn!("a receiver is slow to start; streaming anyway");
    }
    debug!("sinks started in {} ms", ready.elapsed().as_millis());
    ctx.events
        .emit(Event::Started(started_event(route, &info, latency_ms)));
    let t0 = Instant::now();
    let mut frames = [0u64; 2];
    let mut video_bytes = 0u64;
    let mut input_error = None;
    let mut next_stats = t0 + STATS_INTERVAL;
    let end = loop {
        if stop.requested() {
            break EndReason::Interrupted;
        }
        if ctx.events.active() && Instant::now() >= next_stats {
            next_stats += STATS_INTERVAL;
            ctx.events.emit(Event::Stats(stats_event(
                t0.elapsed(),
                frames,
                video_bytes,
                &fanout.stats(),
            )));
        }
        match input.next_frame() {
            Ok(Some(f)) => {
                frames[(f.track != TrackKind::Video) as usize] += 1;
                if f.track == TrackKind::Video {
                    video_bytes += f.data.len() as u64;
                }
                fanout.push(&f);
                if fanout.keyframe_wanted() {
                    input.request_keyframe();
                }
                if fanout.active() == 0 {
                    debug!("every receiver ended the session");
                    break EndReason::ReceiversGone;
                }
            }
            Ok(None) if stop.requested() => break EndReason::Interrupted,
            Ok(None) => break EndReason::Eof,
            Err(e) if stop.requested() => {
                debug!("input after stop request: {e}");
                break EndReason::Interrupted;
            }
            Err(e) => {
                input_error = Some(e);
                break EndReason::Eof;
            }
        }
    };
    let elapsed = t0.elapsed();
    let clean_eof = end == EndReason::Eof && input_error.is_none();
    if clean_eof {
        // Let the last frames play out before STOP.
        std::thread::sleep(Duration::from_millis(latency_ms as u64 + 100));
    }
    let stats = fanout.stats();
    let ends = fanout.close(end == EndReason::Eof);
    // ffmpeg: on a clean EOF it has exited (its status counts); otherwise
    // it is killed.
    let input_result = input.finish(clean_eof);

    info!(
        "sent {} video and {} audio frames in {:.1} s",
        frames[0],
        frames[1],
        elapsed.as_secs_f64()
    );
    let mut failed = 0;
    for ((name, end), (_, st)) in ends.iter().zip(&stats) {
        let how = match end {
            SinkEnd::Stopped => "stopped".to_owned(),
            SinkEnd::Finished => "ended by the receiver".to_owned(),
            SinkEnd::Failed(e) => {
                failed += 1;
                format!("failed: {e}")
            }
        };
        info!(
            "{name}: {how}; {} frames pushed, {} dropped by the sink, {} on a full queue, \
             {} waiting for a keyframe",
            st.pushed, st.sink_dropped, st.dropped_full, st.dropped_waiting
        );
    }
    ctx.events.emit(Event::End(end_event(
        end,
        input_error.as_ref(),
        &ends,
        &stats,
    )));
    if let Some(e) = input_error {
        return Err(e);
    }
    input_result?;
    if failed > 0 && failed == ends.len() {
        let msg = ends.into_iter().find_map(|(name, e)| match e {
            SinkEnd::Failed(e) => Some(format!("{name}: {e}")),
            _ => None,
        });
        return Err(Error::protocol(
            msg.unwrap_or_else(|| "every receiver failed".into()),
        ));
    }
    Ok(end)
}

/// How often `stats` events go out (`--machine`).
const STATS_INTERVAL: Duration = Duration::from_secs(1);

/// The `started` event.
fn started_event(
    route: events::Route,
    info: &crate::types::StreamInfo,
    latency_ms: u32,
) -> Started {
    let v = &info.video;
    Started {
        route,
        video: VideoStarted {
            codec: match v.codec {
                VideoCodec::H264 => "h264",
                VideoCodec::Hevc => "hevc",
            }
            .to_owned(),
            width: v.width,
            height: v.height,
            fps: v.fps.as_f64(),
        },
        audio: info
            .audio
            .iter()
            .map(|(_, a)| AudioStarted {
                codec: match a.codec {
                    AudioCodec::Alac => "alac",
                    AudioCodec::AacLc => "aac-lc",
                    AudioCodec::AacEld => "aac-eld",
                    AudioCodec::Opus => "opus",
                    AudioCodec::PcmS16le => "pcm-s16le",
                }
                .to_owned(),
                sample_rate: a.sample_rate,
                channels: a.channels,
            })
            .collect(),
        latency_ms,
    }
}

fn receiver_stats(name: &str, st: &crate::media::fanout::SinkStats) -> ReceiverStats {
    ReceiverStats {
        name: name.to_owned(),
        pushed: st.pushed,
        dropped: st.sink_dropped,
        dropped_full: st.dropped_full,
        dropped_waiting: st.dropped_waiting,
    }
}

/// The `stats` event.
fn stats_event(
    elapsed: Duration,
    frames: [u64; 2],
    video_bytes: u64,
    stats: &[(String, crate::media::fanout::SinkStats)],
) -> Stats {
    Stats {
        elapsed_ms: elapsed.as_millis() as u64,
        video_frames: frames[0],
        audio_frames: frames[1],
        receivers: stats.iter().map(|(n, st)| receiver_stats(n, st)).collect(),
        video_bytes,
    }
}

/// The `end` event of a session.
fn end_event(
    end: EndReason,
    input_error: Option<&Error>,
    ends: &[(String, SinkEnd)],
    stats: &[(String, crate::media::fanout::SinkStats)],
) -> EndInfo {
    let reason = match end {
        _ if input_error.is_some() => events::EndReason::Error,
        EndReason::Eof => events::EndReason::Eof,
        EndReason::Interrupted => events::EndReason::Stopped,
        EndReason::ReceiversGone => events::EndReason::ReceiversGone,
    };
    let receivers = ends
        .iter()
        .zip(stats)
        .map(|((name, how), (_, st))| {
            let (end, error) = match how {
                SinkEnd::Stopped => (ReceiverEnd::Stopped, None),
                SinkEnd::Finished => (ReceiverEnd::Ended, None),
                SinkEnd::Failed(e) => (ReceiverEnd::Failed, Some(e.to_string())),
            };
            ReceiverEndInfo {
                stats: receiver_stats(name, st),
                end,
                error,
            }
        })
        .collect();
    EndInfo {
        reason,
        receivers: Some(receivers),
    }
}

mod rejoin;
mod screen;

use rejoin::Rejoin;
