//! A session: connect the receivers, choose the input, push every frame
//! through the fanout, tear down.
//!
//! 1. Probe the input (`ffprobe`): size, frame rate, audio or not, finite
//!    (paced) or live. A missing local file fails before any TV is
//!    touched.
//! 2. Resolve every receiver (discovery for names; addresses skip it) and
//!    connect all of them before the input starts, so their capabilities
//!    are known: with whatever protocol works (`ways`). A receiver that
//!    plays the file by itself needs none of the rest (`files`).
//! 3. Choose the route: H.264 the program encoded itself is sent as it is
//!    (`EncodedInput`); raw frames and the test pattern go through the
//!    built-in encoder (`media::builtin`) when asked or when ffmpeg is
//!    missing; the frames of a screen share go through ffmpeg live
//!    (`media::live`), unless they have sound that ffmpeg captures with
//!    them; ffmpeg reads and encodes everything else
//!    (`FfmpegInput`). ffmpeg is only located when needed.
//! 4. Push every frame through the fanout; while a receiver wants a
//!    keyframe, ask the input for one. A receiver that drops out is
//!    reconnected meanwhile (`rejoin`). While none is left, a file waits, and
//!    then goes on where the last one was lost ([`Place`]).
//! 5. Tear down on EOF (after one playout delay, so the tail plays), on a
//!    stop request, or when every receiver has ended the session. Every
//!    sink's `stop()` runs and the input finishes (ffmpeg is reaped).

use std::cmp::Reverse;
use std::collections::VecDeque;
use std::ffi::OsString;
#[cfg(feature = "ffmpeg")]
use std::fs::File;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::ctx::Ctx;
use crate::error::{Error, Result};
use crate::events::{
    self, AudioStarted, ConnectedEvent, ConnectedReceiver, EndInfo, Event, Picture, Progress,
    ReceiverEnd, ReceiverEndInfo, ReceiverState, ReceiverStats, Started, Stats, Step, VideoStarted,
};
#[cfg(feature = "h264")]
use crate::media::builtin::{BuiltinInput, BuiltinOptions, VideoOut};
use crate::media::fanout::{Fanout, FanoutConfig, SinkEnd, SinkStats};
#[cfg(feature = "ffmpeg")]
use crate::media::ffmpeg::{self, Source};
#[cfg(feature = "ffmpeg")]
use crate::media::input::FfmpegInput;
use crate::media::input::{EncodedInput, EncodedOptions, Input};
#[cfg(feature = "ffmpeg")]
use crate::media::item::{AudioTrack, VideoTrack};
use crate::media::item::{Contents, Item};
#[cfg(feature = "ffmpeg")]
use crate::media::live::{self, LiveEncoder, LiveInput, LiveOptions};
use crate::media::packet::{Nothing, PacketSource, Reused};
use crate::net::receiver::Kind;
use crate::net::target::{self, Target, Wanted};
use crate::opts::{FileOptions, InputSpec, PlayOptions, Size};
use crate::types::{
    AudioInfo, Capabilities, Encoder, Mode, Player, Profile, Protocol, Sink, StreamInfo, TrackKind,
    VideoCodec, Wish, VIDEO_CLOCK_RATE,
};
#[cfg(any(feature = "ffmpeg", feature = "h264"))]
use crate::types::{EncodePlan, VideoPlan};
use crate::util::ratio::Ratio;
use crate::util::stop::Stop;
use crate::util::time::ticks_to_duration;

#[cfg(all(test, feature = "ffmpeg"))]
mod away;
#[cfg(test)]
pub mod contract;
mod files;
mod rejoin;
mod screen;
#[cfg(all(test, feature = "ffmpeg"))]
mod soak;
mod ways;

pub use files::{play_item, Remote};
pub use screen::screen;

use rejoin::{Rejoin, Rejoining};
use ways::{Contact, How};

/// Largest default output (an input larger than this is scaled down).
const DEFAULT_MAX_SIZE: Size = Size {
    width: 1920,
    height: 1080,
};
/// Output size when neither the options nor the input say.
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
#[cfg(feature = "ffmpeg")]
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the session waits for every sink's `start()` before it pulls
/// the input anyway.
const SINK_START_WAIT: Duration = Duration::from_secs(5);
/// What a live encode may take on top of the playout delay, which is meant
/// for the network and the receiver.
const LIVE_ENCODE: Duration = Duration::from_millis(40);
/// How often `Stats` events go out.
const STATS_INTERVAL: Duration = Duration::from_secs(1);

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
    contents: Contents,
}

/// What to ask `ffprobe` for.
#[cfg(feature = "ffmpeg")]
const PROBED: &str = "stream=codec_type,codec_name,profile,level,pix_fmt,width,height,\
     sample_aspect_ratio,avg_frame_rate,sample_rate,channels:stream_disposition=attached_pic:\
     stream_side_data=rotation:format=format_name,duration";

/// Parses `ffprobe -of compact` output (`stream|codec_type=video|width=...`
/// and `format|duration=...` lines).
#[cfg(feature = "ffmpeg")]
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
        let text = |k| get(k).unwrap_or_default().to_owned();
        let number = |k| get(k).and_then(|n| n.parse::<u32>().ok()).unwrap_or(0);
        let contents = &mut info.contents;
        match (section, get("codec_type")) {
            ("stream", Some("video")) => {
                if info.has_video != Some(true) {
                    // Cover art and the like are "video" with no frame rate.
                    info.has_video = Some(true);
                    // As wide as with square pixels.
                    let pixels = get("sample_aspect_ratio")
                        .and_then(|r| r.replace(':', "/").parse::<Ratio>().ok())
                        .filter(|r| r.den > 0 && r.num > 0);
                    let width = f64::from(number("width")) * pixels.map_or(1.0, Ratio::as_f64);
                    info.width = Some(width.round() as u32).filter(|&w| w > 0);
                    info.height = Some(number("height")).filter(|&h| h > 0);
                    info.fps = get("avg_frame_rate")
                        .and_then(|r| r.parse::<Ratio>().ok())
                        .filter(|r| r.den > 0 && r.num > 0 && r.as_f64() <= 240.0);
                }
                // Its key begins with the kind of side data that has it.
                let turned =
                    |&(key, v): &(&str, &str)| key.ends_with(":rotation") && v.parse() != Ok(0.0);
                if get("disposition:attached_pic") != Some("1") {
                    contents.video.get_or_insert_with(|| VideoTrack {
                        codec: text("codec_name"),
                        profile: text("profile"),
                        level: number("level"),
                        pixel_format: text("pix_fmt"),
                        width: number("width"),
                        height: number("height"),
                        rotated: kv.iter().any(turned),
                    });
                }
            }
            ("stream", Some("audio")) => {
                info.has_audio = Some(true);
                contents.audio.get_or_insert_with(|| AudioTrack {
                    codec: text("codec_name"),
                    channels: number("channels").try_into().unwrap_or(u8::MAX),
                    sample_rate: number("sample_rate"),
                });
            }
            ("format", _) => {
                contents.mime = contents.mime_of(&text("format_name")).to_owned();
                contents.duration = get("duration")
                    .and_then(|d| d.parse().ok())
                    .and_then(|d| Duration::try_from_secs_f64(d).ok())
                    .filter(|d| !d.is_zero());
            }
            _ => {}
        }
    }
    info
}

/// What ffprobe says about a file or URL, if there is an ffmpeg.
fn probe_with_ffmpeg(tools: &mut Tools<'_>, url: &OsString, stop: &Stop) -> InputInfo {
    match tools.get() {
        #[cfg(feature = "ffmpeg")]
        Ok((bin, _)) => probe_input(bin, url, stop),
        #[cfg(not(feature = "ffmpeg"))]
        Ok((_, never)) => {
            let _ = (url, stop);
            match *never {}
        }
        Err(e) => {
            debug!("not probing the input: {e}");
            InputInfo::default()
        }
    }
}

/// Runs ffprobe on a file or URL. Any failure means "unknown".
#[cfg(feature = "ffmpeg")]
fn probe_input(ffmpeg: &Path, url: &OsString, stop: &Stop) -> InputInfo {
    let Some(ffprobe) = ffmpeg::locate_sibling(ffmpeg, "ffprobe") else {
        debug!("ffprobe not found; not probing the input");
        return InputInfo::default();
    };
    let mut ffprobe = ffmpeg::command(&ffprobe);
    ffprobe
        .args(["-v", "error", "-show_entries", PROBED])
        .args(["-of", "compact"])
        .arg(url);
    match ffmpeg::output_within(&mut ffprobe, PROBE_TIMEOUT, stop) {
        Ok(out) => {
            let info = parse_ffprobe(&out);
            debug!("ffprobe: {info:?}");
            info
        }
        Err(e) => {
            warn!("ffprobe: {e}; going on without it");
            InputInfo::default()
        }
    }
}

/// What has to be left of a file where it starts. Less is over before anybody
/// sees that it plays, and some receivers do not begin it.
const LEFT: Duration = Duration::from_secs(2);
/// How often a file that waits looks for a receiver.
const LOOK: Duration = Duration::from_millis(20);

/// How long before its time it is read, besides what the sinks want: the computer
/// may be busy for a moment.
const RESERVE: Duration = Duration::from_millis(100);
/// How much of a file waits for its time in each sink's queue: one track may be
/// that far ahead of the other. The file is held back at half of it, which is
/// more than a minute of either one: the picture may stand still for so long.
const FILE_FRAMES: usize = 20 << 10;
const FILE_BYTES: usize = 40 << 20;

/// Where a file of this `length` starts that is wanted from `at` on.
fn start(at: Duration, length: Option<Duration>) -> Duration {
    match length {
        Some(length) if at < length.saturating_sub(LEFT) => at,
        _ => Duration::ZERO,
    }
}

/// Follows how far a file was sent as a picture.
struct Place {
    length: Duration,
    looped: bool,
    /// Where it started, or went on after it had waited, and what the
    /// timestamps say there.
    start: Duration,
    begin: Duration,
    /// Pictures that receivers got, and the position then.
    seen: (u64, Duration),
    /// The last keyframe that a receiver has shown, and those after it: when
    /// each was due, and its timestamp.
    made: VecDeque<(Instant, Duration)>,
    /// No receiver is there.
    waits: bool,
}

impl Place {
    fn new(start: Duration, length: Duration, looped: bool) -> Place {
        Place {
            length,
            looped,
            start,
            begin: Duration::ZERO,
            seen: (0, start),
            made: VecDeque::new(),
            waits: false,
        }
    }

    /// The position of the picture with the timestamp `played`.
    fn of(&self, played: Duration) -> Duration {
        let at = self.start + played.saturating_sub(self.begin);
        match self.looped {
            true => Duration::from_nanos((at.as_nanos() % self.length.as_nanos()) as u64),
            false => at.min(self.length),
        }
    }

    /// The position once the picture `played` was made, and the receivers got
    /// so many `pictures` in all.
    fn after(&mut self, played: Duration, pictures: u64) -> Duration {
        if pictures > self.seen.0 && !self.waits {
            self.seen = (pictures, self.of(played));
        }
        self.seen.1
    }

    /// The keyframe `played` is due `at`; a receiver has shown everything up to
    /// `shown`.
    fn made(&mut self, played: Duration, at: Instant, shown: Option<Instant>) {
        self.made.push_back((at, played));
        while self.made.get(1).is_some_and(|(at, _)| Some(*at) <= shown) {
            self.made.pop_front();
        }
    }

    /// Has the file wait: it goes on from what a receiver has `shown`. It takes
    /// a while to notice that one is gone, and the computer may have slept.
    fn wait(&mut self, shown: Option<Instant>) {
        let last = self.made.iter().rfind(|(at, _)| Some(*at) <= shown);
        let place = last.map_or(self.start, |(_, played)| self.of(*played));
        self.start = place.min(self.length.saturating_sub(LEFT));
        self.seen.1 = self.start;
        self.made.clear();
        self.waits = true;
    }

    /// It goes on; the timestamps do from `begin`.
    fn go_on(&mut self, begin: Duration) {
        self.begin = begin;
        self.waits = false;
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
    /// `None`: what the receivers need.
    latency_ms: Option<u32>,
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
    let known = match (raw, input.width, input.height) {
        (Some(r), _, _) => Some((r.size.width, r.size.height)),
        (None, Some(w), Some(h)) => Some((w, h)),
        _ => None,
    };
    // A size is a box to fit the picture in, keeping its shape.
    let size = match (known, opts.size) {
        (Some((w, h)), max) => {
            let max = max.unwrap_or(DEFAULT_MAX_SIZE);
            fit(w, h, max.width, max.height)
        }
        (None, size) => size.unwrap_or(FALLBACK_SIZE),
    };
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
        latency_ms: opts.latency_ms,
    }
}

/// The sound for `caps`: at the rate of the first receiver that takes any;
/// the sinks of the others resample it.
fn audio_plan(caps: &[&Capabilities]) -> Option<AudioInfo> {
    let rate = caps.iter().find_map(|c| c.audio_rate);
    if rate.is_none() {
        warn!("no receiver takes sound; video only");
    }
    Some(AudioInfo {
        sample_rate: rate?,
        channels: 2,
    })
}

/// "PCM 44100 Hz 2 ch".
fn audio_label(a: &AudioInfo) -> String {
    format!("PCM {} Hz {} ch", a.sample_rate, a.channels)
}

/// The picture to encode: the wanted one within what every receiver takes.
/// In a receiver's fixed mode it gets bars where its shape differs.
fn picture(d: &Desired, caps: &[&Capabilities]) -> Result<(Size, Ratio)> {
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
    let Some(fixed) = caps.iter().find(|c| !c.modes.is_empty()) else {
        return Ok((size, fps));
    };
    let taken = |m: &&Mode| {
        m.width <= max_w
            && m.height <= max_h
            && caps
                .iter()
                .all(|c| c.modes.is_empty() || c.modes.contains(m))
    };
    // Detail comes before motion, and nothing is larger than it has to be.
    let area = |s: Size| u64::from(s.width) * u64::from(s.height);
    let value = |m: &&Mode| {
        let whole = Size {
            width: m.width,
            height: m.height,
        };
        let shown = fit(size.width, size.height, m.width, m.height);
        let motion = m.fps.min(fps.ceil());
        (area(shown), motion, Reverse(area(whole)), Reverse(m.fps))
    };
    let mode = fixed.modes.iter().filter(taken).max_by_key(value);
    let mode = mode.ok_or_else(|| Error::unsupported("the receivers share no picture format"))?;
    let size = Size {
        width: mode.width,
        height: mode.height,
    };
    Ok((size, Ratio::integer(mode.fps)))
}

/// The profile that every receiver decodes.
fn profile(caps: &[&Capabilities]) -> Profile {
    let lowest = caps.iter().map(|c| c.profile).min();
    lowest.unwrap_or(Profile::High)
}

/// The bitrate that no receiver wants exceeded.
fn max_bitrate(caps: &[&Capabilities]) -> Option<u32> {
    let limits = caps.iter().filter_map(|c| c.max_bitrate_kbps);
    limits.filter(|&kbps| kbps > 0).min()
}

/// What a program that encodes by itself has to make.
fn program_picture(d: &Desired, caps: &[&Capabilities]) -> Result<Picture> {
    let (size, fps) = picture(d, caps)?;
    Ok(Picture {
        width: size.width,
        height: size.height,
        fps: fps.ceil(),
        baseline: profile(caps) == Profile::ConstrainedBaseline,
        max_kbps: max_bitrate(caps),
    })
}

/// The encode plan: `d` clamped by every sink's capabilities.
#[cfg(any(feature = "ffmpeg", feature = "h264"))]
fn plan(
    d: &Desired,
    encoder: Encoder,
    caps: &[&Capabilities],
    audio: Option<AudioInfo>,
) -> Result<EncodePlan> {
    if caps.is_empty() {
        return Err(Error::usage("no receivers"));
    }
    let (size, fps) = picture(d, caps)?;
    let bitrate = max_bitrate(caps).map_or(d.bitrate_kbps, |max| max.min(d.bitrate_kbps));
    Ok(EncodePlan {
        video: VideoPlan {
            codec: VideoCodec::H264,
            encoder,
            profile: profile(caps),
            width: size.width,
            height: size.height,
            fps,
            bitrate_kbps: bitrate.max(100),
            // AirPlay receivers want an IDR at least every ~0.5 s.
            gop: fps.ceil().div_ceil(2).max(1),
        },
        audio,
        latency_ms: latency(d, caps),
        held_back: false,
    })
}

/// The playout delay shared by all sinks: the desired one, raised to every
/// receiver's minimum.
fn latency(d: &Desired, caps: &[&Capabilities]) -> u32 {
    caps.iter()
        .filter_map(|c| c.min_latency_ms)
        .fold(d.latency_ms.unwrap_or(0), u32::max)
}

// ---------------------------------------------------------------------------
// Receivers

/// Connects one receiver (the tests substitute fakes).
type Connector<'a> = &'a (dyn Fn(&Target, &Wish) -> Result<Box<dyn Sink>> + Sync);
/// Connects one that plays files by itself.
type PlayerConnector<'a> = &'a (dyn Fn(&Target) -> Result<Box<dyn Player>> + Sync);

/// Keeps what worked: with several receivers, one that cannot be resolved
/// or connected is logged and left out, and the session goes on with the
/// others; it fails only when none is left.
fn keep_working<T>(what: &str, results: Vec<(String, Result<T>)>) -> Result<Vec<T>> {
    let total = results.len();
    let mut ok = Vec::new();
    let mut first_err = None;
    for (name, r) in results {
        match r {
            Ok(v) => ok.push(v),
            Err(e) => {
                error!("{name}: {e}");
                first_err.get_or_insert(match e.device() {
                    Some(_) => e,
                    None => e.with_device(name),
                });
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

/// Whether finding a receiver browses the network (a name, not an address
/// or a device that discovery found).
fn by_name(wanted: &Wanted) -> bool {
    matches!(wanted, Wanted::Name(n) if target::parse_addr(n).is_none())
}

/// Resolves every receiver in parallel (discovery browses for names), to
/// send it `kind`, with this `protocol` if there is one.
fn resolve_all(
    queries: &[Wanted],
    kind: Kind,
    protocol: Option<Protocol>,
    ctx: &Ctx,
) -> Result<Vec<Contact>> {
    let events = &ctx.events;
    let results = std::thread::scope(|s| {
        let handles: Vec<_> = queries
            .iter()
            .map(|q| {
                if by_name(q) {
                    events.progress(Progress::Begin(Step::Find(q.to_string())));
                }
                s.spawn(move || {
                    let place = target::resolve(q)?;
                    Ok(Contact::new(place, kind, protocol, &ctx.storage))
                })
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
                    Err(e) => events.receiver(&q.to_string(), ReceiverState::Failed, Some(e)),
                    Ok(_) if by_name(q) => {
                        events.progress(Progress::Done(Step::Find(q.to_string()), None))
                    }
                    Ok(_) => {}
                }
                (q.to_string(), r)
            })
            .collect()
    });
    keep_working("resolved", results)
}

/// Connects every receiver in parallel, each in the first way that works.
fn connect_all<T: Send>(
    contacts: &[Contact],
    open: &(dyn Fn(&Target, How) -> Result<T> + Sync),
    ctx: &Ctx,
) -> Result<Vec<T>> {
    let events = &ctx.events;
    let results: Vec<(String, Result<T>)> = std::thread::scope(|s| {
        let handles: Vec<_> = contacts
            .iter()
            .map(|c| {
                events.progress(Progress::Begin(Step::Connect(c.label())));
                s.spawn(move || c.connect(open, ctx))
            })
            .collect();
        contacts
            .iter()
            .zip(handles)
            .map(|(c, h)| {
                let r = h
                    .join()
                    .unwrap_or_else(|_| Err(Error::process("connect thread panicked")));
                let name = c.label();
                match &r {
                    Ok(_) => events.receiver(&name, ReceiverState::Connected, None),
                    Err(e) => events.receiver(&name, ReceiverState::Failed, Some(e)),
                }
                (name, r)
            })
            .collect()
    });
    keep_working("connected", results)
}

/// A receiver once it is connected.
enum Opened<'a> {
    Mirrored(Protocol, Box<Rejoining>),
    Playing(files::Loaded<'a>),
}

/// What a session sends, to choose the ways by. Several receivers stay in
/// step, for which their pictures have to come from here.
fn kind(opts: &PlayOptions) -> Kind {
    match opts.input {
        _ if opts.to.len() > 1 => Kind::Screen,
        InputSpec::Path(_) => Kind::Video,
        InputSpec::Audio(_) => Kind::Audio,
        _ => Kind::Screen,
    }
}

/// Whether a film of so many `bytes` is more than the user wants to send.
#[cfg(feature = "ffmpeg")]
fn exceeds(opts: &PlayOptions, film: &InputInfo, bytes: u64) -> bool {
    let size = film.width.zip(film.height).zip(opts.size);
    let fps = film.fps.zip(opts.fps);
    let bitrate = film.contents.duration.zip(opts.bitrate_kbps);
    size.is_some_and(|((w, h), most)| w > most.width || h > most.height)
        || fps.is_some_and(|(fps, most)| fps.as_f64() > most.as_f64() + 0.01)
        || bitrate.is_some_and(|(time, most)| {
            bytes as f64 * 8.0 / 1000.0 > time.as_secs_f64() * f64::from(most)
        })
}

/// The input as a file that a receiver can play by itself; `None` when it is
/// none. Without the sound, or smaller than it is, a film has to be mirrored.
#[cfg(feature = "ffmpeg")]
fn item(opts: &PlayOptions, input: &InputInfo, tools: &mut Tools<'_>) -> Result<Option<Item>> {
    use crate::media::remux::Converter;
    let (InputSpec::Path(path) | InputSpec::Audio(path)) = &opts.input else {
        return Ok(None);
    };
    let file = Path::new(path);
    if opts.no_audio || !file.is_file() {
        return Ok(None);
    }
    // The limits are for pictures.
    let video = matches!(opts.input, InputSpec::Path(_));
    if video && exceeds(opts, input, file.metadata()?.len()) {
        info!("the file is larger than what was asked for: sending a picture of it");
        return Ok(None);
    }
    let title = file.file_stem().unwrap_or_default().to_string_lossy();
    let mut item = Item::new(title, input.contents.clone(), File::open(file)?)?;
    let (bin, probe) = tools.get()?;
    let encoder = ffmpeg::resolve_encoder(opts.encoder, VideoCodec::H264, probe)?;
    item.converter = Some(Converter::new(bin.to_owned(), encoder, file.to_owned()));
    Ok(Some(item))
}

/// What is in a file, only ffmpeg knows.
#[cfg(not(feature = "ffmpeg"))]
fn item(_: &PlayOptions, _: &InputInfo, _: &mut Tools<'_>) -> Result<Option<Item>> {
    Ok(None)
}

fn stop_all(sinks: Vec<Box<dyn Sink>>) {
    for mut s in sinks {
        if let Err(e) = s.stop() {
            warn!("{}: stop: {e}", s.name());
        }
    }
}

// ---------------------------------------------------------------------------
// The session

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

/// ffmpeg, located and probed on first use: the program's own H.264 and
/// the built-in encoder never need it.
struct Tools<'a> {
    #[cfg_attr(not(feature = "ffmpeg"), allow(dead_code))]
    explicit: Option<&'a Path>,
    #[cfg(feature = "ffmpeg")]
    found: Option<(std::path::PathBuf, FfProbe)>,
}

impl<'a> Tools<'a> {
    fn new(explicit: Option<&'a Path>) -> Tools<'a> {
        Tools {
            explicit,
            #[cfg(feature = "ffmpeg")]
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
        #[cfg(feature = "ffmpeg")]
        match &self.found {
            Some((bin, probe)) => Ok((bin, probe)),
            None => Err(Error::not_found("ffmpeg")),
        }
    }
}

/// Where the frames come from, decided once the receivers are known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    /// The program's own H.264, sent as it is.
    Encoded,
    /// Raw frames or the test pattern through `media::h264enc`.
    Builtin,
    Ffmpeg,
}

/// Whether ffmpeg can encode raw frames as they come.
#[cfg(feature = "ffmpeg")]
fn live_encoder(wanted: Encoder, tools: &mut Tools<'_>) -> Result<()> {
    let (_, probe) = tools.get()?;
    if live::available(wanted, probe) {
        Ok(())
    } else {
        Err(Error::unsupported("ffmpeg has no H.264 encoder we know"))
    }
}

#[cfg(not(feature = "ffmpeg"))]
fn live_encoder(_: Encoder, _: &mut Tools<'_>) -> Result<()> {
    Err(Error::feature("ffmpeg", "raw frames through ffmpeg"))
}

/// Whether raw frames or the test pattern go through the built-in encoder
/// instead of ffmpeg: when asked ([`Encoder::Builtin`]), for the test
/// pattern unless an ffmpeg encoder is named, and for raw frames when
/// ffmpeg is missing.
fn use_builtin(opts: &PlayOptions, encoded: bool, tools: &mut Tools<'_>) -> Result<bool> {
    let raw = opts.input == InputSpec::Frames && !encoded;
    let pattern = opts.input == InputSpec::TestPattern;
    let builtin = match opts.encoder {
        _ if encoded => false,
        Encoder::Builtin if raw || pattern => true,
        Encoder::Builtin => {
            return Err(Error::usage(
                "the built-in encoder encodes raw frames and the test pattern; \
                 files, URLs and capture need ffmpeg",
            ))
        }
        _ if raw => match live_encoder(opts.encoder, tools) {
            Ok(()) => false,
            Err(e) => {
                debug!("{e}; encoding the raw frames with the built-in H.264 encoder");
                true
            }
        },
        Encoder::Auto if pattern => true,
        _ => false,
    };
    if builtin && !cfg!(feature = "h264") {
        return Err(Error::feature("h264", "the built-in H.264 encoder"));
    }
    #[cfg(feature = "h264")]
    if builtin && raw {
        let v = opts
            .raw_video
            .as_ref()
            .ok_or_else(|| Error::usage("raw frames need a video format"))?;
        if crate::media::convert::PixelFormat::from_name(&v.pix_fmt).is_none() {
            return Err(Error::unsupported(format!(
                "the built-in encoder cannot read {:?} frames (rgba, bgra, rgb0, bgr0, rgb24, \
                 bgr24, nv12, yuv420p) and ffmpeg is {}",
                v.pix_fmt,
                if opts.encoder == Encoder::Builtin {
                    "not used with the built-in encoder"
                } else {
                    "not available"
                }
            )));
        }
    }
    Ok(builtin)
}

/// The program's frames ([`InputSpec::Frames`]).
pub struct Frames {
    pub source: Box<dyn PacketSource>,
    /// Set while a receiver needs a keyframe.
    pub keyframe: Arc<AtomicBool>,
}

impl Frames {
    /// For the other inputs.
    pub fn none() -> Frames {
        Frames {
            source: Box::new(Nothing),
            keyframe: Arc::default(),
        }
    }
}

/// Runs a session to its end, reconnecting receivers that drop out within
/// `opts.reconnect`.
pub fn play(opts: PlayOptions, frames: Frames, ctx: &Ctx) -> Result<()> {
    play_to(None, opts, frames, ctx)
}

/// [`play`] to these receivers, if they are known already.
fn play_to(
    contacts: Option<Vec<Contact>>,
    opts: PlayOptions,
    frames: Frames,
    ctx: &Ctx,
) -> Result<()> {
    let rejoin = Rejoin::system(opts.reconnect, ctx);
    let connect = |t: &Target, w: &Wish| ways::connect(t, w, ctx);
    let connect_player = |t: &Target| ways::connect_player(t, ctx);
    play_with(
        contacts,
        opts,
        frames,
        &connect,
        &connect_player,
        ctx,
        &rejoin,
    )
}

/// [`play_to`] with the connectors and the reconnect hooks given: the tests
/// use fakes.
fn play_with(
    contacts: Option<Vec<Contact>>,
    opts: PlayOptions,
    frames: Frames,
    connect: Connector<'_>,
    connect_player: PlayerConnector<'_>,
    ctx: &Ctx,
    rejoin: &Rejoin,
) -> Result<()> {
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
        .is_some_and(|v| v.pix_fmt == crate::opts::H264_PIX_FMT);
    if encoded && opts.input != InputSpec::Frames {
        return Err(Error::usage(
            "encoded H.264 comes from the program's frames",
        ));
    }
    let builtin = use_builtin(&opts, encoded, &mut tools)?;
    let input = match &opts.input {
        InputSpec::Path(p) => probe_with_ffmpeg(&mut tools, p, stop),
        // Its picture is made here.
        InputSpec::Audio(p) => InputInfo {
            has_audio: Some(true),
            has_video: Some(true),
            contents: probe_with_ffmpeg(&mut tools, p, stop).contents,
            ..InputInfo::default()
        },
        InputSpec::TestPattern => InputInfo {
            has_audio: Some(true),
            has_video: Some(true),
            ..InputInfo::default()
        },
        InputSpec::Frames => InputInfo {
            has_audio: Some(opts.raw_audio.is_some()),
            has_video: Some(true),
            ..InputInfo::default()
        },
        InputSpec::FfmpegArgs(_) => InputInfo::default(),
    };
    if input.has_video == Some(false) {
        let e = Error::unsupported("the input has no video stream");
        return Err(e.with_code("input-no-video"));
    }
    let audio = !opts.no_audio && input.has_audio != Some(false);
    if !opts.no_audio && !audio {
        info!("the input has no audio; streaming video only");
    }
    let d = desired(&opts, &input);

    // 2. Receivers, before ffmpeg.
    let contacts = match contacts {
        Some(contacts) => Ok(contacts),
        None => resolve_all(&opts.to, kind(&opts), opts.protocol, ctx),
    };
    if stop.requested() {
        return Ok(());
    }
    let mut contacts = contacts?;
    let mut whole = None;
    if contacts.iter().any(Contact::plays) {
        whole = item(&opts, &input, &mut tools).unwrap_or_else(|e| {
            warn!("the receiver cannot play the file by itself: {e}");
            None
        });
    }
    if whole.is_none() {
        contacts.iter_mut().for_each(|c| c.only(How::Mirrors));
    }
    let wish = Wish {
        latency_ms: opts.latency_ms,
        audio,
        explicit_size: opts.size.is_some(),
        again: false,
    };
    if contacts.len() > 1 {
        info!("{} receivers on one timeline", contacts.len());
    }
    let keyframe = frames.keyframe;
    let source = Reused::new(frames.source);
    // Why it goes on in another way: whatever comes of that, it is this which the
    // user has to know.
    let mut refused = None;
    loop {
        let open = |t: &Target, how| match (how, &whole) {
            (How::Plays, Some(item)) => {
                files::load(t, item, opts.start_at, connect_player).map(Opened::Playing)
            }
            // The sink reconnects when its receiver drops out.
            _ => rejoin::wrap(t, connect(t, &wish), rejoin, &wish)
                .map(|sink| Opened::Mirrored(t.protocol, Box::new(sink))),
        };
        let (mut receivers, mut sinks) = (Vec::new(), Vec::new());
        let connected = connect_all(&contacts, &open, ctx).map_err(|e| {
            let Some(first) = refused.take() else {
                return e;
            };
            let name = contacts[0].label();
            ctx.events
                .receiver(&name, ReceiverState::Failed, Some(&first));
            first
        });
        for opened in connected? {
            match opened {
                Opened::Mirrored(protocol, sink) => {
                    receivers.push(ConnectedReceiver {
                        name: sink.name().to_owned(),
                        protocol,
                    });
                    sinks.push(sink);
                }
                Opened::Playing(file) => {
                    let opts = FileOptions {
                        protocol: opts.protocol,
                        reconnect: opts.reconnect,
                        start_at: opts.start_at,
                        looped: opts.looped,
                        remote: opts.remote,
                    };
                    return files::run(file, &opts, ctx);
                }
            }
        }
        let caps: Vec<&Capabilities> = sinks.iter().map(|s| s.capabilities()).collect();
        let picture = program_picture(&d, &caps);
        let connected = ConnectedEvent {
            receivers,
            picture: picture.as_ref().ok().copied(),
        };
        // The ways that are left, and the one that is used.
        let mut others = None;
        if let ([contact], [receiver], [sink]) = (&*contacts, &*connected.receivers, &mut *sinks) {
            let left = contact.after(receiver.protocol);
            if encoded {
                sink.or_else(left, connected.clone());
            } else if left.is_possible() {
                others = Some((left, receiver.protocol));
            }
        }
        let sinks = sinks.into_iter().map(|sink| sink as Box<dyn Sink>);
        let sinks: Vec<_> = sinks.collect();
        if let Err(e) = picture {
            stop_all(sinks);
            return Err(e);
        }
        ctx.events.emit(Event::Connected(connected));
        if stop.requested() {
            stop_all(sinks);
            return Ok(());
        }

        // 3. The route, then the input.
        let route = if encoded {
            Route::Encoded
        } else if builtin {
            Route::Builtin
        } else {
            Route::Ffmpeg
        };
        let place = input.contents.duration.map(|length| {
            let start = start(opts.start_at, Some(length));
            Place::new(start, length, opts.looped)
        });
        let ahead = match place {
            Some(_) => sinks.iter().map(|sink| sink.ahead()).max(),
            None => None,
        };
        let ahead = ahead.unwrap_or_default();
        let frames = Frames {
            source: Box::new(source.next()),
            keyframe: keyframe.clone(),
        };
        let opened = open_input(
            route,
            &opts,
            &d,
            &input,
            audio,
            place.is_some(),
            &sinks,
            frames,
            &mut tools,
            ctx,
        );
        let (input, latency_ms, route) = match opened {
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
        let goes_on = match others {
            Some(_) => ways::another_may_work,
            None => |_: &Error| false,
        };
        let end = stream(input, place, route, latency_ms, ahead, sinks, goes_on, ctx)?;
        match (end, others) {
            // The picture was made for that way: another one may want it otherwise.
            (Err(e), Some((left, protocol))) if !stop.requested() => {
                left.refused(protocol, &e, &ctx.storage);
                contacts = vec![left];
                refused.get_or_insert(e);
            }
            (Ok(EndReason::Interrupted) | Err(_), _) => {
                info!("stopped");
                return Ok(());
            }
            (Ok(_), _) => return Ok(()),
        }
    }
}

/// Opens the input of `route`; returns it with the session's playout
/// delay.
#[allow(clippy::too_many_arguments)]
fn open_input(
    route: Route,
    opts: &PlayOptions,
    d: &Desired,
    input: &InputInfo,
    audio: bool,
    held_back: bool,
    sinks: &[Box<dyn Sink>],
    frames: Frames,
    tools: &mut Tools<'_>,
    ctx: &Ctx,
) -> Result<(Box<dyn Input>, u32, events::Route)> {
    let stop = &ctx.stop;
    let caps: Vec<&Capabilities> = sinks.iter().map(|s| s.capabilities()).collect();
    let sound = if audio { audio_plan(&caps) } else { None };
    let program_sound = || opts.raw_audio.clone().filter(|_| sound.is_some());
    match route {
        Route::Encoded => {
            let mut video = opts
                .raw_video
                .clone()
                .ok_or_else(|| Error::usage("encoded frames need a video format"))?;
            // As the program was told with `Connected`.
            (video.size, video.fps) = picture(d, &caps)?;
            let i = EncodedInput::open(
                frames.source,
                EncodedOptions {
                    video,
                    audio: program_sound(),
                    keyframe: frames.keyframe,
                },
                stop.clone(),
            )?;
            Ok((Box::new(i), latency(d, &caps), events::Route::Encoded))
        }
        #[cfg(not(feature = "h264"))]
        Route::Builtin => Err(Error::feature("h264", "the built-in H.264 encoder")),
        #[cfg(feature = "h264")]
        Route::Builtin => {
            let plan = plan(d, Encoder::Builtin, &caps, None)?;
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
            // Each thread makes a slice.
            let threads = match plan.video.profile {
                Profile::ConstrainedBaseline => 1,
                Profile::High => opts.threads.min(u32::MAX as usize) as u32,
            };
            let i = if opts.input == InputSpec::TestPattern {
                BuiltinInput::test_pattern(out, 44_100, sound.is_some(), threads, stop.clone())?
            } else {
                let video_in = opts
                    .raw_video
                    .clone()
                    .ok_or_else(|| Error::usage("raw frames need a video format"))?;
                BuiltinInput::open(
                    frames.source,
                    BuiltinOptions {
                        video_in,
                        video_out: out,
                        audio: program_sound(),
                        threads,
                    },
                    stop.clone(),
                )?
            };
            Ok((Box::new(i), plan.latency_ms, events::Route::Builtin))
        }
        #[cfg(not(feature = "ffmpeg"))]
        Route::Ffmpeg => {
            let _ = (input, held_back, tools);
            Err(Error::feature("ffmpeg", "this input"))
        }
        #[cfg(feature = "ffmpeg")]
        Route::Ffmpeg => {
            let mut plan = plan(d, opts.encoder, &caps, sound.clone())?;
            info!(
                "plan: {}x{}@{} {} kbit/s, gop {}, audio {}, latency {} ms",
                plan.video.width,
                plan.video.height,
                plan.video.fps,
                plan.video.bitrate_kbps,
                plan.video.gop,
                plan.audio
                    .as_ref()
                    .map(audio_label)
                    .unwrap_or_else(|| "none".into()),
                plan.latency_ms
            );
            let (bin, probe) = tools.get()?;
            if let (InputSpec::Frames, Some(video_in)) = (&opts.input, &opts.raw_video) {
                let live = LiveOptions {
                    ffmpeg: bin.to_owned(),
                    probe: probe.clone(),
                    video_in: video_in.clone(),
                    video_out: plan.video,
                    audio: program_sound(),
                };
                let encoder = match LiveEncoder::start(live, stop.clone()) {
                    Ok(encoder) => encoder,
                    Err(e) if stop.requested() || !cfg!(feature = "h264") => return Err(e),
                    Err(e) => {
                        warn!("{e}; using the slower built-in encoder: 720p at 30 fps");
                        let slower = Desired {
                            size: fit(d.size.width, d.size.height, 1280, 720),
                            fps: ratio_min(d.fps, FALLBACK_FPS),
                            ..*d
                        };
                        return open_input(
                            Route::Builtin,
                            opts,
                            &slower,
                            input,
                            audio,
                            held_back,
                            sinks,
                            frames,
                            tools,
                            ctx,
                        );
                    }
                };
                let i = LiveInput::new(encoder, frames.source, frames.keyframe)?;
                return Ok((Box::new(i), plan.latency_ms, events::Route::Ffmpeg));
            }
            // On Windows, "automatic" is the graphics card also for files.
            if cfg!(windows) && plan.video.encoder == Encoder::Auto {
                let found = ffmpeg::working(bin, probe, &plan, ffmpeg::hardware());
                plan.video.encoder = found.unwrap_or(Encoder::Auto);
            }
            plan.held_back = held_back;
            let source = ffmpeg_source(opts, input)?;
            let i = FfmpegInput::start(bin, probe, &source, &plan, stop.clone())?;
            Ok((Box::new(i), plan.latency_ms, events::Route::Ffmpeg))
        }
    }
}

/// What ffmpeg reads for `opts`.
#[cfg(feature = "ffmpeg")]
fn ffmpeg_source(opts: &PlayOptions, input: &InputInfo) -> Result<Source> {
    let contents = &input.contents;
    let start = start(opts.start_at, contents.duration);
    Ok(match &opts.input {
        InputSpec::Path(p) => Source::Url {
            url: p.clone(),
            realtime: contents.duration.is_some() || Path::new(p).is_file(),
            start,
            looped: opts.looped,
            mpeg: matches!(&*contents.mime, "video/mp2t" | "video/mpeg"),
        },
        InputSpec::Audio(p) => Source::Audio {
            url: p.clone(),
            start,
            looped: opts.looped,
        },
        InputSpec::FfmpegArgs(a) => Source::Args(a.clone()),
        InputSpec::TestPattern => Source::TestPattern { clock: true },
        InputSpec::Frames => return Err(Error::usage("raw frames do not go to this input")),
    })
}

/// Steps 4 and 5: input → fanout, then teardown. Consumes the sinks; they
/// are stopped on every path. The inner error is one that [`goes_on`] in another
/// way.
///
/// [`goes_on`]: FanoutConfig::goes_on
#[allow(clippy::too_many_arguments)]
fn stream(
    mut input: Box<dyn Input>,
    mut place: Option<Place>,
    route: events::Route,
    latency_ms: u32,
    ahead: Duration,
    sinks: Vec<Box<dyn Sink>>,
    goes_on: fn(&Error) -> bool,
    ctx: &Ctx,
) -> Result<Result<EndReason>> {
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
            .map(|a| format!(", audio {}", audio_label(a)))
            .collect::<String>()
    );
    // On failure the sinks are dropped, which stops them.
    let mut config = FanoutConfig {
        events: ctx.events.clone(),
        // At the minimum playout lead, tolerate one frame of scheduling jitter.
        // Losing a delta frame would blank the receiver until the next IDR.
        max_age: Duration::from_millis(u64::from(latency_ms))
            .max(Duration::from_secs_f64(1.0 / v.fps.as_f64().max(1.0))),
        epoch: input.epoch().map(|t| t + LIVE_ENCODE),
        file: place.is_some(),
        goes_on,
        ..FanoutConfig::default()
    };
    if place.is_some() {
        config.max_frames = FILE_FRAMES;
        config.max_bytes = FILE_BYTES;
    }
    let mut fanout = match Fanout::new(sinks, &info, config) {
        Ok(f) => f,
        Err(e) => {
            let _ = input.finish(false);
            return Err(e);
        }
    };

    // The first frame that counts comes once every sink is set up: frames
    // that waited for that would be late from then on.
    let ready = Instant::now();
    if input.runs_ahead() {
        while !fanout.started() && !stop.requested() && ready.elapsed() < SINK_START_WAIT {
            if !matches!(input.next_frame(), Ok(Some(_))) {
                break; // The loop below meets the end or the error again.
            }
        }
    }
    if !fanout.wait_started(SINK_START_WAIT, stop) && !stop.requested() {
        warn!("a receiver is slow to start; streaming anyway");
    }
    debug!("sinks started in {} ms", ready.elapsed().as_millis());
    if !fanout.refused() {
        ctx.events
            .emit(Event::Started(started_event(route, &info, latency_ms)));
    }
    let t0 = Instant::now();
    let mut frames = [0u64; 2];
    let mut video_bytes = 0u64;
    let mut played = Duration::ZERO;
    // When the newest picture and the newest sound are due.
    let mut newest = [t0; 2];
    let newest_sound = usize::from(info.audio.is_some());
    let mut input_error = None;
    let mut next_stats = t0 + STATS_INTERVAL;
    let end = loop {
        if stop.requested() {
            break EndReason::Interrupted;
        }
        if fanout.active() == 0 {
            debug!("every receiver ended the session");
            break EndReason::ReceiversGone;
        }
        let now = Instant::now();
        if ctx.events.active() && now >= next_stats {
            next_stats = now + STATS_INTERVAL;
            let sinks = fanout.stats();
            let pictures = sinks.iter().map(|(_, st)| st.video_sent).sum();
            let played = played.saturating_sub(newest[0].saturating_duration_since(now));
            ctx.events.emit(Event::Stats(stats_event(
                t0.elapsed(),
                frames,
                video_bytes,
                input.quality_lowered(),
                place.as_mut().map(|place| place.after(played, pictures)),
                fanout.shown(),
                &sinks,
            )));
        }
        let next = match &mut place {
            Some(place) if fanout.is_away() => {
                if !place.waits {
                    place.wait(fanout.shown());
                    info!("no receiver is left; the file waits at {:?}", place.start);
                    next_stats = Instant::now();
                }
                std::thread::sleep(LOOK);
                continue;
            }
            Some(place) if place.waits => input.restart(place.start).and_then(|begin| {
                place.go_on(begin);
                fanout.start_over();
                newest = [now; 2];
                input.next_frame()
            }),
            // ffmpeg writes as fast as this takes it. But sound and picture can be
            // far apart when they leave it: neither of them has to wait for the
            // other one.
            Some(_) => {
                let early = |due: &&Instant| **due > now + RESERVE + ahead;
                let tracks = &newest[..=newest_sound];
                let count = tracks.iter().filter(early).count();
                if count == tracks.len() || count > 0 && fanout.is_filled() {
                    std::thread::sleep(LOOK);
                    continue;
                }
                input.next_frame()
            }
            _ => input.next_frame(),
        };
        match next {
            Ok(Some(f)) => {
                let due = fanout.push(&f).unwrap_or_else(Instant::now);
                if f.track == TrackKind::Video {
                    frames[0] += 1;
                    video_bytes += f.data.len() as u64;
                    played = ticks_to_duration(f.pts, VIDEO_CLOCK_RATE);
                    newest[0] = due;
                    if let Some(place) = place.as_mut().filter(|_| f.keyframe) {
                        place.made(played, due, fanout.shown());
                    }
                } else {
                    frames[1] += 1;
                    newest[1] = due;
                }
                input.want_keyframe(fanout.keyframe_wanted());
                input.network_wait(fanout.backlog());
            }
            Ok(None) if stop.requested() => break EndReason::Interrupted,
            Ok(None) if newest.iter().any(|due| *due > Instant::now()) => {
                if let Some(place) = &mut place {
                    // They have got every picture, and it still goes on.
                    place.seen.0 = 0;
                }
                std::thread::sleep(LOOK);
            }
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
    let refused = fanout.refused().then(|| fanout.close(false));
    if let Some((name, SinkEnd::Failed(e))) = refused.into_iter().flatten().next() {
        let _ = input.finish(false);
        return Ok(Err(receiver_failed(name, e)));
    }
    let elapsed = t0.elapsed();
    let clean_eof = end == EndReason::Eof && input_error.is_none();
    if clean_eof {
        // Let the last frames play out before TEARDOWN.
        std::thread::sleep(Duration::from_millis(latency_ms as u64 + 100));
    }
    let ends = fanout.close(clean_eof);
    let stats = fanout.stats();
    // ffmpeg: on a clean EOF it has exited (its status counts); otherwise
    // it is killed.
    let input_result = input.finish(clean_eof);

    info!(
        "made {} video and {} audio frames in {:.1} s",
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
            "{name}: {how}; {} video frames sent, {} dropped; {} frames pushed, {} dropped by \
             the sink, {} on a full queue, {} waiting for a keyframe, {} stale, {} pre-roll audio",
            st.video_sent,
            st.video_dropped,
            st.pushed,
            st.sink_dropped,
            st.dropped_full,
            st.dropped_waiting,
            st.dropped_stale,
            st.audio_preroll
        );
    }
    ctx.events.emit(Event::End(end_event(
        end,
        input_error.as_ref(),
        &ends,
        &stats,
    )));
    // Without a receiver it does not matter how the capture ended.
    if failed == ends.len() {
        let first = ends.into_iter().find_map(|(name, e)| match e {
            SinkEnd::Failed(e) => Some(receiver_failed(name, e)),
            _ => None,
        });
        if let Some(e) = first {
            return Err(e);
        }
    }
    if let Some(e) = input_error {
        return Err(e);
    }
    input_result?;
    Ok(Ok(end))
}

/// Why the session with the receiver `name` ended: `connection-lost` when it
/// went out of reach, else the code of `e`, if it has one.
fn receiver_failed(name: String, e: Error) -> Error {
    let lost = e.code().is_none() && rejoin::is_loss(&e);
    let e = e.with_device(name);
    match lost {
        true => e.with_code("connection-lost"),
        false => e,
    }
}

/// The `Started` event.
fn started_event(route: events::Route, info: &StreamInfo, latency_ms: u32) -> Started {
    let v = &info.video;
    Started {
        route,
        video: VideoStarted {
            codec: match v.codec {
                VideoCodec::H264 => "h264",
            }
            .to_owned(),
            width: v.width,
            height: v.height,
            fps: v.fps.as_f64(),
        },
        audio: info.audio.as_ref().map(|a| AudioStarted {
            codec: "pcm-s16le".to_owned(),
            sample_rate: a.sample_rate,
            channels: a.channels,
        }),
        latency_ms,
    }
}

fn receiver_stats(name: &str, st: &SinkStats) -> ReceiverStats {
    ReceiverStats {
        name: name.to_owned(),
        pushed: st.pushed,
        dropped: st.sink_dropped,
        dropped_full: st.dropped_full,
        dropped_waiting: st.dropped_waiting,
        dropped_stale: st.dropped_stale,
        audio_preroll: st.audio_preroll,
        video_sent: st.video_sent,
        video_bytes_sent: st.video_bytes_sent,
        video_dropped: st.video_dropped,
    }
}

/// The `Stats` event.
fn stats_event(
    elapsed: Duration,
    frames: [u64; 2],
    video_bytes: u64,
    quality_lowered: bool,
    position: Option<Duration>,
    shown: Option<Instant>,
    stats: &[(String, SinkStats)],
) -> Stats {
    Stats {
        elapsed_ms: elapsed.as_millis() as u64,
        video_frames: frames[0],
        audio_frames: frames[1],
        receivers: stats.iter().map(|(n, st)| receiver_stats(n, st)).collect(),
        video_bytes,
        quality_lowered,
        position,
        shown,
    }
}

/// The `End` event of a session.
fn end_event(
    end: EndReason,
    input_error: Option<&Error>,
    ends: &[(String, SinkEnd)],
    stats: &[(String, SinkStats)],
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
    EndInfo { reason, receivers }
}

#[cfg(all(test, any(feature = "ffmpeg", feature = "h264")))]
mod tests {
    use super::*;
    #[cfg(feature = "h264")]
    use crate::media::packet::{self, Packet};

    /// A receiver that takes anything up to 1920x1080 at 60 fps, or only
    /// `modes`.
    fn receiver(modes: &[(u32, u32, u32)]) -> Capabilities {
        Capabilities {
            max_width: 1920,
            max_height: 1080,
            max_fps: Ratio::integer(60),
            modes: modes
                .iter()
                .map(|&(width, height, fps)| Mode { width, height, fps })
                .collect(),
            profile: Profile::High,
            audio_rate: Some(48_000),
            max_bitrate_kbps: None,
            min_latency_ms: None,
        }
    }

    fn wanted(width: u32, height: u32, fps: Ratio) -> Desired {
        Desired {
            size: Size { width, height },
            fps,
            bitrate_kbps: 8000,
            latency_ms: None,
        }
    }

    #[cfg(feature = "ffmpeg")]
    #[test]
    fn what_ffprobe_says() {
        let film = parse_ffprobe(
            "stream|codec_name=h264|profile=High|codec_type=video|width=1280|height=720|\
             pix_fmt=yuv420p|level=31|avg_frame_rate=30000/1001|disposition:attached_pic=0\n\
             stream|codec_name=ac3|profile=unknown|codec_type=audio|sample_rate=48000|channels=6|\
             avg_frame_rate=0/0|disposition:attached_pic=0\n\
             stream|codec_name=aac|profile=LC|codec_type=audio|sample_rate=44100|channels=2|\
             avg_frame_rate=0/0|disposition:attached_pic=0\n\
             format|format_name=matroska,webm|duration=60.021000\n",
        );
        assert_eq!((film.width, film.height), (Some(1280), Some(720)));
        assert_eq!(film.fps, Some(Ratio::new(30_000, 1001)));
        assert_eq!((film.has_video, film.has_audio), (Some(true), Some(true)));
        let Contents {
            mime,
            video: Some(video),
            audio: Some(audio),
            duration,
        } = film.contents
        else {
            panic!("{:?}", film.contents);
        };
        assert_eq!(mime, "video/x-matroska");
        assert_eq!((video.codec, video.level), ("h264".into(), 31));
        assert_eq!((audio.codec, audio.channels), ("ac3".into(), 6));
        assert_eq!(duration, Some(Duration::from_millis(60_021)));

        // Only a smaller picture has to be made here.
        let film = InputInfo {
            contents: Contents {
                duration,
                ..Contents::default()
            },
            ..film
        };
        let exceeds = |size: Option<(u32, u32)>, fps, bitrate_kbps| {
            let opts = PlayOptions {
                size: size.map(|(width, height)| Size { width, height }),
                fps,
                bitrate_kbps,
                ..crate::Options::new().play_options(InputSpec::Path("film.mkv".into()))
            };
            // 4000 kbit/s.
            super::exceeds(&opts, &film, 4000 / 8 * 60_021)
        };
        assert!(!exceeds(None, None, None));
        assert!(!exceeds(
            Some((1280, 720)),
            Some(Ratio::integer(30)),
            Some(4000)
        ));
        assert!(exceeds(Some((640, 480)), None, None));
        assert!(exceeds(None, Some(Ratio::integer(25)), None));
        assert!(exceeds(None, None, Some(3999)));

        // The cover of a song is a picture to show, but no video.
        let song = parse_ffprobe(
            "stream|codec_name=mp3|codec_type=audio|sample_rate=44100|channels=1\n\
             stream|codec_name=png|codec_type=video|width=320|height=240|pix_fmt=rgb24|level=-99|\
             avg_frame_rate=0/0|disposition:attached_pic=1\n\
             format|format_name=mp3|duration=N/A\n",
        );
        assert_eq!((song.has_video, song.width), (Some(true), Some(320)));
        assert_eq!(song.contents.video, None);
        assert_eq!(song.contents.mime, "audio/mpeg");
        assert_eq!(song.contents.duration, None);
    }

    #[cfg(feature = "ffmpeg")]
    #[test]
    fn how_a_film_is_shown() {
        // A DVD in 16:9, and what a phone recorded.
        for (said, width, rotated) in [
            ("width=720|height=576|sample_aspect_ratio=64:45", 1024, false),
            ("width=720|height=576|sample_aspect_ratio=N/A", 720, false),
            (
                "width=720|height=576|sample_aspect_ratio=1:1|side_datum/display_matrix:rotation=-90",
                720,
                true,
            ),
            ("width=720|height=576|side_datum/display_matrix:rotation=0", 720, false),
        ] {
            let film = parse_ffprobe(&format!("stream|codec_type=video|{said}\n"));
            assert_eq!((film.width, film.height), (Some(width), Some(576)));
            let video = film.contents.video.unwrap();
            assert_eq!((video.width, video.rotated), (720, rotated), "{said}");
        }
    }

    #[test]
    fn a_file_starts_where_something_is_left_of_it() {
        let secs = Duration::from_secs;
        for (at, length, expected) in [
            (0, Some(60), 0),
            (57, Some(60), 57),
            (58, Some(60), 0),
            (60, Some(60), 0),
            (u64::MAX, Some(60), 0),
            (1, Some(1), 0),
            // A live stream.
            (10, None, 0),
        ] {
            let got = start(secs(at), length.map(secs));
            assert_eq!(got, secs(expected), "{at} of {length:?}");
        }
    }

    #[test]
    fn a_position_waits_for_receivers_and_starts_over_with_the_file() {
        let secs = Duration::from_secs;
        let place = |looped| Place::new(secs(50), secs(60), looped);
        let mut looped = place(true);
        // Seconds played, pictures that arrived, and the position.
        for (played, pictures, expected) in [
            (1, 0, 50),
            (2, 30, 52),
            // Nobody is there.
            (5, 30, 52),
            (8, 31, 58),
            (12, 60, 2),
            (130, 90, 0),
        ] {
            assert_eq!(looped.after(secs(played), pictures), secs(expected));
        }
        // Lengths are not exact.
        assert_eq!(place(false).after(secs(11), 1), secs(60));
        // It goes on where it was seen, also when that is in the last round,
        // however long ago that was.
        let t0 = Instant::now();
        let at = |n| t0 + secs(n);
        for n in 120..=131 {
            looped.made(secs(n), at(n), Some(at(n - 3)));
        }
        assert_eq!(looped.made.len(), 4);
        looped.wait(Some(at(128)));
        assert_eq!(
            (looped.start, looped.after(secs(131), 95)),
            (secs(58), secs(58))
        );
        looped.go_on(secs(132));
        assert_eq!(looped.after(secs(131), 95), secs(58));
        assert_eq!(looped.after(secs(136), 96), secs(2));
        // It is lost again before it shows anything.
        looped.made(secs(132), at(140), Some(at(128)));
        looped.wait(Some(at(128)));
        assert_eq!(looped.start, secs(58));
        // Something has to be left.
        let mut film = place(false);
        film.made(secs(9), at(9), None);
        film.wait(Some(at(9)));
        assert_eq!(film.start, secs(58));
        film.go_on(secs(10));
        film.made(secs(11), at(11), None);
        film.wait(None);
        assert_eq!(film.start, secs(58));
    }

    #[test]
    fn a_picture_keeps_its_shape_within_the_maximum() {
        let tv = receiver(&[]);
        let ntsc = Ratio::new(30_000, 1001);
        for (want, got) in [((3840, 2160), (1920, 1080)), ((1080, 2400), (486, 1080))] {
            let (size, fps) = picture(&wanted(want.0, want.1, ntsc), &[&tv]).unwrap();
            assert_eq!(((size.width, size.height), fps), (got, ntsc));
        }
    }

    #[test]
    fn fixed_modes_favour_detail_then_motion() {
        const MODES: [(u32, u32, u32); 6] = [
            (640, 480, 60),
            (1280, 720, 30),
            (1280, 720, 60),
            (1024, 768, 60),
            (1920, 1080, 30),
            (1920, 1080, 60),
        ];
        let choose = |modes: &[_], (w, h, fps), others: &[&Capabilities]| {
            let fixed = receiver(modes);
            let caps = [&[&fixed], others].concat();
            let (size, fps) = picture(&wanted(w, h, Ratio::integer(fps)), &caps).ok()?;
            Some((size.width, size.height, fps.ceil()))
        };
        for (want, mode) in [
            ((1920, 1080, 60), (1920, 1080, 60)),
            // Film: nothing slower than wanted, nothing faster than needed.
            ((1920, 1080, 24), (1920, 1080, 30)),
            ((1280, 720, 60), (1280, 720, 60)),
            ((800, 600, 60), (1024, 768, 60)),
            // A phone: as high as it gets, between bars.
            ((1080, 2400, 30), (1920, 1080, 30)),
        ] {
            assert_eq!(choose(&MODES, want, &[]), Some(mode), "{want:?}");
        }
        assert_eq!(
            choose(&MODES[..5], (1920, 1080, 60), &[]),
            Some((1920, 1080, 30))
        );
        // Several receivers: what all of them take.
        let small = Capabilities {
            max_width: 1280,
            max_height: 720,
            max_fps: Ratio::integer(30),
            ..receiver(&[])
        };
        let want = (1920, 1080, 60);
        assert_eq!(choose(&MODES, want, &[&small]), Some((1280, 720, 30)));
        let other = receiver(&MODES[..2]);
        assert_eq!(choose(&MODES, want, &[&other]), Some((1280, 720, 30)));
        assert_eq!(choose(&MODES[2..], want, &[&other]), None);
    }

    #[test]
    fn a_program_is_told_what_to_encode() {
        let d = wanted(1920, 1080, Ratio::integer(60));
        let told = |caps: &[&Capabilities]| program_picture(&d, caps).unwrap();
        let free = Picture {
            width: 1920,
            height: 1080,
            fps: 60,
            baseline: false,
            max_kbps: None,
        };
        let tv = receiver(&[]);
        assert_eq!(told(&[&tv]), free);
        let strict = Capabilities {
            profile: Profile::ConstrainedBaseline,
            max_bitrate_kbps: Some(5_000),
            ..receiver(&[(1280, 720, 30)])
        };
        let limited = Picture {
            width: 1280,
            height: 720,
            fps: 30,
            baseline: true,
            max_kbps: Some(5_000),
        };
        assert_eq!(told(&[&tv, &strict]), limited);
    }

    #[test]
    fn the_slowest_receiver_sets_the_delay() {
        let needs = |min_latency_ms| Capabilities {
            min_latency_ms,
            ..receiver(&[])
        };
        let (fast, slow) = (needs(Some(120)), needs(Some(750)));
        let mut d = wanted(1280, 720, Ratio::integer(30));
        assert_eq!(latency(&d, &[&fast]), 120);
        assert_eq!(latency(&d, &[&fast, &slow, &needs(None)]), 750);
        d.latency_ms = Some(300);
        assert_eq!(latency(&d, &[&fast]), 300);
        assert_eq!(latency(&d, &[&fast, &slow]), 750);
    }

    #[test]
    fn the_simplest_decoder_sets_the_profile() {
        let (tv, simple) = (
            receiver(&[]),
            Capabilities {
                profile: Profile::ConstrainedBaseline,
                audio_rate: None,
                ..receiver(&[])
            },
        );
        let d = wanted(1280, 720, Ratio::integer(30));
        let profile = |caps: &[&Capabilities]| {
            let plan = plan(&d, Encoder::Auto, caps, None).unwrap();
            plan.video.profile
        };
        assert_eq!(profile(&[&tv]), Profile::High);
        assert_eq!(profile(&[&tv, &simple]), Profile::ConstrainedBaseline);
        // And one that takes sound is enough for sound.
        assert_eq!(audio_plan(&[&simple, &tv]).unwrap().sample_rate, 48_000);
        assert_eq!(audio_plan(&[&simple]), None);
    }

    /// What a program sends: 30 pictures a second.
    #[cfg(feature = "h264")]
    struct Program {
        config: Option<Packet>,
        picture: fn(u32) -> Packet,
        count: u32,
    }

    #[cfg(feature = "h264")]
    impl PacketSource for Program {
        fn next_packet(&mut self) -> std::io::Result<Option<Packet>> {
            if let Some(config) = self.config.take() {
                return Ok(Some(config));
            }
            std::thread::sleep(Duration::from_secs(1) / contract::FPS);
            self.count += 1;
            let mut packet = (self.picture)(self.count);
            packet.pts_us = u64::from(self.count) * 1_000_000 / u64::from(contract::FPS);
            Ok(Some(packet))
        }
    }

    /// A TV that lets AirPlay connect, but not send, and has Google Cast.
    #[cfg(feature = "h264")]
    #[test]
    fn another_protocol_gets_the_picture_where_one_does_not() {
        use crate::cast::fake::FakeCast;
        use crate::events::Events;
        use crate::net::receiver::Receiver;
        use crate::session::contract::Screen;
        use crate::types::{EncodedFrame, KeyframeNeed, SinkStatus, VideoInfo, VideoProgress};
        use std::sync::Mutex;

        struct Refusing(Capabilities, Error);
        impl Sink for Refusing {
            fn name(&self) -> &str {
                "TV"
            }
            fn capabilities(&self) -> &Capabilities {
                &self.0
            }
            fn set_clock(&mut self, _: crate::media::clock::SessionClock) {}
            fn start(&mut self, _: &VideoInfo, _: Option<&AudioInfo>) -> Result<()> {
                Err(self.1.clone_lossy())
            }
            fn push(&mut self, _: &EncodedFrame) -> Result<SinkStatus> {
                panic!("it did not start");
            }
            fn keyframe_need(&self) -> KeyframeNeed {
                KeyframeNeed::None
            }
            fn video_progress(&self) -> VideoProgress {
                VideoProgress::default()
            }
            fn stop(&mut self) -> Result<()> {
                Ok(())
            }
        }

        let cast = Arc::new(FakeCast::tv());
        let mut airplay = crate::net::device::tests::lan_devices().remove(0);
        let service = airplay.airplay.as_mut().unwrap();
        (service.txt.features, service.txt.flags) = (Some(1 << 7), None);
        let tv = Receiver {
            airplay: Some(airplay),
            ..cast.receiver()
        };
        let bad_request = || Error::protocol("SETUP: RTSP/1.0 400 Bad Request");
        let closed = || Error::closed("RECORD: closed").with_code("record-closed");
        let size = |width, height| Some(Size { width, height });
        let options = |input| crate::Options::new().play_options(input);
        let raw = |size, pix_fmt: &str| crate::opts::RawVideoSpec {
            size,
            fps: FALLBACK_FPS,
            pix_fmt: pix_fmt.into(),
        };
        let small = Size {
            width: 320,
            height: 200,
        };
        // Google Cast has fixed modes. Only the first and the last picture is as
        // one of them.
        let pattern = |size| PlayOptions {
            size,
            ..options(InputSpec::TestPattern)
        };
        let program = |raw_video| PlayOptions {
            raw_video: Some(raw_video),
            encoder: Encoder::Builtin,
            ..options(InputSpec::Frames)
        };
        let encoded = raw(FALLBACK_SIZE, crate::opts::H264_PIX_FMT);
        let inputs = [
            (pattern(size(1280, 720)), bad_request()),
            (pattern(size(1920, 800)), closed()),
            (program(raw(small, "yuv420p")), bad_request()),
            (program(encoded), closed()),
        ];
        let raw_picture = |_| Packet::new(packet::Kind::Video, 0, vec![99; 320 * 200 * 3 / 2]);
        let encoded_picture = |n: u32| {
            let data = contract::picture(n, n.is_multiple_of(15), 1000).data;
            Packet::new(packet::Kind::H264 { annex_b: false }, 0, data.to_vec())
        };
        let config = packet::Kind::H264Config { annex_b: false };
        // AirPlay is not even tried the next time.
        let both = [&[Protocol::AirPlay, Protocol::Cast][..], &[Protocol::Cast]];
        let rounds = inputs.iter().flat_map(|input| both.map(|b| (input, b)));
        let mut storage = crate::storage::Storage::memory();
        for ((input, refusal), expected) in rounds {
            if expected.len() == 2 {
                storage = crate::storage::Storage::memory();
            }
            let connected = Arc::<Mutex<Vec<Protocol>>>::default();
            let mut ctx = Ctx::new(storage.clone());
            let heard = connected.clone();
            ctx.events = Events::to(move |e| match e {
                Event::Connected(c) => heard.lock().unwrap().push(c.receivers[0].protocol),
                Event::Receiver(r) => assert_ne!(r.state, ReceiverState::Failed, "{r:?}"),
                _ => {}
            });
            let opts = PlayOptions {
                to: vec![Wanted::Device(Box::new(tv.clone()))],
                ..input.clone()
            };
            let encoded = opts
                .raw_video
                .as_ref()
                .is_some_and(|v| v.pix_fmt != "yuv420p");
            let frames = Frames {
                source: Box::new(Program {
                    config: encoded.then(|| Packet::new(config, 0, contract::video().avcc)),
                    picture: if encoded {
                        encoded_picture
                    } else {
                        raw_picture
                    },
                    count: 0,
                }),
                keyframe: Arc::default(),
            };
            let mut rejoin = Rejoin::system(Duration::ZERO, &ctx);
            let (there, refusal) = (cast.clone(), refusal.clone_lossy());
            rejoin.connect = Arc::new(move |t, wish, _| match t.protocol {
                Protocol::Cast => there.connect(wish),
                _ => {
                    let refusal = refusal.clone_lossy();
                    Ok(Box::new(Refusing(receiver(&[]), refusal)))
                }
            });
            let stop = ctx.stop.clone();
            let session = std::thread::spawn(move || {
                let connect = |t: &Target, wish: &Wish| (rejoin.connect)(t, wish, &ctx);
                let no_player = |_: &Target| Err(Error::unsupported("no files"));
                play_with(None, opts, frames, &connect, &no_player, &ctx, &rejoin)
            });
            let since = Instant::now();
            // Pictures of the first round may still arrive in the second.
            while connected.lock().unwrap().len() < expected.len() || cast.pictures().is_empty() {
                assert!(!session.is_finished(), "{:?}", session.join());
                let waited = since.elapsed();
                assert!(waited < Duration::from_secs(20), "no picture: {input:?}");
                std::thread::sleep(Duration::from_millis(10));
            }
            stop.request();
            session.join().unwrap().unwrap();
            assert_eq!(*connected.lock().unwrap(), expected);
        }
    }
}
