//! The ffmpeg subprocess: locating the binary, probing its encoders and
//! filters, building the command line from an [`EncodePlan`] and an input
//! [`Source`], and running it with stdout piped and stderr logged.
//!
//! Sources: ffmpeg documentation (ffmpeg(1), ffmpeg-formats(1) matroska
//! muxer options, ffmpeg-codecs(1) encoder options, ffmpeg-filters(1)) and
//! black-box behaviour of ffmpeg 8.

use std::collections::{BTreeSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::error::{Error, Result};
use crate::log::Level;
use crate::types::{
    AudioInfo, EncodePlan, Encoder, Profile, TrackKind, VideoCodec, VideoPlan, PCM_FRAME,
};
use crate::util::ratio::Ratio;
use crate::util::stop::Stop;

/// Environment variable naming the ffmpeg binary.
pub const FFMPEG_ENV: &str = "CRABPLAY_FFMPEG";

/// The graphics card that VA-API encodes on.
pub const VAAPI_DEVICE: &str = "/dev/dri/renderD128";

/// Finds ffmpeg: an explicit path, then `$CRABPLAY_FFMPEG`, then next to the running program (an app that ships
/// `ffmpeg.exe` beside itself), then `PATH`.
pub fn locate(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        return Ok(p.to_owned());
    }
    if let Some(p) = std::env::var_os(FFMPEG_ENV).filter(|p| !p.is_empty()) {
        return Ok(PathBuf::from(p));
    }
    if let Some(p) = beside_exe("ffmpeg") {
        return Ok(p);
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    find_in_path("ffmpeg", &path).ok_or_else(|| {
        Error::not_found(format!(
            "ffmpeg not found next to the program or in PATH (or set ${FFMPEG_ENV})"
        ))
        .with_code("ffmpeg-missing")
    })
}

/// `name` (with the OS's executable suffix) in the running program's
/// directory, if it is there.
fn beside_exe(name: &str) -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let p = exe
        .parent()?
        .join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    p.is_file().then_some(p)
}

/// Finds `ffprobe` next to a located ffmpeg, else in `PATH`.
pub fn locate_sibling(ffmpeg: &Path, name: &str) -> Option<PathBuf> {
    let exe = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    if let Some(dir) = ffmpeg.parent() {
        let p = dir.join(&exe);
        if p.is_file() {
            return Some(p);
        }
    }
    find_in_path(name, &std::env::var_os("PATH").unwrap_or_default())
}

fn find_in_path(name: &str, path: &OsStr) -> Option<PathBuf> {
    let exe = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    std::env::split_paths(path)
        .map(|dir| dir.join(&exe))
        .find(|p| p.is_file())
}

/// A command for ffmpeg or ffprobe. On Windows these are console programs:
/// started from a windowed one, each would open a console window of its own.
pub fn command(program: &Path) -> Command {
    #[allow(unused_mut)]
    let mut c = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    c
}

/// What `command` prints, if it succeeds within `limit`, and before `stop` is
/// requested.
pub fn output_within(command: &mut Command, limit: Duration, stop: &Stop) -> Result<String> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let read = |pipe: Option<Box<dyn Read + Send>>| {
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
    let deadline = Instant::now() + limit;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        let late = Instant::now() >= deadline;
        let result = match late {
            true => Err(Error::timeout("it did not finish")),
            false => stop.check(),
        };
        if let Err(e) = result {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let out = out.join().unwrap_or_default();
    let err = err.join().unwrap_or_default();
    if status.success() {
        return Ok(out);
    }
    let last = err.lines().last().unwrap_or("").trim();
    Err(Error::process(format!("{status}: {last}")))
}

/// What a given ffmpeg binary can do.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Probe {
    /// `(major, minor)` from `ffmpeg -version`, if it parses (git builds
    /// print a revision instead of a version).
    pub version: Option<(u32, u32)>,
    pub encoders: BTreeSet<String>,
    pub filters: BTreeSet<String>,
}

impl Probe {
    /// Runs `ffmpeg -encoders` and `ffmpeg -filters`.
    pub fn run(ffmpeg: &Path) -> Result<Probe> {
        let run = |what: &str| -> Result<String> {
            let out = command(ffmpeg)
                .args(["-hide_banner", "-nostdin", what])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                .map_err(|e| Error::io(format!("run {}", ffmpeg.display()), e))?;
            if !out.status.success() {
                return Err(Error::process(format!(
                    "{} {what} failed: {}",
                    ffmpeg.display(),
                    out.status
                )));
            }
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        };
        let version = parse_version(&run("-version")?);
        match version {
            Some((major, _)) if major < MIN_MAJOR_VERSION => warn!(
                "ffmpeg {major} is older than {MIN_MAJOR_VERSION}.x; options like -ch_layout may fail"
            ),
            _ => {}
        }
        Ok(Probe {
            version,
            encoders: parse_listing(&run("-encoders")?),
            filters: parse_listing(&run("-filters")?),
        })
    }

    pub fn has_encoder(&self, name: &str) -> bool {
        self.encoders.contains(name)
    }

    pub fn has_filter(&self, name: &str) -> bool {
        self.filters.contains(name)
    }
}

/// The oldest ffmpeg major version we test against (we need `-ch_layout`,
/// new in 5.1).
pub const MIN_MAJOR_VERSION: u32 = 6;

/// `ffmpeg version 8.1 ...` → `(8, 1)`; `n7.0.2` → `(7, 0)`.
pub fn parse_version(text: &str) -> Option<(u32, u32)> {
    let v = text.lines().next()?.strip_prefix("ffmpeg version ")?;
    let v = v.split_whitespace().next()?.trim_start_matches('n');
    let mut parts = v.split(|c: char| !c.is_ascii_digit());
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().and_then(|m| m.parse().ok()).unwrap_or(0);
    Some((major, minor))
}

/// Parses `-encoders` / `-filters` output: after the `------` line, each
/// line is `FLAGS NAME ...`. ffmpeg before 8.1 has no such line between the
/// legend and the filters, which are the lines with a third field `A->V`.
pub fn parse_listing(text: &str) -> BTreeSet<String> {
    let separator = |l: &&str| l.trim_start().starts_with("---");
    let headed = text.lines().any(|l| separator(&l));
    text.lines()
        .skip_while(|l| headed && !separator(l))
        .skip(usize::from(headed))
        .filter_map(|l| {
            let mut fields = l.split_whitespace().skip(1);
            let name = fields.next()?;
            let listed = headed || fields.next().is_some_and(|f| f.contains("->"));
            listed.then(|| name.to_owned())
        })
        .collect()
}

/// The ffmpeg encoder name for an [`Encoder`] choice and codec.
pub fn encoder_name(encoder: Encoder, codec: VideoCodec) -> Option<&'static str> {
    use Encoder::*;
    Some(match (codec, encoder) {
        (_, Auto | Builtin) => return None,
        (VideoCodec::H264, X264) => "libx264",
        (VideoCodec::H264, VideoToolbox) => "h264_videotoolbox",
        (VideoCodec::H264, Nvenc) => "h264_nvenc",
        (VideoCodec::H264, Qsv) => "h264_qsv",
        (VideoCodec::H264, Amf) => "h264_amf",
        (VideoCodec::H264, Vaapi) => "h264_vaapi",
        (VideoCodec::H264, MediaFoundation) => "h264_mf",
    })
}

/// Picks a concrete encoder. `Auto` prefers the software encoder (its
/// output is the most predictable: no B-frames, stable SPS), then the
/// hardware encoders in a fixed order. Hardware encoders can be listed by
/// `-encoders` without a usable device; [`working`] tells.
pub fn resolve_encoder(requested: Encoder, codec: VideoCodec, probe: &Probe) -> Result<Encoder> {
    use Encoder::*;
    let candidates: &[Encoder] = match requested {
        Auto => &[X264, VideoToolbox, Nvenc, Qsv, Amf, MediaFoundation, Vaapi],
        _ => std::slice::from_ref(&requested),
    };
    for &e in candidates {
        if encoder_name(e, codec).is_some_and(|n| probe.has_encoder(n)) {
            return Ok(e);
        }
    }
    Err(Error::unsupported(match requested {
        Auto => format!("ffmpeg has no {codec:?} encoder we know"),
        e => format!(
            "ffmpeg lacks the {} encoder",
            encoder_name(e, codec).unwrap_or("?")
        ),
    }))
}

/// The hardware encoders worth a trial on this system, best first; VA-API,
/// which has devices to choose from, is not one of them.
pub fn hardware() -> &'static [Encoder] {
    if cfg!(windows) {
        // Media Foundation finds whatever encoder a driver brings.
        &[
            Encoder::Nvenc,
            Encoder::Qsv,
            Encoder::Amf,
            Encoder::MediaFoundation,
        ]
    } else if Path::new("/dev/nvidiactl").exists() {
        &[Encoder::Nvenc]
    } else {
        &[]
    }
}

/// The first of `candidates` that encodes a few frames for `plan` here.
pub fn working(
    ffmpeg: &Path,
    probe: &Probe,
    plan: &EncodePlan,
    candidates: &[Encoder],
) -> Option<Encoder> {
    candidates.iter().copied().find(|&encoder| {
        let result = resolve_encoder(encoder, plan.video.codec, probe)
            .and_then(|_| trial(ffmpeg, probe, plan, encoder));
        match &result {
            Ok(()) => debug!("{encoder:?} works here"),
            Err(e) => debug!("{encoder:?} does not work here: {e}"),
        }
        result.is_ok()
    })
}

fn trial(ffmpeg: &Path, probe: &Probe, plan: &EncodePlan, encoder: Encoder) -> Result<()> {
    /// Longer than a driver takes to load.
    const TIMEOUT: Duration = Duration::from_secs(5);
    let video = VideoPlan {
        encoder,
        ..plan.video.clone()
    };
    let black = format!(
        "color=black:s={}x{}:r={}",
        video.width, video.height, video.fps
    );
    let black = ["-f", "lavfi", "-t", "0.1", "-i", &black];
    let plan = EncodePlan {
        video,
        audio: None,
        ..plan.clone()
    };
    let source = Source::Args(black.map(OsString::from).into());
    let args = build(&source, &plan, probe, "error")?.args;
    let mut process = Process::spawn_logging(ffmpeg, &args, Level::Debug)?;
    let stdout = process.take_stdout();
    let (tx, ended) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(stdout.map(|mut out| std::io::copy(&mut out, &mut std::io::sink())));
    });
    match ended.recv_timeout(TIMEOUT) {
        Ok(_) => process.wait().map(drop),
        // Dropping the process kills it.
        Err(_) => Err(Error::timeout("it hangs")),
    }
}

/// What makes a hardware encoder fast and keep no frame back.
pub fn hardware_options(encoder: Encoder) -> &'static [&'static str] {
    match encoder {
        Encoder::VideoToolbox => &["-realtime", "1", "-prio_speed", "1"],
        Encoder::Nvenc => &[
            "-preset",
            "p1",
            "-tune",
            "ull",
            "-zerolatency",
            "1",
            "-rc",
            "cbr",
            "-delay",
            "0",
            "-forced-idr",
            "1",
        ],
        Encoder::Qsv => &[
            "-preset",
            "veryfast",
            "-look_ahead",
            "0",
            "-async_depth",
            "1",
            "-forced_idr",
            "1",
        ],
        Encoder::Amf => &[
            "-usage",
            "ultralowlatency",
            "-quality",
            "speed",
            "-rc",
            "cbr",
        ],
        // Without `-hw_encoding` it takes Microsoft's software encoder.
        Encoder::MediaFoundation => &[
            "-hw_encoding",
            "1",
            "-rate_control",
            "cbr",
            "-scenario",
            "display_remoting",
            "-flags",
            "+low_delay",
        ],
        Encoder::Vaapi | Encoder::X264 | Encoder::Auto | Encoder::Builtin => &[],
    }
}

/// What keeps `encoder` within `profile`.
pub fn profile_options(encoder: Encoder, profile: Profile) -> &'static [&'static str] {
    match (profile, encoder) {
        (Profile::High, Encoder::X264 | Encoder::VideoToolbox) => &["-profile:v", "high"],
        // What they make by themselves is no more than that.
        (Profile::High, _) => &[],
        (Profile::ConstrainedBaseline, Encoder::Vaapi | Encoder::Amf) => {
            &["-profile:v", "constrained_baseline"]
        }
        // Such receivers need not decode pictures in more than one slice.
        // x264 has its threads work on one each, else on pictures of their
        // own: then its output is as many pictures late as it has threads
        // but one, and `-threads` has to say how many.
        (Profile::ConstrainedBaseline, Encoder::X264) => {
            &["-profile:v", "baseline", "-x264-params", "sliced-threads=0"]
        }
        // It makes Baseline by itself and has no option for the profile.
        (Profile::ConstrainedBaseline, Encoder::MediaFoundation) => &[],
        (Profile::ConstrainedBaseline, _) => &["-profile:v", "baseline"],
    }
}

/// Where ffmpeg reads from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// A file or URL. `realtime` adds `-re`; `looped` adds `-stream_loop -1`
    /// (but see [`Source::afterwards`]).
    Url {
        url: OsString,
        realtime: bool,
        start: Duration,
        looped: bool,
        /// An MPEG stream, whose clock does not begin at 0.
        mpeg: bool,
    },
    /// A paced audio source accompanied by a generated picture.
    Audio {
        url: OsString,
        start: Duration,
        looped: bool,
    },
    /// User-given input arguments (they include `-i`). The first input's
    /// first video stream is used, and the first audio stream of the
    /// first input, or of the last one when there are several (a screen
    /// and a sound device: `-f x11grab -i :0 -f pulse -i default`).
    Args(Vec<OsString>),
    /// `testsrc2` plus a beeping sine; `clock` burns in the wallclock with
    /// `drawtext` when ffmpeg has it.
    TestPattern { clock: bool },
}

impl Source {
    /// What follows on this source, which is looped but starts part-way. The
    /// two have to be apart: when ffmpeg loops one that starts part-way, its
    /// times go back.
    pub fn afterwards(&self) -> Option<Source> {
        match self {
            Source::Url { start, looped, .. } | Source::Audio { start, looped, .. }
                if *looped && !start.is_zero() =>
            {
                Some(self.from(Duration::ZERO))
            }
            _ => None,
        }
    }

    /// The same file from this place on. What is no file goes on.
    pub fn from(&self, at: Duration) -> Source {
        let mut source = self.clone();
        if let Source::Url { start, .. } | Source::Audio { start, .. } = &mut source {
            *start = at;
        }
        source
    }
}

/// A built command line and how its Matroska tracks map to our tracks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    pub args: Vec<OsString>,
    /// `tracks[i]` describes Matroska track number `i + 1`.
    pub tracks: Vec<TrackKind>,
    /// The encoder chosen for `Auto`.
    pub encoder: Encoder,
}

/// A command line under construction.
#[derive(Default)]
pub struct ArgList(pub Vec<OsString>);

impl ArgList {
    pub fn push(&mut self, a: impl AsRef<OsStr>) -> &mut Self {
        self.0.push(a.as_ref().to_owned());
        self
    }
    pub fn extend<I: IntoIterator<Item = S>, S: AsRef<OsStr>>(&mut self, it: I) -> &mut Self {
        for a in it {
            self.push(a);
        }
        self
    }
}

/// Where the inputs' streams land (`-map` specifiers).
struct InputMaps {
    video: String,
    audio: Option<String>,
    /// The input's constant frame rate, when we know it.
    video_fps: Option<Ratio>,
}

/// Input options for low decoder delay (apply to the next `-i`). Newer versions
/// decode FLAC and ALAC with a thread for each CPU, and nothing comes until each
/// has a frame. Not `-fflags +nobuffer`: it makes ffmpeg drop the packets it read
/// while probing (half the frames of a short file in tests).
const LOW_DELAY_INPUT: [&str; 2] = ["-flags", "low_delay"];
/// `-re` for the next input, unless it is held back anyway: then ffmpeg reads
/// until nobody takes what it writes. A picture that is shown for long is only
/// written once the next one was read, which has to be long before that is due.
///
/// Without the initial burst, by default 0.5 s since ffmpeg 6.1, which overruns
/// the in-flight windows of the sinks. ffmpeg 8 treats `0` as "default".
fn push_realtime(a: &mut ArgList, probe: &Probe, held_back: bool) {
    if held_back {
        return;
    }
    a.push("-re");
    // Unknown versions are git builds, i.e. new.
    if probe.version.is_none_or(|v| v >= (6, 1)) {
        a.extend(["-readrate_initial_burst", "0.001"]);
    }
}

/// Where the next input starts, or whether it starts over at its end.
fn push_span(a: &mut ArgList, start: Duration, looped: bool) {
    if !start.is_zero() {
        a.push("-ss").push(format!("{:.3}", start.as_secs_f64()));
    } else if looped {
        a.extend(["-stream_loop", "-1"]);
    }
}

fn push_inputs(
    a: &mut ArgList,
    source: &Source,
    plan: &EncodePlan,
    probe: &Probe,
) -> Result<InputMaps> {
    match source {
        Source::Url {
            url,
            realtime,
            start,
            looped,
            mpeg,
        } => {
            // A paced local file with audio is opened twice, once per
            // stream: `-re` paces each input as a whole, and with files
            // whose audio is interleaved far from the video (QuickTime
            // screen recordings put audio ~1 s behind in multi-second
            // chunks) the reader stalls on one stream while it is ahead
            // on the other; ffmpeg then lags and never catches up (about
            // 0.88x real time). Separate inputs pace independently.
            // But ffmpeg 6.1 forgets where the clock of an MPEG stream began
            // when it starts part-way and only one of its streams is read:
            // the picture would come that much later than the sound.
            let split = *realtime
                && plan.audio.is_some()
                && std::path::Path::new(url).is_file()
                && !(*mpeg && !start.is_zero());
            for _ in 0..if split { 2 } else { 1 } {
                if *realtime {
                    push_realtime(a, probe, plan.held_back);
                }
                push_span(a, *start, *looped);
                a.extend(LOW_DELAY_INPUT).push("-i").push(url);
            }
            Ok(InputMaps {
                video: "0:v:0".into(),
                audio: Some(if split { "1:a:0?" } else { "0:a:0?" }.into()),
                video_fps: None,
            })
        }
        Source::Audio { url, start, looped } => {
            if plan.audio.is_none() {
                return Err(Error::unsupported("the receiver does not accept audio"));
            }
            let mut card = String::from("color=c=0x14181f:s=1280x720:r=30");
            if probe.has_filter("drawtext") {
                let title = if url.to_string_lossy().contains("://") {
                    "Audio".into()
                } else {
                    std::path::Path::new(url)
                        .file_stem()
                        .unwrap_or_default()
                        .to_string_lossy()
                };
                let safe: String = title
                    .chars()
                    .filter(|c| c.is_alphanumeric() || " ._-".contains(*c))
                    .take(60)
                    .collect();
                card.push_str(&format!(
                    ",drawtext=text='{safe}':fontsize=56:fontcolor=white:x=(w-tw)/2:y=(h-th)/2"
                ));
            }
            push_realtime(a, probe, plan.held_back);
            a.extend(["-f", "lavfi", "-i"]).push(card);
            push_realtime(a, probe, plan.held_back);
            push_span(a, *start, *looped);
            a.extend(LOW_DELAY_INPUT).push("-i").push(url);
            Ok(InputMaps {
                video: "0:v:0".into(),
                audio: Some("1:a:0".into()),
                video_fps: Some(Ratio::integer(30)),
            })
        }
        Source::Args(args) => {
            if !args.iter().any(|x| x == "-i") {
                return Err(Error::usage("ffmpeg input arguments must contain -i"));
            }
            a.extend(LOW_DELAY_INPUT).extend(args);
            let inputs = args.iter().filter(|x| *x == "-i").count();
            Ok(InputMaps {
                video: "0:v:0".into(),
                audio: Some(format!("{}:a:0?", inputs.saturating_sub(1))),
                video_fps: None,
            })
        }
        Source::TestPattern { clock } => {
            let v = &plan.video;
            let (w, h, fps) = (v.width, v.height, v.fps);
            let mut video = format!("testsrc2=size={w}x{h}:rate={fps}");
            if *clock {
                if probe.has_filter("drawtext") {
                    // Wallclock, media time and frame number.
                    video.push_str(
                        ",drawtext=text='%{localtime\\:%X} %{pts\\:hms} #%{n}'\
                         :x=20:y=20:fontsize=48:fontcolor=white:box=1:boxcolor=black",
                    );
                } else {
                    debug!("ffmpeg lacks the drawtext filter; test pattern without wallclock");
                }
            }
            push_realtime(a, probe, plan.held_back);
            a.extend(["-f", "lavfi", "-i"]).push(video);
            // A 1 kHz beep at every full second (beep_factor: louder beep).
            push_realtime(a, probe, plan.held_back);
            a.extend([
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=1000:beep_factor=4:sample_rate=48000",
            ]);
            Ok(InputMaps {
                video: "0:v:0".into(),
                audio: Some("1:a:0".into()),
                video_fps: None,
            })
        }
    }
}

/// ffmpeg channel layout names for interleaved raw audio.
fn layout_name(channels: u8) -> String {
    match channels {
        1 => "mono".into(),
        2 => "stereo".into(),
        6 => "5.1".into(),
        8 => "7.1".into(),
        n => format!("{n}c"),
    }
}

/// How much larger a picture becomes that is scaled to fit into `w`x`h`.
pub fn scale_factor(w: u32, h: u32) -> String {
    format!("min({w}/(iw*sar),{h}/ih)")
}

/// The filter that scales a picture by `factor`, and gives it square pixels
/// (`sar` is the width of one by its height): receivers take them to be so.
pub fn scale_by(factor: &str) -> String {
    let even = |size| format!("'2*round({size}*{factor}/2)'");
    format!("scale={}:{},setsar=1", even("iw*sar"), even("ih"))
}

/// The `-vf` chain: letterbox into the target size, fixed fps. `fps` is
/// `None` when the input already runs at the plan's rate: the fps filter
/// holds one frame back to decide, which costs a frame of latency.
fn video_filter(w: u32, h: u32, fps: Option<Ratio>, encoder: Encoder) -> String {
    let scale = scale_by(&scale_factor(w, h));
    let mut f = format!("{scale},pad={w}:{h}:(ow-iw)/2:(oh-ih)/2");
    if let Some(fps) = fps {
        f.push_str(&format!(",fps={fps}"));
    }
    f.push(',');
    f.push_str(format_filter(encoder));
    f
}

/// The last filters: the pictures as `encoder` takes them.
pub fn format_filter(encoder: Encoder) -> &'static str {
    match encoder {
        Encoder::Vaapi => "format=nv12,hwupload",
        Encoder::X264 => "format=yuv420p",
        _ => "format=nv12",
    }
}

fn push_video(
    a: &mut ArgList,
    plan: &EncodePlan,
    encoder: Encoder,
    maps: &InputMaps,
) -> Result<()> {
    let v = &plan.video;
    if v.width == 0 || v.height == 0 || v.fps.num == 0 || v.fps.den == 0 || v.bitrate_kbps == 0 {
        return Err(Error::usage("video plan needs size, fps and bitrate"));
    }
    let name =
        encoder_name(encoder, v.codec).ok_or_else(|| Error::usage("encoder not resolved"))?;
    let gop = v.gop.max(1).to_string();
    let kbps = v.bitrate_kbps;
    // VBV buffer of about two frames keeps per-frame sizes even.
    let bufsize = ((kbps as u64 * 2 * v.fps.den as u64) / v.fps.num as u64).max(1);
    a.extend(["-map", &maps.video, "-c:v", name])
        .push("-vf")
        .push(video_filter(
            v.width,
            v.height,
            (maps.video_fps != Some(v.fps)).then_some(v.fps),
            encoder,
        ))
        .extend(["-bf", "0", "-g"])
        .push(&gop)
        .push("-b:v")
        .push(format!("{kbps}k"))
        .push("-maxrate")
        .push(format!("{kbps}k"))
        .push("-bufsize")
        .push(format!("{bufsize}k"));
    match encoder {
        Encoder::X264 => {
            a.extend(["-preset", "veryfast", "-tune", "zerolatency"])
                .extend(["-keyint_min", &gop, "-sc_threshold", "0"]);
        }
        Encoder::Vaapi => {
            a.extend(["-rc_mode", "CBR"]);
        }
        Encoder::Auto | Encoder::Builtin => return Err(Error::usage("encoder not resolved")),
        _ => {
            a.extend(hardware_options(encoder));
        }
    }
    a.extend(profile_options(encoder, v.profile));
    if (encoder, v.profile) == (Encoder::X264, Profile::ConstrainedBaseline) {
        // Fast enough for 1080p at 60 fps, for one picture of delay.
        a.extend(["-threads", "2"]);
    }
    Ok(())
}

/// The audio output: s16le PCM cut into the session's frames.
fn push_audio(a: &mut ArgList, p: &AudioInfo, map: &str) -> Result<()> {
    if p.sample_rate == 0 || p.channels == 0 {
        return Err(Error::usage("audio plan needs sample rate and channels"));
    }
    // PCM has no frame size of its own; cut fixed-size packets. Resample
    // first: `-ar`/`-ac` conversions run after this filter.
    a.extend(["-map", map])
        .extend(["-ar:a:0", &p.sample_rate.to_string()])
        .extend(["-ac:a:0", &p.channels.to_string()])
        .extend(["-c:a:0", "pcm_s16le", "-filter:a:0"])
        .push(format!(
            "aresample={rate},aformat=sample_fmts=s16:sample_rates={rate}:channel_layouts={layout},\
             asetnsamples=n={PCM_FRAME}:p=0",
            rate = p.sample_rate,
            layout = layout_name(p.channels),
        ));
    Ok(())
}

/// Builds the full ffmpeg command line (without the program name) that
/// encodes `source` per `plan`.
pub fn build(
    source: &Source,
    plan: &EncodePlan,
    probe: &Probe,
    loglevel: &str,
) -> Result<Invocation> {
    let mut a = ArgList::default();
    a.extend([
        "-hide_banner",
        "-nostdin",
        "-nostats",
        "-loglevel",
        loglevel,
    ]);
    let encoder = resolve_encoder(plan.video.encoder, plan.video.codec, probe)?;
    if encoder == Encoder::Vaapi {
        a.extend(["-vaapi_device", VAAPI_DEVICE]);
    }
    let maps = push_inputs(&mut a, source, plan, probe)?;
    push_video(&mut a, plan, encoder, &maps)?;
    let mut tracks = vec![TrackKind::Video];
    match (&plan.audio, &maps.audio) {
        (Some(ap), Some(map)) => {
            push_audio(&mut a, ap, map)?;
            tracks.push(TrackKind::Audio);
        }
        (Some(_), None) => warn!("input has no audio; encoding video only"),
        (None, _) => {}
    }
    if matches!(source, Source::Audio { .. }) {
        // By default some versions keep back 10 s for that.
        a.extend(["-shortest", "-shortest_buf_duration", "0.1"]);
    }
    // Use the smallest nonzero interleave limit. Zero makes ffmpeg wait
    // for a packet on every track, which batches audio behind sparse video.
    a.extend([
        "-max_interleave_delta",
        "1",
        "-muxdelay",
        "0",
        "-muxpreload",
        "0",
    ])
    .extend(["-f", "matroska", "-live", "1", "-cluster_time_limit", "0"])
    .extend(["-flush_packets", "1", "pipe:1"]);
    Ok(Invocation {
        args: a.0,
        tracks,
        encoder,
    })
}

/// How many stderr lines to keep for error messages.
const STDERR_TAIL: usize = 20;

/// A running ffmpeg. Killed and reaped on drop.
pub struct Process {
    child: Child,
    stdout: Option<ChildStdout>,
    pump: Option<JoinHandle<()>>,
    tail: Arc<Mutex<VecDeque<String>>>,
    program: String,
}

impl Process {
    /// Starts `ffmpeg args...` with stdout piped and stderr pumped into the
    /// logger (each line at warn level; ffmpeg runs at `-loglevel warning`).
    #[cfg(test)]
    pub fn spawn(ffmpeg: &Path, args: &[OsString]) -> Result<Process> {
        Process::spawn_logging(ffmpeg, args, Level::Warn)
    }

    /// Like [`Process::spawn`], logging stderr lines at `level` (use
    /// `Debug` with `-loglevel info`).
    pub fn spawn_logging(ffmpeg: &Path, args: &[OsString], level: Level) -> Result<Process> {
        Ok(Process::start(ffmpeg, args, level, Stdio::null())?.0)
    }

    /// Like [`Process::spawn_logging`], with a pipe to its stdin.
    pub fn spawn_fed(
        ffmpeg: &Path,
        args: &[OsString],
        level: Level,
    ) -> Result<(Process, ChildStdin)> {
        let (process, stdin) = Process::start(ffmpeg, args, level, Stdio::piped())?;
        let stdin = stdin.ok_or_else(|| Error::process("ffmpeg stdin not piped"))?;
        Ok((process, stdin))
    }

    fn start(
        ffmpeg: &Path,
        args: &[OsString],
        level: Level,
        stdin: Stdio,
    ) -> Result<(Process, Option<ChildStdin>)> {
        debug!(
            "spawn {} {}",
            ffmpeg.display(),
            args.iter()
                .map(|a| shell_quote(&a.to_string_lossy()))
                .collect::<Vec<_>>()
                .join(" ")
        );
        let mut child = command(ffmpeg)
            .args(args)
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| Error::io(format!("start {}", ffmpeg.display()), e))?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let tail = Arc::new(Mutex::new(VecDeque::new()));
        let pump = match stderr {
            Some(stderr) => {
                let tail = tail.clone();
                let spawned = std::thread::Builder::new()
                    .name("ffmpeg-stderr".into())
                    .spawn(move || pump_stderr(stderr, &tail, level));
                match spawned {
                    Ok(h) => Some(h),
                    Err(e) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(Error::io("spawn ffmpeg stderr thread", e));
                    }
                }
            }
            None => None,
        };
        let process = Process {
            child,
            stdout,
            pump,
            tail,
            program: ffmpeg.display().to_string(),
        };
        Ok((process, stdin))
    }

    /// The Matroska stream. Can be taken once.
    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.stdout.take()
    }

    /// The last lines ffmpeg wrote to stderr.
    pub fn stderr_tail(&self) -> Vec<String> {
        self.tail
            .lock()
            .map(|t| t.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn kill(&mut self) {
        let _ = self.child.kill();
    }

    /// After a demux error: if ffmpeg exits with a failure within a short
    /// grace period, its error (with its last stderr line); else `None`, and
    /// the process is killed.
    pub fn failure(&mut self) -> Option<Error> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) if status.success() => return None,
                Ok(Some(_)) => return self.wait().err(),
                Ok(None) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                _ => {
                    self.kill();
                    return None;
                }
            }
        }
    }

    /// Waits for exit. A failure status becomes an error carrying ffmpeg's
    /// last stderr line.
    pub fn wait(&mut self) -> Result<ExitStatus> {
        let status = self
            .child
            .wait()
            .map_err(|e| Error::io("wait for ffmpeg", e))?;
        if let Some(p) = self.pump.take() {
            let _ = p.join();
        }
        if status.success() {
            return Ok(status);
        }
        let last = self.stderr_tail().pop().unwrap_or_default();
        Err(Error::process(if last.is_empty() {
            format!("{} exited with {status}", self.program)
        } else {
            format!("{} exited with {status}: {last}", self.program)
        }))
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        // Closing stdout first lets ffmpeg die of EPIPE if kill fails.
        self.stdout = None;
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(p) = self.pump.take() {
            let _ = p.join();
        }
    }
}

fn pump_stderr(stderr: std::process::ChildStderr, tail: &Mutex<VecDeque<String>>, level: Level) {
    let mut r = BufReader::new(stderr);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match r.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        // ffmpeg rewrites lines with '\r' for progress; split on both.
        for line in String::from_utf8_lossy(&buf).split(['\r', '\n']) {
            let line = line.trim_end();
            if line.is_empty() {
                continue;
            }
            log_at!(level, "ffmpeg: {line}");
            if let Ok(mut t) = tail.lock() {
                if t.len() == STDERR_TAIL {
                    t.pop_front();
                }
                t.push_back(line.to_owned());
            }
        }
    }
}

/// Quotes an argument for display in logs (POSIX shell style).
pub fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_./:=+,@%".contains(&b))
    {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::types::VideoPlan;

    pub(crate) fn plan() -> EncodePlan {
        EncodePlan {
            video: VideoPlan {
                codec: VideoCodec::H264,
                encoder: Encoder::Auto,
                profile: Profile::High,
                width: 1280,
                height: 720,
                fps: Ratio::integer(30),
                bitrate_kbps: 3000,
                gop: 30,
            },
            audio: Some(AudioInfo {
                sample_rate: 44_100,
                channels: 2,
            }),
            latency_ms: 200,
            held_back: false,
        }
    }

    /// The real ffmpeg if it is installed, recent and has libx264; tests
    /// that need it skip otherwise.
    pub(crate) fn real_ffmpeg() -> Option<(PathBuf, Probe)> {
        let bin = locate(None).ok()?;
        let probe = Probe::run(&bin).ok()?;
        let ok = probe.version.is_some_and(|(m, _)| m >= MIN_MAJOR_VERSION)
            && probe.has_encoder("libx264");
        if !ok {
            eprintln!("ffmpeg missing, too old or without libx264; skipping");
            return None;
        }
        Some((bin, probe))
    }

    #[test]
    fn version_parse() {
        assert_eq!(
            parse_version("ffmpeg version 8.1 Copyright (c) 2000-2026"),
            Some((8, 1))
        );
        assert_eq!(
            parse_version("ffmpeg version n7.0.2-static https://"),
            Some((7, 0))
        );
        assert_eq!(
            parse_version("ffmpeg version 6.1.1-3ubuntu5 Copyright"),
            Some((6, 1))
        );
        assert_eq!(parse_version("ffmpeg version N-112345-gdeadbeef"), None);
    }

    pub(crate) fn probe() -> Probe {
        Probe {
            version: Some((8, 1)),
            encoders: ["libx264", "h264_videotoolbox", "libopus", "alac", "aac"]
                .map(String::from)
                .into(),
            filters: ["scale", "pad", "fps"].map(String::from).into(),
        }
    }

    fn joined(inv: &Invocation) -> String {
        inv.args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn listing_parse() {
        let text = "Encoders:\n V..... = Video\n ------\n V....D libx264              libx264 H.264\n A....D alac  ALAC\n";
        let set = parse_listing(text);
        assert_eq!(set.into_iter().collect::<Vec<_>>(), ["alac", "libx264"]);
        // ffmpeg 8.1, and 8.0 and older.
        for separator in ["  ------\n", ""] {
            let filters = format!(
                "Filters:\n  T.. = Timeline support\n  .S. = Slice threading\n  \
                 | = Source or sink filter\n{separator} TS aap               AA->A      x\n \
                 T.. drawtext          V->V       y\n"
            );
            let set = parse_listing(&filters);
            assert_eq!(set.into_iter().collect::<Vec<_>>(), ["aap", "drawtext"]);
        }
    }

    #[test]
    fn encoder_resolution() {
        let p = probe();
        assert_eq!(
            resolve_encoder(Encoder::Auto, VideoCodec::H264, &p).unwrap(),
            Encoder::X264
        );
        assert_eq!(
            resolve_encoder(Encoder::VideoToolbox, VideoCodec::H264, &p).unwrap(),
            Encoder::VideoToolbox
        );
        assert!(resolve_encoder(Encoder::Nvenc, VideoCodec::H264, &p).is_err());
        let mut hw = p.clone();
        hw.encoders.remove("libx264");
        assert_eq!(
            resolve_encoder(Encoder::Auto, VideoCodec::H264, &hw).unwrap(),
            Encoder::VideoToolbox
        );
    }

    #[test]
    fn real_listings() {
        let Some((_, probe)) = real_ffmpeg() else {
            return;
        };
        assert!(probe.has_filter("scale") && probe.has_filter("color"));
        assert!(!probe.has_filter("="), "{:?}", probe.filters);
    }

    /// A graphics card's encoder is listed whether there is a card or not.
    #[test]
    fn only_encoders_that_work_are_taken() {
        let Some((bin, mut probe)) = real_ffmpeg() else {
            return;
        };
        let candidates = [Encoder::Amf, Encoder::X264];
        assert_eq!(
            working(&bin, &probe, &plan(), &candidates),
            Some(Encoder::X264)
        );
        // This ffmpeg has none, so that it fails like one without a driver.
        probe.encoders.insert("h264_mf".into());
        let broken = [Encoder::MediaFoundation, Encoder::X264];
        assert_eq!(working(&bin, &probe, &plan(), &broken), Some(Encoder::X264));
        assert_eq!(working(&bin, &probe, &plan(), &broken[..1]), None);
    }

    #[test]
    fn hardware_encoders_get_what_they_take() {
        let mut probe = probe();
        probe.encoders.insert("h264_amf".into());
        probe.encoders.insert("h264_mf".into());
        let args = |encoder| {
            let mut plan = plan();
            plan.video.encoder = encoder;
            let source = Source::TestPattern { clock: false };
            joined(&build(&source, &plan, &probe, "warning").unwrap())
        };
        let amf = args(Encoder::Amf);
        assert!(
            amf.contains("-c:v h264_amf ") && amf.contains(",format=nv12 "),
            "{amf}"
        );
        assert!(amf.contains("-usage ultralowlatency "), "{amf}");
        assert!(args(Encoder::MediaFoundation).contains("-hw_encoding 1 "));
    }

    #[test]
    fn file_invocation() {
        let src = Source::Url {
            url: "movie file.mkv".into(),
            realtime: true,
            start: Duration::ZERO,
            looped: false,
            mpeg: false,
        };
        let inv = build(&src, &plan(), &probe(), "warning").unwrap();
        assert_eq!(inv.tracks, [TrackKind::Video, TrackKind::Audio]);
        assert_eq!(inv.encoder, Encoder::X264);
        assert_eq!(
            joined(&inv),
            "-hide_banner -nostdin -nostats -loglevel warning \
             -re -readrate_initial_burst 0.001 -flags low_delay -i movie file.mkv \
             -map 0:v:0 -c:v libx264 -vf \
             scale='2*round(iw*sar*min(1280/(iw*sar),720/ih)/2)':\
             '2*round(ih*min(1280/(iw*sar),720/ih)/2)',setsar=1,\
             pad=1280:720:(ow-iw)/2:(oh-ih)/2,fps=30,format=yuv420p \
             -bf 0 -g 30 -b:v 3000k -maxrate 3000k -bufsize 200k \
             -preset veryfast -tune zerolatency -keyint_min 30 -sc_threshold 0 -profile:v high \
             -map 0:a:0? -ar:a:0 44100 -ac:a:0 2 -c:a:0 pcm_s16le -filter:a:0 aresample=44100,\
             aformat=sample_fmts=s16:sample_rates=44100:channel_layouts=stereo,asetnsamples=n=352:p=0 \
             -max_interleave_delta 1 -muxdelay 0 -muxpreload 0 -f matroska -live 1 \
             -cluster_time_limit 0 -flush_packets 1 pipe:1"
        );
    }

    /// A paced local file with audio is opened twice so each stream is
    /// paced on its own (badly interleaved files made `-re` lag).
    #[test]
    fn paced_local_file_opens_one_input_per_stream() {
        let dir = std::env::temp_dir().join(format!("crabplay-ffmpeg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("movie.mov");
        std::fs::write(&file, b"x").unwrap();
        let src = |realtime| Source::Url {
            url: file.clone().into_os_string(),
            realtime,
            start: Duration::ZERO,
            looped: true,
            mpeg: false,
        };
        let inv = build(&src(true), &plan(), &probe(), "warning").unwrap();
        let j = joined(&inv);
        assert_eq!(j.matches(" -i ").count(), 2, "{j}");
        assert_eq!(
            j.matches("-re -readrate_initial_burst 0.001 -stream_loop -1")
                .count(),
            2
        );
        assert!(j.contains("-map 0:v:0 "), "{j}");
        assert_eq!(j.matches("-map 1:a:0? ").count(), 1, "{j}");
        // Both are read as fast as they are taken.
        let mut held_back = plan();
        held_back.held_back = true;
        let inv = build(&src(true), &held_back, &probe(), "warning").unwrap();
        assert_eq!(joined(&inv).matches(" -i ").count(), 2);
        assert!(!joined(&inv).contains("-re"));
        // Not paced, or video only: one input as before.
        let inv = build(&src(false), &plan(), &probe(), "warning").unwrap();
        assert_eq!(joined(&inv).matches(" -i ").count(), 1);
        let mut video_only = plan();
        video_only.audio = None;
        let inv = build(&src(true), &video_only, &probe(), "warning").unwrap();
        assert_eq!(joined(&inv).matches(" -i ").count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn capture_invocations() {
        let args = Source::Args(vec!["-f".into(), "lavfi".into()]);
        assert!(build(&args, &plan(), &probe(), "warning").is_err());

        // Input args: sound from the first input, or from the last of
        // several (a screen and a sound device).
        let args = |a: &[&str]| Source::Args(a.iter().map(|x| x.into()).collect());
        let one = joined(
            &build(
                &args(&["-f", "avfoundation", "-i", "1:0"]),
                &plan(),
                &probe(),
                "warning",
            )
            .unwrap(),
        );
        assert!(
            one.contains("-map 0:v:0 ") && one.contains("-map 0:a:0? "),
            "{one}"
        );
        let two = args(&[
            "-f",
            "x11grab",
            "-i",
            ":0",
            "-f",
            "pulse",
            "-i",
            "@DEFAULT_MONITOR@",
        ]);
        let two = joined(&build(&two, &plan(), &probe(), "warning").unwrap());
        assert!(
            two.contains("-map 0:v:0 ") && two.contains("-map 1:a:0? "),
            "{two}"
        );
        assert!(!two.contains("-map 0:a"), "{two}");
    }

    #[test]
    fn audio_card_ends_with_its_audio_stream() {
        let invocation = build(
            &Source::Audio {
                url: "tone.wav".into(),
                start: Duration::from_millis(61_500),
                looped: false,
            },
            &plan(),
            &probe(),
            "warning",
        )
        .unwrap();
        let args = joined(&invocation);
        assert!(args.contains("-map 1:a:0 "));
        assert!(args.contains("-shortest -shortest_buf_duration 0.1 "));
        assert!(args.contains("-ss 61.500 -flags low_delay -i tone.wav "));
    }

    #[test]
    fn audio_plan_errors() {
        let src = Source::TestPattern { clock: false };
        let mut p = plan();
        p.audio.as_mut().unwrap().sample_rate = 0;
        assert!(build(&src, &p, &probe(), "warning").is_err());
    }

    #[test]
    fn quoting() {
        assert_eq!(shell_quote("a-b"), "a-b");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
        assert_eq!(shell_quote(""), "''");
    }

    #[test]
    fn locate_prefers_explicit() {
        let p = locate(Some(Path::new("/x/ffmpeg"))).unwrap();
        assert_eq!(p, Path::new("/x/ffmpeg"));
        assert!(find_in_path("definitely-not-a-binary-xyz", OsStr::new("/nonexistent")).is_none());
    }
}
