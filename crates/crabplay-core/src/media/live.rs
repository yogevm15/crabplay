//! Live raw frames (a screen share) encoded by ffmpeg, keeping up with the
//! screen whatever the computer and the network do.
//!
//! A live encode has no slack: when the encoder or the network is slower
//! than the screen for a while (a laptop that throttles when it gets warm,
//! Wi-Fi that got worse), anything that queues frames turns the shortfall
//! into a delay that only grows. So nothing here queues:
//!
//! - The source thread puts each frame into a slot that holds one; a newer
//!   frame replaces it. The encoder gets the slot's frame only while fewer
//!   than [`IN_FLIGHT`] frames are inside ffmpeg.
//! - ffmpeg gives exactly one access unit per frame, so the n-th one has
//!   the n-th frame's capture time. No clock but the source's is involved.
//! - Sound does not pass through ffmpeg: a busy encoder cannot delay it.
//! - An encoder that cannot keep up is replaced by a cheaper one
//!   ([`Engine::cheaper`]), and one that sends more than the network
//!   carries by one with a lower bitrate ([`Rate`]). The replacement
//!   starts (and proves that it works) beside the running encoder, which
//!   then finishes its frames; the stream goes on with a keyframe.
//! - A hardware encoder gets a trial first, and x264 takes over from one
//!   that stops working.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::Read;
use std::path::PathBuf;
use std::process::{ChildStdin, ChildStdout};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::error::{Error, Result};
use crate::log::Level;
use crate::media::ffmpeg::{self, Process};
use crate::media::h264::{self, AvcConfig};
use crate::media::input::{Input, PcmTrack, Stop, STOP_POLL};
use crate::media::pacer::FramePacer;
use crate::media::packet::{Buffer, Kind, PacketSource};
use crate::opts::{RawAudioSpec, RawVideoSpec};
use crate::types::{
    EncodedFrame, Encoder, Profile, StreamInfo, TrackKind, VideoCodec, VideoInfo, VideoPlan,
    VIDEO_CLOCK_RATE,
};
use crate::util::ratio::Ratio;

/// Frames inside ffmpeg at once: enough for its threads to work in
/// parallel, few enough that a slow encoder adds little delay.
const IN_FLIGHT: usize = 3;
/// How long an encoder may take to give its first access unit.
const START_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a replaced encoder may take to finish its last frames.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(1);
/// Encoded frames and sound waiting for the session.
const OUT_QUEUE: usize = 512;
/// A hardware encoder that keeps a frame this long hangs (its driver was
/// reset, the computer slept).
const STALLED: Duration = Duration::from_secs(2);
/// The encoder is judged over windows this long.
const LOAD_WINDOW: Duration = Duration::from_secs(2);
/// An encoder that is this much [`overloaded`] is replaced.
const OVERLOADED: u32 = 6;

/// How overloaded an encoder is after one more window, in which it left out
/// `missed` of `offered` frames. One bad window may be a program starting. Two
/// are enough if many frames are missing; a few show only when they always do.
fn overloaded(before: u32, offered: u32, missed: u32) -> u32 {
    if offered < 20 || missed * 20 <= offered {
        0
    } else if missed * 8 <= offered {
        before + 1
    } else {
        before + OVERLOADED / 2
    }
}

/// What a live encode starts from.
pub struct LiveOptions {
    pub ffmpeg: PathBuf,
    /// The encoders this ffmpeg has.
    pub probe: ffmpeg::Probe,
    pub video_in: RawVideoSpec,
    pub video_out: VideoPlan,
    pub audio: Option<RawAudioSpec>,
}

// ---------------------------------------------------------------------------
// Encoders

/// The x264 presets, from the default to the cheapest.
const PRESETS: [&str; 3] = ["veryfast", "superfast", "ultrafast"];

/// One way to encode.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Engine {
    /// The GPU through VA-API: it also scales and converts, so the CPU
    /// only copies the frame. `low_power`: the only entry point some Intel
    /// GPUs have.
    Vaapi { device: PathBuf, low_power: bool },
    /// Another hardware encoder ffmpeg feeds from system memory.
    Hardware(Encoder),
    /// libx264 with this one of [`PRESETS`].
    X264(usize),
}

impl std::fmt::Display for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Engine::Vaapi { device, low_power } => {
                let mode = if *low_power { ", low power" } else { "" };
                write!(f, "h264_vaapi ({}{mode})", device.display())
            }
            Engine::Hardware(e) => {
                f.write_str(ffmpeg::encoder_name(*e, VideoCodec::H264).unwrap_or("?"))
            }
            Engine::X264(p) => write!(f, "libx264 {}", PRESETS[*p]),
        }
    }
}

impl Engine {
    /// What to try for `wanted`, best first. A listed hardware encoder may
    /// still not work here; starting it tells. `gpus` are the devices for
    /// VA-API, `hardware` the other encoders that may work on this system.
    fn candidates(
        wanted: Encoder,
        probe: &ffmpeg::Probe,
        gpus: &[PathBuf],
        hardware: &[Encoder],
    ) -> Vec<Engine> {
        if wanted == Encoder::Builtin {
            return Vec::new();
        }
        let has =
            |e| ffmpeg::encoder_name(e, VideoCodec::H264).is_some_and(|n| probe.has_encoder(n));
        let mut out = Vec::new();
        let any = wanted == Encoder::Auto;
        if (any || wanted == Encoder::Vaapi) && has(Encoder::Vaapi) {
            for device in gpus {
                out.extend([false, true].map(|low_power| Engine::Vaapi {
                    device: device.clone(),
                    low_power,
                }));
            }
        }
        let named = !matches!(wanted, Encoder::Auto | Encoder::Vaapi | Encoder::X264);
        let others = match any {
            true => hardware,
            false if named => &[wanted],
            false => &[],
        };
        let others = others.iter().copied().filter(|e| has(*e));
        out.extend(others.map(Engine::Hardware));
        if has(Encoder::X264) {
            out.push(Engine::X264(0));
        }
        out
    }

    /// One that needs less of the CPU, if there is one.
    fn cheaper(&self) -> Option<Engine> {
        match self {
            Engine::X264(p) if p + 1 < PRESETS.len() => Some(Engine::X264(p + 1)),
            _ => None,
        }
    }

    fn is_hardware(&self) -> bool {
        !matches!(self, Engine::X264(_))
    }
}

/// Whether this ffmpeg can encode live frames at all.
pub fn available(wanted: Encoder, probe: &ffmpeg::Probe) -> bool {
    !Engine::candidates(wanted, probe, &gpus(), ffmpeg::hardware()).is_empty()
}

/// The GPUs' render nodes.
fn gpus() -> Vec<PathBuf> {
    let mut nodes: Vec<PathBuf> = std::fs::read_dir("/dev/dri")
        .into_iter()
        .flatten()
        .filter_map(|e| Some(e.ok()?.path()))
        .filter(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("renderD"))
        })
        .collect();
    nodes.sort();
    nodes
}

/// The converters default to BT.601, which receivers do not expect of HD:
/// say (and tag) BT.709.
const COLORS: &str = "out_color_matrix=bt709:out_range=tv";

/// The filter that fits a picture into `w`x`h`, with bars where its shape
/// differs.
pub(super) fn fitted(w: u32, h: u32, format: &str) -> String {
    format!(
        "scale={w}:{h}:force_original_aspect_ratio=decrease:flags=bilinear:{COLORS},\
         pad={w}:{h}:(ow-iw)/2:(oh-ih)/2,setsar=1,format={format}"
    )
}

/// ffmpeg's arguments: raw frames on stdin, FLV on stdout.
fn arguments(engine: &Engine, input: &RawVideoSpec, out: &VideoPlan, kbps: u32) -> Vec<OsString> {
    let (w, h) = (out.width, out.height);
    let (iw, ih) = (input.size.width, input.size.height);
    let fps = out.fps.to_string();
    let gop = out.gop.max(1).to_string();
    let rate = format!("{kbps}k");
    // About two frames, which keeps their sizes even.
    let buffer = u64::from(kbps) * 2 * u64::from(out.fps.den) / u64::from(out.fps.num.max(1));
    let buffer = format!("{}k", buffer.max(1));

    let mut a: Vec<OsString> = Vec::new();
    let mut add = |args: &[&str]| a.extend(args.iter().map(OsString::from));
    add(&["-hide_banner", "-nostats", "-loglevel", "warning"]);
    if let Engine::Vaapi { device, .. } = engine {
        add(&["-vaapi_device", &device.to_string_lossy()]);
    }
    add(&["-probesize", "32", "-analyzeduration", "0"]);
    add(&["-thread_queue_size", "1", "-f", "rawvideo"]);
    add(&["-pixel_format", &input.pix_fmt]);
    add(&["-video_size", &format!("{iw}x{ih}"), "-framerate", &fps]);
    if input.pix_fmt == "nv12" {
        // `fitted` made it so; it would be taken for BT.601.
        add(&["-colorspace", "bt709", "-color_range", "tv"]);
    }
    add(&["-i", "pipe:0", "-an"]);

    let filter = match engine {
        Engine::Vaapi { .. } => {
            // The GPU scales; bars go around the frame before that.
            let (pw, ph) = padded(iw, ih, w, h);
            let pad = if (pw, ph) == (iw, ih) {
                String::new()
            } else {
                format!("pad={pw}:{ph}:(ow-iw)/2:(oh-ih)/2,")
            };
            format!("{pad}hwupload,scale_vaapi=w={w}:h={h}:format=nv12:{COLORS}")
        }
        Engine::Hardware(_) => fitted(w, h, "nv12"),
        Engine::X264(_) => fitted(w, h, "yuv420p"),
    };
    add(&["-vf", &filter, "-fps_mode", "passthrough"]);
    add(&["-colorspace", "bt709", "-color_primaries", "bt709"]);
    add(&["-color_trc", "bt709", "-color_range", "tv"]);
    match engine {
        Engine::Vaapi { low_power, .. } => {
            add(&["-c:v", "h264_vaapi", "-async_depth", "1"]);
            if *low_power {
                add(&["-low_power", "1"]);
            }
        }
        Engine::X264(p) => {
            add(&["-c:v", "libx264", "-preset", PRESETS[*p]]);
            add(&["-tune", "zerolatency"]);
            add(&["-sc_threshold", "0", "-forced-idr", "1"]);
        }
        Engine::Hardware(e) => {
            add(&[
                "-c:v",
                ffmpeg::encoder_name(*e, VideoCodec::H264).unwrap_or("?"),
            ]);
            add(ffmpeg::hardware_options(*e));
        }
    }
    let encoder = match engine {
        Engine::Vaapi { .. } => Encoder::Vaapi,
        Engine::Hardware(e) => *e,
        Engine::X264(_) => Encoder::X264,
    };
    add(ffmpeg::profile_options(encoder, out.profile));
    if (encoder, out.profile) == (Encoder::X264, Profile::ConstrainedBaseline) {
        // A picture must not wait for the next one, which may be long in
        // coming when the screen is still.
        add(&["-threads", "1"]);
    }
    add(&["-bf", "0", "-g", &gop]);
    add(&["-b:v", &rate, "-maxrate", &rate, "-bufsize", &buffer]);
    // Frame 0 only warms the encoder up; the stream starts with frame 1.
    add(&["-force_key_frames", "expr:lt(n,2)"]);
    // FLV writes every frame at once; Matroska keeps each one until the
    // next is there.
    add(&["-f", "flv", "-flvflags", "no_duration_filesize"]);
    add(&["-flush_packets", "1", "pipe:1"]);
    a
}

/// The smallest size of `w`:`h`'s shape around `iw`x`ih` (even).
fn padded(iw: u32, ih: u32, w: u32, h: u32) -> (u32, u32) {
    let (iw64, ih64, w64, h64) = (iw as u64, ih as u64, w as u64, h as u64);
    let even = |x: u64| (x.div_ceil(2) * 2) as u32;
    // Rounding of the output size to even pixels is not worth bars.
    let close = |a: u32, b: u32| a.abs_diff(b) <= 4;
    let (pw, ph) = if iw64 * h64 >= ih64 * w64 {
        (iw, even((iw64 * h64).div_ceil(w64)))
    } else {
        (even((ih64 * w64).div_ceil(h64)), ih)
    };
    if close(pw, iw) && close(ph, ih) {
        (iw, ih)
    } else {
        (pw, ph)
    }
}

/// What the encoder's threads and its owner share.
#[derive(Default)]
struct Lane {
    /// Capture times of the frames inside ffmpeg, oldest first.
    flight: VecDeque<u64>,
    /// Since when the oldest of them is the oldest.
    waiting: Option<Instant>,
    /// The first access unit came, with this configuration.
    ready: Option<VideoInfo>,
    /// The output ended.
    ended: bool,
    error: Option<Error>,
}

/// A running ffmpeg with its writer and reader threads. Killed on drop.
struct Running {
    engine: Engine,
    kbps: u32,
    lane: Arc<Mutex<Lane>>,
    process: Process,
    /// Frames for the writer thread; `None` once closed.
    frames: Option<SyncSender<Arc<Buffer>>>,
    threads: Vec<JoinHandle<()>>,
}

impl Running {
    /// Whether a hardware encoder works here. Listed ones often do not, and
    /// ffmpeg then says so but keeps waiting for input: this gives it one
    /// frame and no more.
    fn trial(opts: &LiveOptions, engine: &Engine, kbps: u32, live: &Live) -> Result<()> {
        let mut encoder = Running::spawn_ffmpeg(opts, engine.clone(), kbps, live)?;
        encoder.frames = None;
        encoder.wait_ready(live)
    }

    /// Starts `engine` and waits until it encoded a frame.
    fn start(opts: &LiveOptions, engine: Engine, kbps: u32, live: &Live) -> Result<Running> {
        let mut encoder = Running::spawn_ffmpeg(opts, engine, kbps, live)?;
        encoder.wait_ready(live)?;
        Ok(encoder)
    }

    /// Starts `engine` with a black frame.
    fn spawn_ffmpeg(opts: &LiveOptions, engine: Engine, kbps: u32, live: &Live) -> Result<Running> {
        let args = arguments(&engine, &opts.video_in, &opts.video_out, kbps);
        let bytes = opts.video_in.frame_size()?;
        // What a hardware encoder says when it does not work here is not
        // the user's concern.
        let level = if engine.is_hardware() {
            Level::Debug
        } else {
            Level::Warn
        };
        let (mut process, stdin) = Process::spawn_fed(&opts.ffmpeg, &args, level)?;
        let stdout = process
            .take_stdout()
            .ok_or_else(|| Error::process("ffmpeg stdout not piped"))?;
        let lane = Arc::new(Mutex::new(Lane::default()));
        let (tx, rx) = mpsc::sync_channel(IN_FLIGHT + 1);
        let mut me = Running {
            engine,
            kbps,
            lane: lane.clone(),
            process,
            frames: Some(tx),
            threads: Vec::new(),
        };
        me.spawn("live-writer", move || write_frames(stdin, &rx))?;
        let (shared, fps) = (live.clone(), opts.video_out.fps);
        me.spawn("live-reader", move || {
            let error = read_frames(stdout, fps, &lane, &shared).err();
            let mut l = lock(&lane);
            l.ended = true;
            l.error = error;
            drop(l);
            shared.wake();
        })?;
        me.send(0, Arc::new(vec![0; bytes].into()));
        Ok(me)
    }

    fn wait_ready(&mut self, live: &Live) -> Result<()> {
        let t0 = Instant::now();
        let mut st = live.lock();
        loop {
            let (ready, ended) = {
                let l = lock(&self.lane);
                (l.ready.is_some(), l.ended)
            };
            if ready {
                debug!(
                    "live: {} at {} kbit/s ready after {} ms",
                    self.engine,
                    self.kbps,
                    t0.elapsed().as_millis()
                );
                return Ok(());
            }
            if live.stop.requested() {
                return Err(Error::closed("stopped").with_code("stopped"));
            }
            if ended || st.closed || t0.elapsed() > START_TIMEOUT {
                break;
            }
            st = live.wait(st);
        }
        drop(st);
        Err(self
            .failure()
            .unwrap_or_else(|| Error::process(format!("ffmpeg ({}) encoded nothing", self.engine))))
    }

    fn spawn(&mut self, name: &str, f: impl FnOnce() + Send + 'static) -> Result<()> {
        let t = std::thread::Builder::new()
            .name(name.into())
            .spawn(f)
            .map_err(|e| Error::io(format!("spawn {name}"), e))?;
        self.threads.push(t);
        Ok(())
    }

    /// Whether another frame may go in.
    fn has_room(&self) -> bool {
        lock(&self.lane).flight.len() < IN_FLIGHT
    }

    fn ended(&self) -> bool {
        lock(&self.lane).ended
    }

    fn stalled(&self) -> bool {
        let since = lock(&self.lane).waiting;
        self.engine.is_hardware() && since.is_some_and(|t| t.elapsed() > STALLED)
    }

    fn info(&self) -> Option<VideoInfo> {
        lock(&self.lane).ready.clone()
    }

    /// Why it ended by itself.
    fn failure(&mut self) -> Option<Error> {
        self.process
            .failure()
            .or_else(|| lock(&self.lane).error.take())
    }

    fn send(&mut self, pts_us: u64, frame: Arc<Buffer>) {
        {
            let mut l = lock(&self.lane);
            l.flight.push_back(pts_us);
            l.waiting.get_or_insert_with(Instant::now);
        }
        if let Some(tx) = &self.frames {
            // Never full (`has_room`); closed when ffmpeg died, which the
            // reader reports.
            let _ = tx.try_send(frame);
        }
    }

    /// Ends the input and waits until every frame inside came out.
    fn drain(&mut self, live: &Live) {
        self.frames = None;
        let until = Instant::now() + DRAIN_TIMEOUT;
        let mut st = live.lock();
        while !self.ended() && !st.closed && Instant::now() < until {
            st = live.wait(st);
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.frames = None;
        self.process.kill();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

fn write_frames(mut stdin: ChildStdin, frames: &Receiver<Arc<Buffer>>) {
    use std::io::Write;
    // A frame through the default 64 KiB pipe is over a hundred switches
    // between the processes.
    #[cfg(all(target_os = "linux", feature = "portal"))]
    let _ = rustix::pipe::fcntl_setpipe_size(&stdin, 1 << 20);
    while let Ok(f) = frames.recv() {
        if let Err(e) = stdin.write_all(&f) {
            debug!("live: ffmpeg stopped reading: {e}");
            return;
        }
    }
}

/// Reads the first video codec configuration and then the access units of
/// ffmpeg's FLV (Adobe Flash Video File Format Specification 10.1, E.2-E.4).
struct FlvReader<R> {
    input: R,
}

enum FlvPacket {
    /// An `avcC` record.
    Config(Vec<u8>),
    /// An access unit with 4-byte NAL lengths.
    Frame(Vec<u8>),
}

impl<R: Read> FlvReader<R> {
    fn new(mut input: R) -> Result<FlvReader<R>> {
        let mut header = [0; 13];
        read_exact(&mut input, &mut header)?;
        if &header[..3] != b"FLV" {
            return Err(Error::malformed("ffmpeg wrote no FLV"));
        }
        Ok(FlvReader { input })
    }

    /// The next H.264 packet; `None` at the end.
    fn next(&mut self) -> Result<Option<FlvPacket>> {
        loop {
            // Type, size (3), timestamp (4), stream (3).
            let mut tag = [0; 11];
            if self.input.read(&mut tag[..1]).map_err(read_error)? == 0 {
                return Ok(None);
            }
            read_exact(&mut self.input, &mut tag[1..])?;
            let size = u32::from_be_bytes([0, tag[1], tag[2], tag[3]]) as usize;
            // The payload and the size of the whole tag.
            let mut data = vec![0; size + 4];
            read_exact(&mut self.input, &mut data)?;
            data.truncate(size);
            const VIDEO: u8 = 9;
            const H264: u8 = 7;
            if tag[0] != VIDEO || size < 5 || data[0] & 0x0f != H264 {
                continue;
            }
            // Codec, packet type, composition time (3).
            let kind = data[1];
            data.drain(..5);
            match kind {
                0 => return Ok(Some(FlvPacket::Config(data))),
                1 if !data.is_empty() => return Ok(Some(FlvPacket::Frame(data))),
                _ => {}
            }
        }
    }
}

fn read_error(e: std::io::Error) -> Error {
    Error::io("read from ffmpeg", e)
}

fn read_exact(input: &mut impl Read, buf: &mut [u8]) -> Result<()> {
    input.read_exact(buf).map_err(read_error)
}

/// What the sinks need to know of an encoder's output.
fn video_info(avcc: Vec<u8>, fps: Ratio) -> Result<VideoInfo> {
    let cfg = AvcConfig::parse(&avcc)?;
    let sps = cfg
        .sps
        .first()
        .ok_or_else(|| Error::malformed("ffmpeg: avcC without SPS"))?;
    let sps = h264::parse_sps(sps)?;
    if cfg.length_size != 4 {
        return Err(Error::unsupported(
            "ffmpeg: NAL lengths of other than 4 bytes",
        ));
    }
    Ok(VideoInfo {
        codec: VideoCodec::H264,
        width: sps.width,
        height: sps.height,
        fps,
        avcc,
    })
}

fn read_frames(stdout: ChildStdout, fps: Ratio, lane: &Mutex<Lane>, live: &Live) -> Result<()> {
    let mut reader = FlvReader::new(std::io::BufReader::with_capacity(256 << 10, stdout))?;
    let mut info = None;
    let mut parameters = Vec::new();
    while let Some(packet) = reader.next()? {
        let data = match packet {
            FlvPacket::Config(avcc) => {
                let i = video_info(avcc, fps)?;
                parameters = parameter_sets(&i)?;
                info = Some(i);
                continue;
            }
            FlvPacket::Frame(data) => data,
        };
        let keyframe = h264::is_idr(&data, 4)?;
        let (warm, pts_us) = {
            let mut l = lock(lane);
            let warm = l.ready.is_none();
            if warm {
                if !keyframe || info.is_none() {
                    return Err(Error::protocol("ffmpeg did not start with a keyframe"));
                }
                l.ready = info.take();
            }
            let pts_us = l.flight.pop_front();
            l.waiting = (!l.flight.is_empty()).then(Instant::now);
            (warm, pts_us)
        };
        let pts_us =
            pts_us.ok_or_else(|| Error::protocol("ffmpeg gave more frames than it got"))?;
        if !warm {
            // Every keyframe carries the parameter sets: the next
            // encoder's may differ, and receivers may join any time.
            let data: Arc<[u8]> = if keyframe {
                [&parameters[..], &data[..]].concat().into()
            } else {
                data.into()
            };
            live.encoded(data.len());
            let sent = live.out.send(Ok(EncodedFrame {
                track: TrackKind::Video,
                pts: us_to_ticks(pts_us),
                keyframe,
                data,
            }));
            if sent.is_err() {
                return Ok(());
            }
        }
        live.wake();
    }
    Ok(())
}

fn us_to_ticks(us: u64) -> u64 {
    (us as u128 * VIDEO_CLOCK_RATE as u128 / 1_000_000) as u64
}

/// The stream's SPS and PPS as length-prefixed NAL units.
fn parameter_sets(info: &VideoInfo) -> Result<Vec<u8>> {
    let cfg = AvcConfig::parse(&info.avcc)?;
    let mut out = Vec::new();
    for nal in cfg.sps.iter().chain(&cfg.pps) {
        out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        out.extend_from_slice(nal);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// The bitrate

/// The bitrate the network takes: down soon after frames start to wait for
/// it, up again carefully.
#[derive(Debug)]
struct Rate {
    max: u32,
    min: u32,
    kbps: u32,
    changed: Instant,
    /// The last raise, until a picture that needs it has shown that the
    /// network carries it: the last time that this was open.
    raised: Option<Instant>,
    /// The network has been keeping up since then.
    clear_since: Option<Instant>,
    /// How long it has to keep up before a raise; doubled when one failed.
    patience: Duration,
}

impl Rate {
    /// Frames that wait this long for the network mean congestion.
    const CONGESTED: Duration = Duration::from_millis(100);
    const CLEAR: Duration = Duration::from_millis(30);
    /// Between two changes (a lower rate needs time to show).
    const HOLD: Duration = Duration::from_secs(2);
    const PATIENCE: Duration = Duration::from_secs(10);
    const MAX_PATIENCE: Duration = Duration::from_secs(160);

    fn new(max: u32, now: Instant) -> Rate {
        Rate {
            max,
            min: (max / 10).max(500).min(max),
            kbps: max,
            changed: now,
            raised: None,
            clear_since: None,
            patience: Self::PATIENCE,
        }
    }

    /// The new bitrate, when it should change: `waiting` is how long the
    /// frames wait for the network, `sent_kbps` what the encoder made. That
    /// may be far below the bitrate also when the picture needs more: at a low
    /// one, every keyframe is squeezed into a small buffer. So it only says
    /// that something fits, not that nothing is missing.
    fn update(&mut self, now: Instant, waiting: Duration, sent_kbps: u32) -> Option<u32> {
        if waiting > Self::CLEAR {
            self.clear_since = None;
        }
        match self.raised {
            Some(_) if sent_kbps < self.kbps / 2 => self.raised = Some(now),
            Some(t) if now.duration_since(t) >= Self::PATIENCE => self.raised = None,
            _ => {}
        }
        if now.saturating_duration_since(self.changed) < Self::HOLD {
            return None;
        }
        let kbps = if waiting >= Self::CONGESTED {
            if self.raised.take().is_some() {
                self.patience = (self.patience * 2).min(Self::MAX_PATIENCE);
            }
            // A quiet picture can be below the target already.
            (self.kbps.min(sent_kbps.max(self.min)) as f64 * 0.65) as u32
        } else if waiting <= Self::CLEAR {
            let since = *self.clear_since.get_or_insert(now);
            if now.duration_since(since) < self.patience {
                return None;
            }
            self.raised = Some(now);
            (self.kbps as f64 * 1.35) as u32
        } else {
            return None;
        };
        let kbps = kbps.clamp(self.min, self.max);
        if kbps == self.kbps {
            return None;
        }
        self.kbps = kbps;
        self.changed = now;
        self.clear_since = None;
        Some(kbps)
    }
}

// ---------------------------------------------------------------------------
// The input

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Default)]
struct State {
    /// The newest frame not encoded yet, with its capture time.
    slot: Option<(u64, Arc<Buffer>)>,
    /// The session takes frames.
    go: bool,
    /// The source has ended.
    source_ended: bool,
    /// The input is being dropped.
    closed: bool,
    /// How long the last frames waited for the network.
    waiting: Duration,
    /// The running encoder has a lower bitrate than planned because of the
    /// network.
    lowered: bool,
    /// Since the last look: frames offered, frames replaced in the slot,
    /// bytes encoded.
    offered: u32,
    replaced: u32,
    bytes: usize,
}

/// What the input's threads share.
#[derive(Clone)]
struct Live {
    state: Arc<(Mutex<State>, Condvar)>,
    out: SyncSender<Result<EncodedFrame>>,
    stop: Stop,
}

impl Live {
    fn lock(&self) -> MutexGuard<'_, State> {
        lock(&self.state.0)
    }

    fn wait<'a>(&self, st: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        self.state
            .1
            .wait_timeout(st, STOP_POLL)
            .unwrap_or_else(|e| e.into_inner())
            .0
    }

    /// Wakes the encoder thread, also for what is not in [`State`].
    fn wake(&self) {
        drop(self.lock());
        self.state.1.notify_all();
    }

    fn encoded(&self, bytes: usize) {
        self.lock().bytes += bytes;
    }
}

/// A working encoder, for [`LiveInput::new`].
pub struct LiveEncoder {
    opts: LiveOptions,
    live: Live,
    rx: Receiver<Result<EncodedFrame>>,
    running: Running,
    video: VideoInfo,
}

impl LiveEncoder {
    /// Starts the first encoder that works.
    pub fn start(opts: LiveOptions, stop: Stop) -> Result<LiveEncoder> {
        let (out, rx) = mpsc::sync_channel(OUT_QUEUE);
        let live = Live {
            state: Arc::default(),
            out,
            stop,
        };
        let kbps = opts.video_out.bitrate_kbps;
        let mut error = Error::unsupported("ffmpeg has no H.264 encoder we know");
        let wanted = opts.video_out.encoder;
        for engine in Engine::candidates(wanted, &opts.probe, &gpus(), ffmpeg::hardware()) {
            let trial = if engine.is_hardware() {
                Running::trial(&opts, &engine, kbps, &live)
            } else {
                Ok(())
            };
            match trial.and_then(|()| Running::start(&opts, engine.clone(), kbps, &live)) {
                Ok(running) => {
                    info!("encoding with {engine}");
                    let video = running
                        .info()
                        .ok_or_else(|| Error::process("the encoder has no configuration"))?;
                    return Ok(LiveEncoder {
                        opts,
                        live,
                        rx,
                        running,
                        video,
                    });
                }
                Err(e) if live.stop.requested() => return Err(e),
                Err(e) => {
                    debug!("live: {engine} does not work here: {e}");
                    error = e;
                }
            }
        }
        Err(error)
    }
}

/// Raw frames encoded live, sound beside them (module docs).
pub struct LiveInput {
    live: Live,
    rx: Receiver<Result<EncodedFrame>>,
    info: StreamInfo,
    epoch: Option<Instant>,
    engine: String,
    hurry: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
    stop: Stop,
}

impl LiveInput {
    /// Encodes `source`. `hurry` is set while a keyframe is wanted:
    /// keyframes come by frame count, so a source that sends a still screen
    /// rarely should send it faster.
    pub fn new(
        encoder: LiveEncoder,
        source: Box<dyn PacketSource>,
        hurry: Arc<AtomicBool>,
    ) -> Result<LiveInput> {
        let LiveEncoder {
            opts,
            live,
            rx,
            running,
            video,
        } = encoder;
        let audio = opts.audio.clone().map(PcmTrack::new);
        let mut me = LiveInput {
            live: live.clone(),
            rx,
            info: StreamInfo {
                video,
                audio: audio.as_ref().map(PcmTrack::info),
            },
            epoch: source.epoch(),
            engine: running.engine.to_string(),
            hurry,
            threads: Vec::new(),
            stop: live.stop.clone(),
        };
        let pacer = FramePacer::cutting(opts.video_in.fps, opts.video_out.fps);
        let shared = live.clone();
        me.spawn("live-source", move || {
            read_source(source, audio, pacer, &shared)
        })?;
        me.spawn("live-encoder", move || {
            Supervisor::new(opts, live, running).run()
        })?;
        Ok(me)
    }

    fn spawn(&mut self, name: &str, f: impl FnOnce() + Send + 'static) -> Result<()> {
        let t = std::thread::Builder::new()
            .name(name.into())
            .spawn(f)
            .map_err(|e| Error::io(format!("spawn {name}"), e))?;
        self.threads.push(t);
        Ok(())
    }
}

/// The source thread: frames into the slot, sound to the session.
fn read_source(
    mut source: Box<dyn PacketSource>,
    mut audio: Option<PcmTrack>,
    mut pacer: FramePacer,
    live: &Live,
) {
    let mut sound = VecDeque::new();
    loop {
        let packet = source.next_packet();
        let mut st = live.lock();
        if st.closed {
            return;
        }
        let p = match packet {
            Ok(Some(p)) => p,
            Ok(None) => {
                st.source_ended = true;
                break;
            }
            Err(e) => {
                st.source_ended = true;
                drop(st);
                let _ = live.out.send(Err(Error::io("capture", e)));
                break;
            }
        };
        if !st.go {
            continue;
        }
        match p.kind {
            Kind::Video => {
                if p.pts_us < pacer.next() {
                    continue;
                }
                pacer.keep(p.pts_us);
                st.offered += 1;
                if st.slot.replace((p.pts_us, p.payload)).is_some() {
                    st.replaced += 1;
                }
                drop(st);
                live.state.1.notify_all();
            }
            Kind::Audio => {
                drop(st);
                let Some(track) = &mut audio else { continue };
                if let Err(e) = track.push(&p, 0, &mut sound) {
                    let _ = live.out.send(Err(e));
                    break;
                }
                for f in sound.drain(..) {
                    if let Err(TrySendError::Disconnected(_)) = live.out.try_send(Ok(f)) {
                        return;
                    }
                }
            }
            k => warn!("live: ignoring a {k:?} packet among raw frames"),
        }
    }
    live.wake();
}

enum Next {
    Frame(u64, Arc<Buffer>),
    /// The replacement encoder started, or did not.
    Replacement(Result<Box<Running>>),
    /// The running encoder ended by itself, or hangs.
    Died,
    /// The source ended and everything is encoded.
    Finished,
    Closed,
}

/// The encoder thread: feeds the running encoder and replaces it.
struct Supervisor {
    opts: Arc<LiveOptions>,
    live: Live,
    running: Running,
    replacement: Option<Receiver<Result<Running>>>,
    rate: Rate,
    window: Instant,
    overloaded: u32,
}

impl Supervisor {
    fn new(opts: LiveOptions, live: Live, running: Running) -> Supervisor {
        let now = Instant::now();
        Supervisor {
            rate: Rate::new(opts.video_out.bitrate_kbps, now),
            opts: Arc::new(opts),
            live,
            running,
            replacement: None,
            window: now,
            overloaded: 0,
        }
    }

    fn run(mut self) {
        loop {
            match self.next() {
                Next::Closed => return,
                Next::Frame(pts_us, frame) => self.running.send(pts_us, frame),
                Next::Replacement(Ok(new)) => {
                    self.running.drain(&self.live);
                    self.running = *new;
                    self.look_afresh();
                }
                Next::Replacement(Err(e)) => {
                    debug!("live: keeping the encoder: {e}");
                    self.rate.kbps = self.running.kbps;
                    self.look_afresh();
                }
                Next::Finished => {
                    self.running.drain(&self.live);
                    return;
                }
                Next::Died => {
                    let error = self.running.failure();
                    if let Err(e) = self.recover(error) {
                        let _ = self.live.out.send(Err(e));
                        return;
                    }
                }
            }
        }
    }

    /// A hardware encoder that stops working (the driver was reset, the
    /// computer slept) is not the end: x264 takes over.
    fn recover(&mut self, error: Option<Error>) -> Result<()> {
        let error = error.unwrap_or_else(|| Error::process("ffmpeg ended"));
        let x264 = Engine::X264(0);
        if !self.running.engine.is_hardware() || !available(Encoder::X264, &self.opts.probe) {
            return Err(error);
        }
        warn!(
            "{} failed ({error}); going on with {x264}",
            self.running.engine
        );
        self.replacement = None;
        self.running = Running::start(&self.opts, x264, self.rate.kbps, &self.live)?;
        self.look_afresh();
        Ok(())
    }

    fn next(&mut self) -> Next {
        let live = self.live.clone();
        let mut st = live.lock();
        loop {
            if st.closed {
                return Next::Closed;
            }
            if self.running.ended() || self.running.stalled() {
                return Next::Died;
            }
            if let Some(rx) = &self.replacement {
                let r = match rx.try_recv() {
                    Ok(r) => Some(r),
                    Err(mpsc::TryRecvError::Empty) => None,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        Some(Err(Error::process("the encoder's start was interrupted")))
                    }
                };
                if let Some(r) = r {
                    self.replacement = None;
                    return Next::Replacement(r.map(Box::new));
                }
            }
            if self.running.has_room() {
                if let Some((pts_us, frame)) = st.slot.take() {
                    return Next::Frame(pts_us, frame);
                }
            }
            if st.source_ended && st.slot.is_none() {
                return Next::Finished;
            }
            self.look(&mut st);
            st = live.wait(st);
        }
    }

    fn look_afresh(&mut self) {
        let mut st = self.live.lock();
        (st.offered, st.replaced, st.bytes) = (0, 0, 0);
        self.window = Instant::now();
        self.overloaded = 0;
    }

    /// Whether the encoder keeps up with the screen and the network with
    /// the encoder; starts a replacement if not.
    fn look(&mut self, st: &mut State) {
        let now = Instant::now();
        st.lowered = self.running.kbps < self.rate.max;
        let elapsed = now - self.window;
        // Congestion does not wait for the window.
        let urgent = st.waiting >= Rate::CONGESTED && elapsed >= Duration::from_millis(500);
        if self.replacement.is_some() || (elapsed < LOAD_WINDOW && !urgent) {
            return;
        }
        let sent_kbps = (st.bytes as f64 * 8.0 / 1000.0 / elapsed.as_secs_f64()) as u32;
        let (offered, replaced) = (st.offered, st.replaced);
        let mut engine = self.running.engine.clone();
        if elapsed >= LOAD_WINDOW {
            trace!("live: {offered} frames, {replaced} not encoded, {sent_kbps} kbit/s");
            (st.offered, st.replaced, st.bytes) = (0, 0, 0);
            self.window = now;
            self.overloaded = overloaded(self.overloaded, offered, replaced);
            if self.overloaded >= OVERLOADED {
                self.overloaded = 0;
                if let Some(e) = engine.cheaper() {
                    info!(
                        "the encoder keeps up with only {} of {offered} frames; changing to {e}",
                        offered - replaced
                    );
                    engine = e;
                }
            }
        }
        let from = self.rate.kbps;
        if let Some(kbps) = self.rate.update(now, st.waiting, sent_kbps) {
            info!("bitrate {from} -> {kbps} kbit/s");
        }
        if engine != self.running.engine || self.rate.kbps != self.running.kbps {
            self.replace(engine);
        }
    }

    fn replace(&mut self, engine: Engine) {
        let (tx, rx) = mpsc::channel();
        let (opts, live, kbps) = (self.opts.clone(), self.live.clone(), self.rate.kbps);
        let spawned = std::thread::Builder::new()
            .name("live-replacement".into())
            .spawn(move || {
                let _ = tx.send(Running::start(&opts, engine, kbps, &live));
                live.wake();
            });
        match spawned {
            Ok(_) => self.replacement = Some(rx),
            Err(e) => debug!("live: cannot start another encoder: {e}"),
        }
    }
}

impl Input for LiveInput {
    fn info(&self) -> &StreamInfo {
        &self.info
    }

    fn epoch(&self) -> Option<Instant> {
        self.epoch
    }

    fn next_frame(&mut self) -> Result<Option<EncodedFrame>> {
        self.live.lock().go = true;
        loop {
            if self.stop.requested() {
                return Ok(None);
            }
            match self.rx.recv_timeout(STOP_POLL) {
                Ok(r) => return r.map(Some),
                Err(RecvTimeoutError::Timeout) => {
                    if self.threads.iter().all(JoinHandle::is_finished) {
                        // `live` holds a sender: the channel never closes.
                        return self.rx.try_recv().ok().transpose();
                    }
                }
                Err(RecvTimeoutError::Disconnected) => return Ok(None),
            }
        }
    }

    fn want_keyframe(&mut self, wanted: bool) {
        self.hurry.store(wanted, Ordering::Relaxed);
    }

    fn network_wait(&mut self, waiting: Duration) {
        self.live.lock().waiting = waiting;
    }

    fn quality_lowered(&self) -> bool {
        self.live.lock().lowered
    }

    fn describe(&self) -> String {
        format!("live ({})", self.engine)
    }

    fn finish(self: Box<Self>, _clean_eof: bool) -> Result<()> {
        Ok(())
    }
}

impl Drop for LiveInput {
    fn drop(&mut self) {
        self.live.lock().closed = true;
        self.live.wake();
        // Unblocks a reader thread waiting for room.
        while self.rx.try_recv().is_ok() {}
        let deadline = Instant::now() + Duration::from_secs(3);
        for t in self.threads.drain(..) {
            crate::util::thread::join_until(t, deadline);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::ffmpeg::tests::real_ffmpeg;
    use crate::media::packet::Packet;
    use crate::opts::Size;

    fn probe(encoders: &[&str]) -> ffmpeg::Probe {
        ffmpeg::Probe {
            encoders: encoders.iter().map(|e| e.to_string()).collect(),
            ..ffmpeg::Probe::default()
        }
    }

    #[test]
    fn hardware_is_tried_before_software() {
        let gpu = PathBuf::from("/dev/dri/renderD128");
        let gpus = [gpu.clone()];
        let vaapi = |low_power| Engine::Vaapi {
            device: gpu.clone(),
            low_power,
        };
        let all = probe(&["libx264", "h264_vaapi"]);
        let x264 = Engine::X264(0);
        assert_eq!(
            Engine::candidates(Encoder::Auto, &all, &gpus, &[]),
            [vaapi(false), vaapi(true), x264.clone()]
        );
        assert_eq!(
            Engine::candidates(Encoder::Auto, &all, &[], &[]),
            std::slice::from_ref(&x264)
        );
        assert_eq!(
            Engine::candidates(Encoder::X264, &all, &gpus, &[Encoder::Nvenc]),
            std::slice::from_ref(&x264)
        );
        assert!(Engine::candidates(Encoder::Builtin, &all, &gpus, &[]).is_empty());
        let old = probe(&["mpeg4"]);
        assert!(Engine::candidates(Encoder::Auto, &old, &gpus, &[]).is_empty());
        // Windows: those ffmpeg has of all there are.
        let some = probe(&["libx264", "h264_mf", "h264_nvenc"]);
        let hardware = [Encoder::Nvenc, Encoder::Amf, Encoder::MediaFoundation];
        let nvenc = Engine::Hardware(Encoder::Nvenc);
        assert_eq!(
            Engine::candidates(Encoder::Auto, &some, &[], &hardware),
            [
                nvenc.clone(),
                Engine::Hardware(Encoder::MediaFoundation),
                x264.clone()
            ]
        );
        assert_eq!(
            Engine::candidates(Encoder::Nvenc, &some, &[], &[]),
            [nvenc, x264.clone()]
        );
        assert_eq!(x264.cheaper(), Some(Engine::X264(1)));
        assert_eq!(Engine::X264(PRESETS.len() - 1).cheaper(), None);
        assert_eq!(vaapi(true).cheaper(), None);
    }

    /// After how many windows an encoder is replaced that leaves out these many
    /// of 120 frames, again and again.
    #[test]
    fn an_encoder_that_is_a_little_too_slow_is_replaced_later() {
        let windows = |missed: &[u32]| {
            let mut score = 0;
            (1..=100).find(|n| {
                score = overloaded(score, 120, missed[n % missed.len()]);
                score >= OVERLOADED
            })
        };
        assert_eq!(windows(&[40]), Some(2));
        assert_eq!(windows(&[12]), Some(6));
        assert_eq!(windows(&[6]), None);
        assert_eq!(windows(&[40, 0]), None);
        assert_eq!(windows(&[12, 12, 0]), None);
        // A still screen says nothing.
        assert_eq!(overloaded(5, 10, 10), 0);
    }

    #[test]
    fn bars_only_where_the_shape_differs() {
        assert_eq!(padded(1920, 1080, 1920, 1080), (1920, 1080));
        assert_eq!(padded(3840, 2160, 1920, 1080), (3840, 2160));
        // 16:10 into 16:9: bars at the sides; a tall window, too.
        assert_eq!(padded(2880, 1800, 1920, 1080), (3200, 1800));
        assert_eq!(padded(3440, 1440, 1920, 1080), (3440, 1936));
        // Rounded sizes are close enough.
        assert_eq!(padded(1366, 768, 1920, 1080), (1366, 768));
    }

    /// Runs `rate` against a network of `capacity(second)` kbit/s for a
    /// picture that fills whatever bitrate it gets; returns the bitrate at
    /// the end of every second.
    fn simulate(rate: &mut Rate, seconds: u32, capacity: impl Fn(u32) -> u32) -> Vec<u32> {
        let t0 = rate.changed;
        let mut waiting_kbit = 0.0;
        let mut out = Vec::new();
        for tick in 0..seconds * 10 {
            let now = t0 + Duration::from_millis(100) * tick;
            let room = f64::from(capacity(tick / 10));
            waiting_kbit = f64::max(0.0, waiting_kbit + (f64::from(rate.kbps) - room) / 10.0);
            let waiting = Duration::from_secs_f64((waiting_kbit / room).min(1.0));
            rate.update(now, waiting, rate.kbps);
            if tick % 10 == 9 {
                out.push(rate.kbps);
            }
        }
        out
    }

    #[test]
    fn the_bitrate_follows_the_network() {
        let mut rate = Rate::new(12_000, Instant::now());
        // Fine, then a third of what is needed, then fine again.
        let kbps = simulate(&mut rate, 120, |s| match s {
            10..=39 => 4_000,
            _ => 30_000,
        });
        assert!(kbps[..10].iter().all(|&k| k == 12_000), "{kbps:?}");
        assert!(kbps[18..39].iter().all(|&k| k <= 5_500), "{kbps:?}");
        assert!(kbps[30] < 4_100, "{kbps:?}");
        assert_eq!(kbps[119], 12_000, "{kbps:?}");
        // Never below the floor, whatever happens.
        let kbps = simulate(&mut Rate::new(12_000, Instant::now()), 60, |_| 100);
        assert_eq!(kbps[59], 1_200);
    }

    #[test]
    fn raises_that_fail_become_rare() {
        let mut rate = Rate::new(12_000, Instant::now());
        let kbps = simulate(&mut rate, 600, |_| 5_000);
        let raises = |k: &[u32]| k.windows(2).filter(|w| w[1] > w[0]).count();
        assert!(raises(&kbps[300..]) <= 5, "{kbps:?}");
        assert!(raises(&kbps) >= 2, "{kbps:?}");
    }

    /// At a low bitrate, x264 stays far below it however bad that looks.
    #[test]
    fn the_bitrate_comes_back_whatever_the_encoder_makes_of_it() {
        let t0 = Instant::now();
        let mut rate = Rate::new(6_000, t0);
        let at = |s| t0 + Duration::from_secs(s);
        for s in [5, 8, 11] {
            rate.update(at(s), Duration::from_millis(200), 800);
        }
        assert_eq!(rate.kbps, 600);
        let mut changes = 0;
        for s in 12..120 {
            changes += u32::from(rate.update(at(s), Duration::ZERO, 200).is_some());
        }
        assert_eq!((rate.kbps, changes), (6_000, 8));

        // Nobody knew whether the network carries this: the picture was
        // quiet. It does not, so the next attempt takes longer.
        let waiting = Duration::from_millis(200);
        assert_eq!(rate.update(at(120), waiting, 5_000), Some(3_250));
        assert_eq!(rate.patience, Rate::PATIENCE * 2);
        // It did, for some time.
        let mut s = 123;
        while rate.update(at(s), Duration::ZERO, 3_000).is_none() {
            s += 1;
        }
        for _ in 0..12 {
            s += 1;
            assert_eq!(rate.update(at(s), Duration::ZERO, 4_000), None);
        }
        assert!(rate.update(at(s + 1), waiting, 4_000).is_some());
        assert_eq!(rate.patience, Rate::PATIENCE * 2);
    }

    #[test]
    fn flv() {
        let mut file = b"FLV\x01\x01\x00\x00\x00\x09\x00\x00\x00\x00".to_vec();
        let mut tag = |kind: u8, data: &[u8]| {
            file.push(kind);
            file.extend_from_slice(&(data.len() as u32).to_be_bytes()[1..]);
            file.extend_from_slice(&[0; 7]);
            file.extend_from_slice(data);
            file.extend_from_slice(&(data.len() as u32 + 11).to_be_bytes());
        };
        tag(18, b"onMetaData");
        tag(9, &[0x17, 0, 0, 0, 0, 1, 2, 3]);
        tag(9, &[0x17, 1, 0, 0, 0, 4, 5]);
        tag(9, &[0x17, 2, 0, 0, 0]); // the end of the sequence
        let mut r = FlvReader::new(&file[..]).unwrap();
        assert!(matches!(r.next().unwrap(), Some(FlvPacket::Config(c)) if c == [1, 2, 3]));
        assert!(matches!(r.next().unwrap(), Some(FlvPacket::Frame(f)) if f == [4, 5]));
        assert!(r.next().unwrap().is_none());
        // Cut short: an error, not a frame.
        let mut r = FlvReader::new(&file[..file.len() - 25]).unwrap();
        while let Ok(Some(_)) = r.next() {}
        assert!(FlvReader::new(&b"RIFFxxxxxxxxxxxxx"[..]).is_err());
    }

    const SIZE: Size = Size {
        width: 160,
        height: 90,
    };

    /// Frames of moving noise and 10 ms pieces of sound, in real time.
    struct Screen {
        epoch: Instant,
        frames: u64,
        sounds: u64,
        end: u64,
    }

    impl PacketSource for Screen {
        fn epoch(&self) -> Option<Instant> {
            Some(self.epoch)
        }

        fn next_packet(&mut self) -> std::io::Result<Option<Packet>> {
            let (video, audio) = (self.frames * 33_333, self.sounds * 10_000);
            let due = self.epoch + Duration::from_micros(video.min(audio));
            std::thread::sleep(due.saturating_duration_since(Instant::now()));
            if self.frames >= self.end {
                return Ok(None);
            }
            if audio <= video {
                self.sounds += 1;
                return Ok(Some(Packet::new(Kind::Audio, audio, vec![1; 441 * 4])));
            }
            self.frames += 1;
            let mut x = self.frames as u32;
            let pixels: Vec<u8> = std::iter::repeat_with(|| {
                x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (x >> 24) as u8
            })
            .take((SIZE.width * SIZE.height * 4) as usize)
            .collect();
            Ok(Some(Packet::new(Kind::Video, video, pixels)))
        }
    }

    fn options(ffmpeg: PathBuf, probe: ffmpeg::Probe, encoder: Encoder) -> LiveOptions {
        let fps = Ratio::integer(30);
        LiveOptions {
            ffmpeg,
            probe,
            video_in: RawVideoSpec {
                size: SIZE,
                fps,
                pix_fmt: "bgr0".into(),
            },
            video_out: VideoPlan {
                codec: VideoCodec::H264,
                encoder,
                profile: Profile::High,
                width: SIZE.width,
                height: SIZE.height,
                fps,
                bitrate_kbps: 2_000,
                gop: 15,
            },
            audio: Some(RawAudioSpec {
                sample_rate: 44_100,
                channels: 2,
            }),
        }
    }

    fn open(ffmpeg: PathBuf, probe: ffmpeg::Probe, encoder: Encoder, end: u64) -> LiveInput {
        let opts = options(ffmpeg, probe, encoder);
        let screen = Screen {
            epoch: Instant::now(),
            frames: 0,
            sounds: 0,
            end,
        };
        let encoder = LiveEncoder::start(opts, Stop::new()).unwrap();
        LiveInput::new(encoder, Box::new(screen), Arc::default()).unwrap()
    }

    /// Everything until the end; `each` sees every frame.
    fn collect(
        mut input: LiveInput,
        mut each: impl FnMut(&mut LiveInput, &EncodedFrame),
    ) -> (Vec<EncodedFrame>, Vec<EncodedFrame>) {
        let (mut video, mut audio) = (Vec::new(), Vec::new());
        while let Some(f) = input.next_frame().unwrap() {
            each(&mut input, &f);
            match f.track {
                TrackKind::Video => video.push(f),
                TrackKind::Audio => audio.push(f),
            }
        }
        assert!(video[0].keyframe);
        assert!(
            video.windows(2).all(|w| w[1].pts > w[0].pts),
            "video goes back in time"
        );
        assert!(
            audio.windows(2).all(|w| w[1].pts == w[0].pts + 352),
            "the sound has gaps"
        );
        (video, audio)
    }

    /// The profile and the constraints in the decoder configuration.
    #[test]
    fn a_simple_decoder_gets_constrained_baseline() {
        let Some((bin, probe)) = real_ffmpeg() else {
            return;
        };
        for (profile, bytes) in [
            (Profile::High, [100, 0]),
            (Profile::ConstrainedBaseline, [66, 0xc0]),
        ] {
            let mut opts = options(bin.clone(), probe.clone(), Encoder::X264);
            opts.video_out.profile = profile;
            let encoder = LiveEncoder::start(opts, Stop::new()).unwrap();
            assert_eq!(encoder.video.avcc[1..3], bytes);
        }
    }

    /// What `media::capture` fits and converts goes through as it is.
    #[test]
    fn captured_frames_keep_their_colors() {
        use std::io::Write;
        let Some((bin, probe)) = real_ffmpeg() else {
            return;
        };
        let input = RawVideoSpec {
            size: SIZE,
            fps: Ratio::integer(30),
            pix_fmt: "nv12".into(),
        };
        let out = VideoPlan {
            codec: VideoCodec::H264,
            encoder: Encoder::X264,
            profile: Profile::High,
            width: SIZE.width,
            height: SIZE.height,
            fps: input.fps,
            bitrate_kbps: 2_000,
            gop: 15,
        };
        assert!(available(Encoder::X264, &probe));
        let args = arguments(&Engine::X264(0), &input, &out, 2_000);
        let (mut encoder, mut stdin) = Process::spawn_fed(&bin, &args, Level::Warn).unwrap();
        // Red in BT.709.
        let pixels = (SIZE.width * SIZE.height) as usize;
        let mut frame = vec![63; pixels];
        frame.extend([102, 240].repeat(pixels / 4));
        stdin.write_all(&frame).unwrap();
        drop(stdin);
        let shown = ffmpeg::command(&bin)
            .args(["-v", "error", "-i", "pipe:0", "-f", "rawvideo"])
            .args(["-pix_fmt", "yuv420p", "pipe:1"])
            .stdin(encoder.take_stdout().unwrap())
            .output()
            .unwrap();
        for (at, value) in [(0, 63u8), (pixels, 102), (pixels * 5 / 4, 240)] {
            let got = shown.stdout[at];
            assert!(got.abs_diff(value) <= 2, "{got} instead of {value}");
        }
    }

    fn parameter_sets_of(f: &EncodedFrame) -> Vec<Vec<u8>> {
        h264::avcc_nals(&f.data, 4)
            .map(|n| n.unwrap().to_vec())
            .filter(|n| matches!(n[0] & 0x1f, 7 | 8))
            .collect()
    }

    #[test]
    fn frames_keep_their_capture_times() {
        let Some((bin, probe)) = real_ffmpeg() else {
            return;
        };
        let input = open(bin, probe, Encoder::X264, 45);
        assert_eq!(input.info().video.width, SIZE.width);
        let epoch = input.epoch().unwrap();
        let mut latest = Duration::ZERO;
        let (video, audio) = collect(input, |_, f| {
            if f.track == TrackKind::Video {
                let at = epoch + Duration::from_micros(f.pts * 100 / 9);
                latest = latest.max(at.elapsed());
            }
        });
        // Every pts is one the screen gave.
        for f in &video {
            let us = f.pts as f64 * 100.0 / 9.0;
            let n = (us / 33_333.0).round();
            assert!((us - n * 33_333.0).abs() < 20.0, "{us}");
        }
        assert!(video.len() > 15, "{}", video.len());
        assert!(audio.len() > 60, "{}", audio.len());
        assert!(video
            .iter()
            .filter(|f| f.keyframe)
            .all(|f| parameter_sets_of(f).len() == 2));
        assert!(latest < Duration::from_secs(1), "{latest:?}");
    }

    #[test]
    fn a_congested_network_gets_a_lower_bitrate_without_a_break() {
        let Some((bin, probe)) = real_ffmpeg() else {
            return;
        };
        let input = open(bin, probe, Encoder::X264, 200);
        let mut n = 0;
        let mut sizes = [(0, 0); 2];
        let mut lowered = [false; 2];
        let (video, _) = collect(input, |input, f| {
            // Congested until the bitrate went down.
            let now = lock(&input.live.state.0).waiting;
            n += u32::from(f.track == TrackKind::Video);
            let waiting = if (60..100).contains(&n) { 150 } else { 0 };
            if now.as_millis() != waiting {
                input.network_wait(Duration::from_millis(waiting as u64));
            }
            lowered[usize::from(n > 130)] |= input.quality_lowered();
            if f.track == TrackKind::Video {
                let s = &mut sizes[usize::from(n > 130)];
                *s = (s.0 + f.data.len(), s.1 + 1);
            }
        });
        let gap = video.windows(2).map(|w| w[1].pts - w[0].pts).max();
        assert!(gap.unwrap() < 90 * 400, "{gap:?}");
        let mean = sizes.map(|(bytes, n)| bytes / n.max(1));
        assert!(mean[1] * 10 < mean[0] * 8, "{mean:?}");
        assert!(lowered[1]);
    }

    /// An ffmpeg whose `h264_qsv` encodes until `trouble` (a shell command
    /// with the encoder's process in `$pid`) strikes.
    #[cfg(unix)]
    struct BrokenHardware {
        dir: PathBuf,
        probe: ffmpeg::Probe,
    }

    #[cfg(unix)]
    impl BrokenHardware {
        fn new(name: &str, trouble: &str) -> Option<BrokenHardware> {
            use std::os::unix::fs::PermissionsExt;
            let (bin, mut probe) = real_ffmpeg()?;
            probe.encoders.insert("h264_qsv".into());
            let dir =
                std::env::temp_dir().join(format!("crabplay-live-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            // `exec` keeps the encoder the process that gets killed.
            let script = format!(
                "#!/bin/sh\ncase \"$*\" in\n*h264_qsv*)\n  pid=$$; ({trouble}) >&- 2>&- <&- &\n  \
                 exec {bin} -loglevel error \
                 -f rawvideo -pixel_format bgr0 -video_size 160x90 -framerate 30 -i pipe:0 \
                 -vf format=yuv420p -fps_mode passthrough -c:v libx264 -tune zerolatency \
                 -forced-idr 1 -force_key_frames 'expr:lt(n,2)' -f flv -flush_packets 1 pipe:1;;\n\
                 *) exec {bin} \"$@\";;\nesac\n",
                bin = bin.display()
            );
            let me = BrokenHardware { dir, probe };
            std::fs::write(me.ffmpeg(), script).unwrap();
            let mode = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(me.ffmpeg(), mode).unwrap();
            Some(me)
        }

        fn ffmpeg(&self) -> PathBuf {
            self.dir.join("ffmpeg")
        }

        /// Shares a screen with it for `frames`; x264 has to take over.
        fn share(&self, frames: u64) {
            let input = open(self.ffmpeg(), self.probe.clone(), Encoder::Qsv, frames);
            let engine = input.describe();
            assert!(engine.contains("h264_qsv"), "{engine}");
            let (video, _) = collect(input, |_, _| {});
            let end = video.last().unwrap().pts;
            assert!(end > 3_000 * (frames - 15), "it stopped at {end}");
            let mut configs: Vec<_> = video
                .iter()
                .filter(|f| f.keyframe)
                .map(parameter_sets_of)
                .collect();
            configs.dedup();
            assert_eq!(configs.len(), 2);
        }
    }

    #[cfg(unix)]
    impl Drop for BrokenHardware {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[cfg(unix)]
    #[test]
    fn x264_takes_over_from_a_hardware_encoder_that_dies() {
        if let Some(gpu) = BrokenHardware::new("dies", "sleep 1.2; kill -9 $pid") {
            gpu.share(90);
        }
    }

    #[cfg(unix)]
    #[test]
    fn x264_takes_over_from_a_hardware_encoder_that_hangs() {
        if let Some(gpu) = BrokenHardware::new("hangs", "sleep 1.2; kill -STOP $pid") {
            gpu.share(150);
        }
    }

    /// ffmpeg reports an encoder it cannot open, but waits for more input.
    #[test]
    fn hardware_that_does_not_work_is_skipped_at_once() {
        let Some((bin, probe)) = real_ffmpeg() else {
            return;
        };
        if !probe.has_encoder("h264_nvenc") || std::path::Path::new("/dev/nvidiactl").exists() {
            return;
        }
        let t0 = Instant::now();
        let input = open(bin, probe, Encoder::Nvenc, 15);
        assert!(t0.elapsed() < START_TIMEOUT, "{:?}", t0.elapsed());
        assert!(input.describe().contains("libx264"), "{}", input.describe());
    }
}
