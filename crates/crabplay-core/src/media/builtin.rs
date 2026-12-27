//! Built-in encoding without ffmpeg: a program's raw frames, or a
//! generated test pattern, converted to I420 (`media::convert`), scaled to
//! the plan size and encoded by `media::h264enc` with IDRs on demand. The
//! program's PCM goes through as it is.
//!
//! Threads: a reader takes packets from the program (or the pattern
//! generator), cuts the video down to the plan's frame rate and hands
//! frames to the encoder thread through a queue of [`VIDEO_QUEUE`]; when
//! the encoder falls behind, frames are dropped, so reading never blocks
//! on encoding. Audio packets and encoded access units meet in one channel
//! and go through [`EncodedState`], which owns the timeline.
//!
//! The test pattern: scrolling colour bars, a frame counter and the UTC
//! wallclock in milliseconds drawn with a built-in 5x7 digit font, and a
//! 1 kHz beep for the first 100 ms of every second together with a white
//! flash (for A/V sync). The wallclock is taken when the frame is made, so
//! photographing the TV next to a millisecond clock gives the end-to-end
//! latency.
//!
//! Sources: ITU-R BT.709-6 (bar colours via `media::convert`).

use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::error::{Error, Result};
use crate::media::convert::{self, PixelFormat, Yuv420Frame};
use crate::media::h264enc;
use crate::media::input::{EncodedState, Input, KeyframeRequests, PacketEvent, Stop, STOP_POLL};
use crate::media::pacer::FramePacer;
use crate::media::packet::{Buffer, Kind, Packet, PacketSource};
use crate::opts::{RawAudioSpec, RawVideoSpec, Size};
use crate::types::{EncodedFrame, StreamInfo};
use crate::util::ratio::Ratio;

/// Raw frames waiting for the encoder; more are dropped.
const VIDEO_QUEUE: usize = 2;
/// Records and access units buffered for the session.
const EVENT_QUEUE: usize = 64;

/// The output video.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoOut {
    pub size: Size,
    pub fps: Ratio,
    pub bitrate_kbps: u32,
    /// IDR interval in frames (0: only on request).
    pub gop: u32,
}

/// Options for [`BuiltinInput`].
pub struct BuiltinOptions {
    /// What the program sends.
    pub video_in: RawVideoSpec,
    pub video_out: VideoOut,
    /// The program's PCM, if a receiver takes sound.
    pub audio: Option<RawAudioSpec>,
    /// Encoder threads (0: automatic).
    pub threads: u32,
}

struct Job {
    pts_us: u64,
    data: Arc<Buffer>,
}

#[derive(Default)]
struct Counters {
    frames: AtomicU64,
    dropped_rate: AtomicU64,
    dropped_busy: AtomicU64,
    dropped_early: AtomicU64,
    encoded: AtomicU64,
    encode_us: AtomicU64,
    encode_max_us: AtomicU64,
}

/// A snapshot of [`Counters`], for tests that check what the input did
/// with every frame instead of how many frames a loaded machine managed.
#[cfg(test)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Counts {
    /// Video frames read (or generated).
    pub frames: u64,
    pub early: u64,
    pub rate: u64,
    pub busy: u64,
    pub encoded: u64,
    /// The slowest single encode.
    pub encode_max: Duration,
}

#[cfg(test)]
impl Counters {
    fn snapshot(&self) -> Counts {
        let get = |c: &AtomicU64| c.load(Ordering::SeqCst);
        Counts {
            frames: get(&self.frames),
            early: get(&self.dropped_early),
            rate: get(&self.dropped_rate),
            busy: get(&self.dropped_busy),
            encoded: get(&self.encoded),
            encode_max: Duration::from_micros(get(&self.encode_max_us)),
        }
    }
}

/// Raw frames encoded in-process.
pub struct BuiltinInput {
    rx: Receiver<PacketEvent>,
    st: EncodedState,
    info: StreamInfo,
    keyframe: KeyframeRequests,
    gate: Arc<Gate>,
    counters: Arc<Counters>,
    what: &'static str,
    stop: Stop,
}

fn invalid(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

impl BuiltinInput {
    /// The program's raw frames.
    pub fn open(source: Box<dyn PacketSource>, opts: BuiltinOptions, stop: Stop) -> Result<Self> {
        BuiltinInput::start(source, opts, "raw frames", stop)
    }

    /// The generated test pattern at the plan's size and rate, with a
    /// beep at `sample_rate` (stereo) when `audio`. `threads`: as in
    /// [`BuiltinOptions`].
    pub fn test_pattern(
        video_out: VideoOut,
        sample_rate: u32,
        audio: bool,
        threads: u32,
        stop: Stop,
    ) -> Result<Self> {
        let pattern = TestPattern::new(video_out.size, video_out.fps, sample_rate, stop.clone())?;
        let opts = BuiltinOptions {
            video_in: RawVideoSpec {
                size: video_out.size,
                fps: video_out.fps,
                pix_fmt: "yuv420p".into(),
            },
            video_out,
            audio: audio.then_some(RawAudioSpec {
                sample_rate,
                channels: 2,
            }),
            threads,
        };
        BuiltinInput::start(pattern, opts, "test pattern", stop)
    }

    fn start(
        src: impl PacketSource + 'static,
        opts: BuiltinOptions,
        what: &'static str,
        stop: Stop,
    ) -> Result<Self> {
        let fmt = PixelFormat::from_name(&opts.video_in.pix_fmt).ok_or_else(|| {
            Error::unsupported(format!(
                "the built-in encoder cannot read {:?} frames (rgba, bgra, rgb0, bgr0, \
                 rgb24, bgr24, nv12, yuv420p)",
                opts.video_in.pix_fmt
            ))
        })?;
        let out = opts.video_out;
        let enc = h264enc::Encoder::new(h264enc::Config {
            width: out.size.width,
            height: out.size.height,
            fps: out.fps,
            bitrate_kbps: out.bitrate_kbps,
            gop: out.gop,
            threads: opts.threads,
            ..h264enc::Config::default()
        })?;
        // The timeline sees the output size.
        let spec_out = RawVideoSpec {
            size: out.size,
            fps: out.fps,
            pix_fmt: crate::opts::H264_PIX_FMT.into(),
        };
        let mut st = EncodedState::new(spec_out, opts.audio.clone());
        st.set_origin(0);
        st.handle(Packet::new(
            Kind::H264Config { annex_b: false },
            0,
            enc.avcc().to_vec(),
        ))?;

        let (tx, rx) = mpsc::sync_channel(EVENT_QUEUE);
        let (job_tx, job_rx) = mpsc::sync_channel::<Job>(VIDEO_QUEUE);
        let keyframe = Arc::new(AtomicBool::new(false));
        let counters = Arc::new(Counters::default());
        let gate = Arc::new(Gate::default());
        let in_spec = opts.video_in.clone();
        {
            let (tx, keyframe, counters) = (tx.clone(), keyframe.clone(), counters.clone());
            std::thread::Builder::new()
                .name("builtin-encoder".into())
                .spawn(move || encode_loop(enc, fmt, in_spec, job_rx, tx, keyframe, counters))
                .map_err(|e| Error::io("spawn encoder thread", e))?;
        }
        {
            let (counters, gate, stop) = (counters.clone(), gate.clone(), stop.clone());
            let frame_bytes = fmt.frame_size(opts.video_in.size.width, opts.video_in.size.height);
            let pacer = FramePacer::cutting(opts.video_in.fps, out.fps);
            std::thread::Builder::new()
                .name("builtin-reader".into())
                .spawn(move || {
                    if !src.waits() || gate.wait(&stop) {
                        read_loop(src, frame_bytes, pacer, &job_tx, &tx, &counters, &gate)
                    }
                })
                .map_err(|e| Error::io("spawn the packet reader", e))?;
        }
        // The stream info is known from the encoder: no need to wait for a
        // first frame (which would then sit in a queue while the sinks
        // start, and every later frame would be that much late to the
        // sinks' clocks).
        Ok(BuiltinInput {
            rx,
            info: st.stream_info()?,
            st,
            keyframe: KeyframeRequests::new(keyframe),
            gate,
            counters,
            what,
            stop,
        })
    }

    #[cfg(test)]
    pub(crate) fn counts(&self) -> Counts {
        self.counters.snapshot()
    }
}

/// Without this a generator would wait for ever for an input that failed
/// before its first frame.
impl Drop for BuiltinInput {
    fn drop(&mut self) {
        self.gate.closed.store(true, Ordering::Release);
    }
}

/// Holds media time 0 back until the session pulls the first frame.
#[derive(Default)]
struct Gate {
    open: AtomicBool,
    /// The input is gone.
    closed: AtomicBool,
}

impl Gate {
    fn is_open(&self) -> bool {
        self.open.load(Ordering::Acquire)
    }

    /// Waits until open; `false` when that will not happen.
    fn wait(&self, stop: &Stop) -> bool {
        while !self.is_open() {
            if stop.requested() || self.closed.load(Ordering::Acquire) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        true
    }
}

/// Reader thread: packets → (rate-limited) encoder jobs and audio events.
/// Media time starts with the first packet after the gate opened.
fn read_loop(
    mut src: impl PacketSource,
    frame_bytes: usize,
    mut pacer: FramePacer,
    jobs: &SyncSender<Job>,
    events: &SyncSender<PacketEvent>,
    counters: &Counters,
    gate: &Gate,
) {
    let mut origin: Option<u64> = None;
    loop {
        let p = match src.next_packet() {
            Ok(Some(p)) => p,
            Ok(None) => break,
            Err(e) => {
                let _ = events.send(Err(e));
                break;
            }
        };
        let rel = |o: &mut Option<u64>| p.pts_us.saturating_sub(*o.get_or_insert(p.pts_us));
        match p.kind {
            Kind::Video => {
                if p.payload.len() != frame_bytes {
                    let _ = events.send(Err(invalid(format!(
                        "a video frame of {} bytes, expected {frame_bytes}",
                        p.payload.len()
                    ))));
                    break;
                }
                counters.frames.fetch_add(1, Ordering::Relaxed);
                if !gate.is_open() {
                    counters.dropped_early.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                let pts_us = rel(&mut origin);
                if pts_us < pacer.next() {
                    counters.dropped_rate.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                match jobs.try_send(Job {
                    pts_us,
                    data: p.payload,
                }) {
                    Ok(()) => pacer.keep(pts_us),
                    Err(TrySendError::Full(_)) => {
                        counters.dropped_busy.fetch_add(1, Ordering::Relaxed);
                        trace!("builtin: encoder busy; dropped a frame");
                    }
                    Err(TrySendError::Disconnected(_)) => break,
                }
            }
            Kind::Audio if !gate.is_open() => {}
            Kind::Audio => {
                let pts_us = rel(&mut origin);
                let p = Packet { pts_us, ..p };
                if events.send(Ok(Some(p))).is_err() {
                    break;
                }
            }
            _ => {
                let _ = events.send(Err(invalid("H.264 in a stream of raw frames".into())));
                break;
            }
        }
    }
    // The encoder thread ends the stream once it has drained its queue.
}

/// Encoder thread: raw frame → I420 → scaled → H.264 access unit.
fn encode_loop(
    mut enc: h264enc::Encoder,
    fmt: PixelFormat,
    spec: RawVideoSpec,
    jobs: Receiver<Job>,
    events: SyncSender<PacketEvent>,
    keyframe: Arc<AtomicBool>,
    counters: Arc<Counters>,
) {
    let (w, h) = (enc.config().width, enc.config().height);
    while let Ok(job) = jobs.recv() {
        let t0 = Instant::now();
        let r = convert::to_i420(fmt, spec.size.width, spec.size.height, &job.data)
            .and_then(|f| convert::fit(f, w, h))
            .and_then(|f| enc.encode(&f, keyframe.swap(false, Ordering::AcqRel)));
        let au = match r {
            Ok(au) => au,
            Err(e) => {
                let _ = events.send(Err(invalid(format!("builtin encoder: {e}"))));
                return;
            }
        };
        let took = t0.elapsed().as_micros() as u64;
        counters.encoded.fetch_add(1, Ordering::Relaxed);
        counters.encode_us.fetch_add(took, Ordering::Relaxed);
        counters.encode_max_us.fetch_max(took, Ordering::Relaxed);
        let p = Packet::new(Kind::H264 { annex_b: false }, job.pts_us, au);
        if events.send(Ok(Some(p))).is_err() {
            return;
        }
    }
    let _ = events.send(Ok(None));
}

impl Input for BuiltinInput {
    fn info(&self) -> &StreamInfo {
        &self.info
    }

    fn next_frame(&mut self) -> Result<Option<EncodedFrame>> {
        self.gate.open.store(true, Ordering::Release);
        loop {
            if let Some(f) = self.st.pop() {
                return Ok(Some(f));
            }
            if self.st.ended() {
                return Ok(None);
            }
            if !self.st.pump(&self.rx, &self.stop)? {
                return Ok(None);
            }
        }
    }

    fn want_keyframe(&mut self, wanted: bool) {
        self.keyframe.want(wanted);
    }

    fn describe(&self) -> String {
        format!("{} (built-in H.264 encoder)", self.what)
    }

    fn finish(self: Box<Self>, _clean_eof: bool) -> Result<()> {
        let c = &self.counters;
        let encoded = c.encoded.load(Ordering::Relaxed);
        debug!(
            "builtin: {} frames in, {} encoded ({:.1} ms each, at most {:.1}), {} dropped \
             before the start, {} for the frame rate, {} while the encoder was busy",
            c.frames.load(Ordering::Relaxed),
            encoded,
            c.encode_us.load(Ordering::Relaxed) as f64 / encoded.max(1) as f64 / 1000.0,
            c.encode_max_us.load(Ordering::Relaxed) as f64 / 1000.0,
            c.dropped_early.load(Ordering::Relaxed),
            c.dropped_rate.load(Ordering::Relaxed),
            c.dropped_busy.load(Ordering::Relaxed),
        );
        // The reader thread ends when the program closes its stream.
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Test pattern

/// 5x7 glyphs, one byte per row, bit 4 = leftmost column.
fn glyph(c: char) -> [u8; 7] {
    match c {
        '0' => [0x0e, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0e],
        '1' => [0x04, 0x0c, 0x04, 0x04, 0x04, 0x04, 0x0e],
        '2' => [0x0e, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1f],
        '3' => [0x1e, 0x01, 0x01, 0x0e, 0x01, 0x01, 0x1e],
        '4' => [0x02, 0x06, 0x0a, 0x12, 0x1f, 0x02, 0x02],
        '5' => [0x1f, 0x10, 0x1e, 0x01, 0x01, 0x11, 0x0e],
        '6' => [0x06, 0x08, 0x10, 0x1e, 0x11, 0x11, 0x0e],
        '7' => [0x1f, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0e, 0x11, 0x11, 0x0e, 0x11, 0x11, 0x0e],
        '9' => [0x0e, 0x11, 0x11, 0x0f, 0x01, 0x02, 0x0c],
        ':' => [0x00, 0x0c, 0x0c, 0x00, 0x0c, 0x0c, 0x00],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0c, 0x0c],
        '#' => [0x0a, 0x0a, 0x1f, 0x0a, 0x1f, 0x0a, 0x0a],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0e],
        'T' => [0x1f, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'C' => [0x0e, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0e],
        _ => [0; 7],
    }
}

/// Draws `text` with its top-left corner at (x, y), `scale` pixels per
/// font pixel, white on a black box one font pixel wider all around.
/// Clipped to the frame.
pub fn draw_text(f: &mut Yuv420Frame, x: usize, y: usize, scale: usize, text: &str) {
    let (w, h) = (f.width as usize, f.height as usize);
    let cols = text.chars().count() * 6;
    let (bx0, by0) = (x.saturating_sub(scale), y.saturating_sub(scale));
    let (bx1, by1) = ((x + (cols + 1) * scale).min(w), (y + 8 * scale).min(h));
    for yy in by0..by1 {
        f.y[yy * w + bx0..yy * w + bx1].fill(16);
    }
    let cw = f.chroma_width();
    for cy in by0 / 2..by1.div_ceil(2).min(f.chroma_height()) {
        let r = cy * cw;
        f.u[r + bx0 / 2..r + bx1.div_ceil(2).min(cw)].fill(128);
        f.v[r + bx0 / 2..r + bx1.div_ceil(2).min(cw)].fill(128);
    }
    for (i, c) in text.chars().enumerate() {
        let g = glyph(c);
        for (row, bits) in g.iter().enumerate() {
            for col in 0..5 {
                if bits & (0x10 >> col) == 0 {
                    continue;
                }
                let px = x + (i * 6 + col) * scale;
                let py = y + row * scale;
                for yy in py..(py + scale).min(h) {
                    if px < w {
                        f.y[yy * w + px..yy * w + (px + scale).min(w)].fill(235);
                    }
                }
            }
        }
    }
}

/// `HH:MM:SS.mmm` (UTC) for a time since the Unix epoch.
pub fn clock_text(since_epoch: Duration) -> String {
    let ms = since_epoch.as_millis() % 86_400_000;
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}

/// Generates the pattern, paced in real time.
pub struct TestPattern {
    size: Size,
    fps: Ratio,
    rate: u32,
    /// Per bar: (Y, U, V).
    bars: [(u8, u8, u8); 7],
    start: Option<Instant>,
    frames: u64,
    samples: u64,
    phase: f64,
    stop: Stop,
}

/// Samples per audio packet (10 ms).
fn audio_chunk(rate: u32) -> u64 {
    (rate / 100).max(1) as u64
}

impl TestPattern {
    pub fn new(size: Size, fps: Ratio, rate: u32, stop: Stop) -> Result<TestPattern> {
        if fps.num == 0 || fps.den == 0 || rate == 0 {
            return Err(Error::usage("test pattern: invalid frame or sample rate"));
        }
        // 75% bars (BT.709 limited range, via the converter).
        const RGB: [[u8; 3]; 7] = [
            [191, 191, 191],
            [191, 191, 0],
            [0, 191, 191],
            [0, 191, 0],
            [191, 0, 191],
            [191, 0, 0],
            [0, 0, 191],
        ];
        let mut bars = [(0, 0, 0); 7];
        for (b, rgb) in bars.iter_mut().zip(RGB) {
            let px = [rgb[0], rgb[1], rgb[2]].repeat(4);
            let f = convert::to_i420(PixelFormat::Rgb24, 2, 2, &px)?;
            *b = (f.y[0], f.u[0], f.v[0]);
        }
        Ok(TestPattern {
            size,
            fps,
            rate,
            bars,
            start: None,
            frames: 0,
            samples: 0,
            phase: 0.0,
            stop,
        })
    }

    fn video_due_us(&self) -> u64 {
        (self.frames as u128 * 1_000_000 * self.fps.den as u128 / self.fps.num as u128) as u64
    }

    /// The number of the frame on screen after `elapsed`.
    fn current_frame(&self, elapsed: Duration) -> u64 {
        (elapsed.as_micros() * self.fps.num as u128 / (self.fps.den as u128 * 1_000_000)) as u64
    }

    fn audio_due_us(&self) -> u64 {
        (self.samples as u128 * 1_000_000 / self.rate as u128) as u64
    }

    /// Frame `n` at media time `t_us`, stamped with `wall`.
    pub fn frame(&self, n: u64, t_us: u64, wall: Duration) -> Yuv420Frame {
        let (w, h) = (self.size.width as usize, self.size.height as usize);
        let mut f = Yuv420Frame::new(self.size.width, self.size.height);
        let cw = f.chroma_width();
        let bars_h = h * 3 / 5;
        let shift = (n as usize * 4) % w.max(1);
        let bar_of = |x: usize| ((x + shift) % w * 7 / w).min(6);
        // Every row of the bars is the same.
        let row: Vec<u8> = (0..w).map(|x| self.bars[bar_of(x)].0).collect();
        let (u, v): (Vec<u8>, Vec<u8>) = (0..cw)
            .map(|x| self.bars[bar_of(x * 2)])
            .map(|(_, u, v)| (u, v))
            .unzip();
        for (plane, row, rows) in [
            (&mut f.y, row, bars_h),
            (&mut f.u, u, bars_h / 2),
            (&mut f.v, v, bars_h / 2),
        ] {
            for out in plane.chunks_exact_mut(row.len()).take(rows) {
                out.copy_from_slice(&row);
            }
        }
        // A box moving along the bottom edge (motion is easy to judge).
        let bs = (h / 12).max(2);
        let period = (w.saturating_sub(bs)).max(1);
        let bx = (n as usize * 8) % period;
        for y in h.saturating_sub(bs)..h {
            f.y[y * w + bx..y * w + (bx + bs).min(w)].fill(235);
        }
        // White flash with the beep: the first 100 ms of every second.
        if t_us % 1_000_000 < 100_000 {
            let fs = (h / 6).max(2).min(w);
            for y in bars_h..(bars_h + fs).min(h) {
                f.y[y * w + w - fs..(y + 1) * w].fill(235);
            }
        }
        let scale = (w * 9 / 10 / (13 * 6)).max(1);
        let ty = bars_h + scale * 2;
        draw_text(&mut f, scale * 2, ty, scale, &clock_text(wall));
        let small = (scale / 2).max(1);
        let ms = t_us / 1000;
        let line = format!("UTC  #{n}  {}.{:03}", ms / 1000, ms % 1000);
        draw_text(&mut f, scale * 2, ty + scale * 10, small, &line);
        f
    }

    fn audio(&mut self, n: u64) -> Vec<u8> {
        let mut out = Vec::with_capacity(n as usize * 4);
        let step = 2.0 * std::f64::consts::PI * 1000.0 / self.rate as f64;
        for i in 0..n {
            let s = self.samples + i;
            let in_beep = (s % self.rate as u64) < self.rate as u64 / 10;
            let v = if in_beep {
                (self.phase.sin() * 8000.0) as i16
            } else {
                0
            };
            self.phase = (self.phase + step) % (2.0 * std::f64::consts::PI);
            out.extend_from_slice(&v.to_le_bytes());
            out.extend_from_slice(&v.to_le_bytes());
        }
        out
    }
}

impl PacketSource for TestPattern {
    fn waits(&self) -> bool {
        true
    }

    fn next_packet(&mut self) -> io::Result<Option<Packet>> {
        let start = *self.start.get_or_insert_with(Instant::now);
        // A machine too slow to draw every picture leaves some out (the
        // counter shows it), or the pattern would run in slow motion. The
        // sound has no gaps.
        self.frames = self.frames.max(self.current_frame(start.elapsed()));
        let (v, a) = (self.video_due_us(), self.audio_due_us());
        let due = v.min(a);
        loop {
            if self.stop.requested() {
                return Ok(None);
            }
            let at = start + Duration::from_micros(due);
            let now = Instant::now();
            if now >= at {
                break;
            }
            std::thread::sleep((at - now).min(STOP_POLL));
        }
        if a <= v {
            let n = audio_chunk(self.rate);
            let payload = self.audio(n);
            self.samples += n;
            return Ok(Some(Packet::new(Kind::Audio, a, payload)));
        }
        let wall = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let f = self.frame(self.frames, v, wall);
        self.frames += 1;
        Ok(Some(Packet::new(Kind::Video, v, f.to_i420())))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::media::packet::Nothing;
    use crate::types::TrackKind;

    fn never() -> crate::util::stop::Stop {
        crate::util::stop::Stop::new()
    }

    #[test]
    fn clock_and_font() {
        assert_eq!(
            clock_text(Duration::from_millis(86_400_000 + 3_723_456)),
            "01:02:03.456"
        );
        let mut f = Yuv420Frame::new(64, 20);
        draw_text(&mut f, 2, 2, 1, "0:9");
        // The leftmost column of the "0" (rows 1..5 lit).
        assert_eq!(f.y[3 * 64 + 2], 235);
        assert_eq!(f.y[2 * 64 + 2], 16);
        // Clipping never panics.
        draw_text(&mut f, 60, 15, 3, "12:34");
        draw_text(&mut f, 100, 100, 2, "1");
    }

    pub(crate) fn rgba_bars(w: u32, h: u32, n: u64) -> Vec<u8> {
        let mut buf = vec![0u8; (w * h * 4) as usize];
        for y in 0..h as u64 {
            for x in 0..w as u64 {
                let bar = ((x + n * 4) % w as u64 * 7 / w as u64) as u8;
                let i = ((y * w as u64 + x) * 4) as usize;
                buf[i..i + 4].copy_from_slice(&[bar * 36, 255 - bar * 30, (y as u8) ^ bar, 255]);
            }
        }
        buf
    }

    /// Hands out packets at their due times, like a program that renders.
    pub(crate) struct Paced {
        packets: std::collections::VecDeque<(Duration, Packet)>,
        start: Option<Instant>,
        /// When each video frame was handed out (the reader asked for it
        /// and it was due), in order.
        handed: Arc<std::sync::Mutex<Vec<Instant>>>,
    }

    impl PacketSource for Paced {
        fn next_packet(&mut self) -> io::Result<Option<Packet>> {
            let start = *self.start.get_or_insert_with(Instant::now);
            let Some((due, p)) = self.packets.pop_front() else {
                return Ok(None);
            };
            std::thread::sleep((start + due).saturating_duration_since(Instant::now()));
            if p.kind == Kind::Video {
                self.handed.lock().unwrap().push(Instant::now());
            }
            Ok(Some(p))
        }
    }

    /// Raw RGBA at 60 fps (paced), with 800 samples of PCM per frame,
    /// both at pts `5 s + i * 16.667 ms`.
    pub(crate) fn raw_stream(frames: u64, w: u32, h: u32) -> Paced {
        let packets = (0..frames)
            .flat_map(|i| {
                let due = Duration::from_micros(i * 16_667);
                let pts = 5_000_000 + i * 16_667;
                [
                    (due, Packet::new(Kind::Video, pts, rgba_bars(w, h, i))),
                    (due, Packet::new(Kind::Audio, pts, vec![1u8; 800 * 4])),
                ]
            })
            .collect();
        Paced {
            packets,
            start: None,
            handed: Arc::default(),
        }
    }

    #[test]
    fn raw_frames_encode() {
        let (w, h) = (100, 60);
        let opts = BuiltinOptions {
            video_in: RawVideoSpec {
                size: Size {
                    width: w,
                    height: h,
                },
                fps: Ratio::integer(60),
                pix_fmt: "rgba".into(),
            },
            video_out: VideoOut {
                size: Size {
                    width: 64,
                    height: 38,
                },
                fps: Ratio::integer(30),
                bitrate_kbps: 500,
                gop: 15,
            },
            audio: Some(RawAudioSpec {
                sample_rate: 48_000,
                channels: 2,
            }),
            threads: 1,
        };
        let mut input = BuiltinInput::open(Box::new(raw_stream(30, w, h)), opts, never()).unwrap();
        let info = input.info().clone();
        assert_eq!((info.video.width, info.video.height), (64, 38));
        assert_eq!(info.video.fps, Ratio::integer(30));
        assert_eq!(info.audio.unwrap().sample_rate, 48_000);
        let mut frames = Vec::new();
        while let Some(f) = input.next_frame().unwrap() {
            frames.push(f);
        }
        let video: Vec<_> = frames
            .iter()
            .filter(|f| f.track == TrackKind::Video)
            .collect();
        // Every frame is accounted for: read, then dropped before the
        // first next_frame call, cut for the frame rate, dropped while the
        // encoder was busy (how many depends on machine load), or encoded.
        let c = input.counts();
        assert_eq!(c.frames, 30, "{c:?}");
        assert_eq!(c.early + c.rate + c.busy + c.encoded, 30, "{c:?}");
        assert_eq!(video.len() as u64, c.encoded, "{c:?}");
        // Media time starts with the first packet after the gate opened:
        // this frame, or the sound of the frame that came just
        // before (one program frame, 1500 ticks, earlier).
        assert!(video[0].keyframe, "{c:?}");
        assert!([0, 1500].contains(&video[0].pts), "{} {c:?}", video[0].pts);
        // 60 fps cut to 30 fps: every other frame (33.3 ms, 3000 ticks)
        // without busy drops. After one, the next two may be closer.
        assert!(
            video
                .windows(2)
                .all(|p| p[1].pts >= p[0].pts + if c.busy == 0 { 2999 } else { 1499 }),
            "{:?}",
            video.iter().map(|f| f.pts).collect::<Vec<_>>()
        );
        assert!(c.rate <= c.encoded, "{c:?}");
        assert!(c.busy > 0 || c.encoded - c.rate <= 1, "{c:?}");
        // Audio is never dropped for the encoder: 800 samples per frame
        // from the first packet after the gate opened (the gate may open
        // between a frame and its sound), in 352-sample frames.
        let pcm = frames
            .iter()
            .filter(|f| f.track == TrackKind::Audio)
            .count() as u64;
        let kept = 30 - c.early;
        assert!(
            (kept * 800 / 352..=(kept + 1) * 800 / 352).contains(&pcm),
            "{pcm} {c:?}"
        );
        Box::new(input).finish(true).unwrap();
    }

    #[test]
    fn rejects_bad_packets() {
        let opts = |pix: &str| BuiltinOptions {
            video_in: RawVideoSpec {
                size: Size {
                    width: 16,
                    height: 16,
                },
                fps: Ratio::integer(30),
                pix_fmt: pix.into(),
            },
            video_out: VideoOut {
                size: Size {
                    width: 16,
                    height: 16,
                },
                fps: Ratio::integer(30),
                bitrate_kbps: 100,
                gop: 0,
            },
            audio: None,
            threads: 1,
        };
        let e = BuiltinInput::open(Box::new(Nothing), opts("yuyv422"), never())
            .err()
            .unwrap();
        assert!(e.to_string().contains("cannot read"), "{e}");
        // Errors in the stream surface from next_frame.
        let first = |p: Vec<Packet>, pix: &str| {
            let source = Paced {
                packets: p.into_iter().map(|p| (Duration::ZERO, p)).collect(),
                start: None,
                handed: Arc::default(),
            };
            let mut i = BuiltinInput::open(Box::new(source), opts(pix), never()).unwrap();
            i.next_frame().map(|f| f.is_some())
        };
        // A short frame.
        assert!(first(vec![Packet::new(Kind::Video, 0, vec![0; 100])], "rgba").is_err());
        // Encoded frames in raw mode.
        let au = Packet::new(Kind::H264 { annex_b: false }, 0, vec![0, 0, 0, 1, 0x65]);
        let e = first(vec![au], "rgba").unwrap_err();
        assert!(e.to_string().contains("raw frames"), "{e}");
        // Ends before any frame: just the end.
        assert!(!first(Vec::new(), "nv12").unwrap());
    }

    /// How late a frame may reach the session: it can wait for the
    /// [`VIDEO_QUEUE`] frames ahead of it and its own encode, which on a
    /// loaded machine (other builds, the debug-build encoder) takes far
    /// longer than on an idle one, plus scheduling noise. This does not
    /// hide start-up backlog: that would make frames early, not late.
    fn latency_bound(c: &Counts) -> Duration {
        Duration::from_millis(150) + c.encode_max * (VIDEO_QUEUE as u32 + 1)
    }

    /// Opens late (like a session whose sinks take a while to start) and
    /// checks that nothing generated or read before the first
    /// `next_frame` was queued up (that would add the start-up time to the
    /// latency) and that frames then come within [`latency_bound`] of
    /// their pts on the clock that starts with it. `first` is the most the
    /// first video pts can be, if there is a limit. `program`: when the program's frames were handed out
    /// ([`raw_stream`] layout); without it the source is the test pattern,
    /// which only starts generating when the session pulls. Returns the
    /// input's counts.
    fn assert_on_schedule(
        mut input: BuiltinInput,
        frames: usize,
        first: Option<u64>,
        program: Option<&std::sync::Mutex<Vec<Instant>>>,
    ) -> Counts {
        std::thread::sleep(Duration::from_millis(300));
        let go = Instant::now();
        let mut opened = None;
        let mut video = Vec::new();
        let mut ended = false;
        while video.len() < frames {
            let Some(f) = input.next_frame().unwrap() else {
                ended = true;
                break;
            };
            // The gate opened inside the first call.
            opened.get_or_insert_with(Instant::now);
            if f.track == TrackKind::Video {
                video.push((Instant::now(), f.pts));
            }
        }
        let c = input.counts();
        if ended {
            // Fewer frames only when the encoder dropped some while busy,
            // and then every one of them is accounted for.
            assert_eq!(video.len() as u64, c.encoded, "{c:?}");
            assert_eq!(c.early + c.rate + c.busy + c.encoded, c.frames, "{c:?}");
        }
        assert!(video.len() >= 2, "{c:?}");
        let late = latency_bound(&c);
        assert!(video[0].0 - go < late, "{:?} {c:?}", video[0].0 - go);
        assert!(first.is_none_or(|f| video[0].1 <= f), "{video:?}");
        let due = |pts: u64| Duration::from_micros(pts * 1000 / 90);
        match program {
            None => {
                // The pattern starts generating once the gate is open, in
                // real time: no frame can be ahead of its pts.
                for &(at, pts) in &video {
                    assert!(
                        at >= go + due(pts),
                        "pts {:?} out at {:?}",
                        due(pts),
                        at - go
                    );
                }
            }
            Some(handed) => {
                // The program sends in real time whether or not anyone reads,
                // and the reader can lag behind it (a loaded machine), so
                // timing alone cannot tell queued-up packets from caught-up
                // ones. Instead: media time starts with a packet read while
                // the gate opened, so the origin is at or after the last
                // frame handed out before `go` and at or before the first
                // one handed out after `opened`.
                let handed = handed.lock().unwrap().clone();
                let opened = opened.unwrap();
                // The first video kept is the first one after the gate
                // (frame `c.early`); the origin is that packet or the sound
                // before it.
                let origin = c.early - video[0].1 / 1500;
                let first = origin as usize;
                let before = handed.iter().rposition(|&t| t < go).unwrap_or(0);
                let after = handed
                    .iter()
                    .position(|&t| t > opened)
                    .unwrap_or(usize::MAX);
                let ms = |t: Instant| {
                    t.saturating_duration_since(go).as_secs_f64() * 1000.0
                        - go.saturating_duration_since(t).as_secs_f64() * 1000.0
                };
                assert!(
                    (before..=after).contains(&first),
                    "media time starts at program frame {origin}, handed out at {:.1} ms; \
                     frames {before} and {after} at {:.1} and {:.1} ms (gate open at {:.1}) {c:?}",
                    ms(handed[first]),
                    ms(handed[before]),
                    handed.get(after).map_or(f64::NAN, |&t| ms(t)),
                    ms(opened),
                );
                // Every frame keeps the program's timing: frame `origin + n`
                // has pts n frames, and leaves only after the program sent it.
                for &(at, pts) in &video {
                    let n = (pts as f64 / 1500.0).round() as u64;
                    let want = n * 16_667 * 90 / 1000;
                    assert!(
                        pts.abs_diff(want) <= 1,
                        "program frame {}: pts {pts}",
                        origin + n
                    );
                    let sent = handed[first + n as usize];
                    assert!(
                        at >= sent,
                        "program frame {} out {:?} before it was sent",
                        origin + n,
                        sent - at
                    );
                }
            }
        }
        for &(at, pts) in &video {
            assert!(
                at - go < due(pts) + late,
                "{:?} vs {:?}, {c:?}",
                at - go,
                due(pts)
            );
        }
        Box::new(input).finish(false).unwrap();
        c
    }

    #[test]
    fn test_pattern_starts_with_the_session() {
        let out = VideoOut {
            size: Size {
                width: 160,
                height: 90,
            },
            fps: Ratio::integer(30),
            bitrate_kbps: 500,
            gop: 30,
        };
        let input = BuiltinInput::test_pattern(out, 48_000, false, 0, never()).unwrap();
        // The first frame is number 0, or a later one on a machine that
        // is slow to start.
        let c = assert_on_schedule(input, 15, None, None);
        // The pattern made nothing before the session pulled.
        assert_eq!(c.early, 0, "{c:?}");
    }

    #[test]
    fn raw_frames_start_with_the_session() {
        let opts = BuiltinOptions {
            video_in: RawVideoSpec {
                size: Size {
                    width: 64,
                    height: 36,
                },
                fps: Ratio::integer(60),
                pix_fmt: "rgba".into(),
            },
            video_out: VideoOut {
                size: Size {
                    width: 64,
                    height: 36,
                },
                fps: Ratio::integer(60),
                bitrate_kbps: 500,
                gop: 30,
            },
            audio: None,
            threads: 1,
        };
        // 0.8 s of program frames, starting right away.
        let program = raw_stream(48, 64, 36);
        let handed = program.handed.clone();
        let input = BuiltinInput::open(Box::new(program), opts, never()).unwrap();
        // Media time starts with this frame, or with the sound of
        // the program frame before it (16.7 ms, 1500 ticks).
        let c = assert_on_schedule(input, 20, Some(1500), Some(&handed));
        // What the program sent in the 300 ms before was read and dropped.
        assert!(c.early > 0, "{c:?}");
    }

    #[test]
    fn test_pattern_runs_in_real_time() {
        let soon = Stop::new();
        let out = VideoOut {
            size: Size {
                width: 160,
                height: 90,
            },
            fps: Ratio::integer(30),
            bitrate_kbps: 500,
            gop: 30,
        };
        let mut input = BuiltinInput::test_pattern(out, 44_100, true, 0, soon.clone()).unwrap();
        // Pull until the frame at media time 0.5 s (45000 ticks) arrives.
        let t0 = Instant::now();
        let mut video = Vec::new();
        let mut audio = 0u64;
        while video.last().is_none_or(|&pts| pts < 45_000) {
            match input.next_frame().unwrap() {
                Some(f) if f.track == TrackKind::Video => video.push(f.pts),
                Some(_) => audio += 1,
                None => panic!("the pattern ended"),
            }
        }
        let elapsed = t0.elapsed();
        let c = input.counts();
        soon.request();
        // Never ahead of real time; behind only by the encoder's latency.
        assert!(elapsed + Duration::from_millis(40) >= Duration::from_millis(500));
        assert!(
            elapsed < Duration::from_millis(500) + latency_bound(&c),
            "{elapsed:?} {c:?}"
        );
        // 30 fps on the media clock, none ahead (a loaded machine leaves
        // some out).
        assert!(
            c.frames <= 1 + elapsed.as_micros() as u64 * 30 / 1_000_000,
            "{elapsed:?} {c:?}"
        );
        assert!(video.iter().all(|pts| pts % 3000 == 0), "{video:?}");
        assert!(video.windows(2).all(|p| p[1] > p[0]), "{video:?}");
        assert!(video.len() as u64 + c.busy <= c.frames, "{c:?}");
        // The beep is never dropped: 0.5 s at 44.1 kHz in 352-sample
        // frames are out before the video frame at 0.5 s.
        assert!(audio >= 22_050 / 352 - 1, "{audio}");
        assert!(input.next_frame().unwrap().is_none() || soon.requested());
        Box::new(input).finish(false).unwrap();
    }

    #[test]
    fn a_slow_machine_skips_pictures_but_no_sound() {
        let size = Size {
            width: 32,
            height: 32,
        };
        let mut p = TestPattern::new(size, Ratio::integer(30), 48_000, never()).unwrap();
        // One second behind.
        p.start = Instant::now().checked_sub(Duration::from_secs(1));
        let mut sound = Vec::new();
        let video = loop {
            let packet = p.next_packet().unwrap().unwrap();
            match packet.kind {
                Kind::Audio => sound.push(packet.pts_us),
                _ => break packet.pts_us,
            }
        };
        assert!(video >= 999_000, "{video}");
        assert_eq!(sound[0], 0);
        assert!(sound.windows(2).all(|w| w[1] == w[0] + 10_000), "{sound:?}");
        assert!(sound.last().unwrap() + 10_000 > video);
    }

    /// The threads hold on to the counters.
    #[test]
    fn an_input_that_never_started_leaves_no_threads() {
        let out = VideoOut {
            size: Size {
                width: 32,
                height: 32,
            },
            fps: Ratio::integer(30),
            bitrate_kbps: 100,
            gop: 0,
        };
        let input = BuiltinInput::test_pattern(out, 48_000, true, 0, never()).unwrap();
        let counters = Arc::downgrade(&input.counters);
        drop(input);
        let until = Instant::now() + Duration::from_secs(20);
        while counters.strong_count() > 0 {
            assert!(Instant::now() < until, "a thread is still running");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn pattern_frames_and_beep() {
        let mut p = TestPattern::new(
            Size {
                width: 320,
                height: 180,
            },
            Ratio::integer(30),
            48_000,
            never(),
        )
        .unwrap();
        let f = p.frame(3, 50_000, Duration::from_millis(1234));
        assert_eq!(f.y.len(), 320 * 180);
        // Bars down to 3/5 of the height, in every plane.
        assert_eq!(f.y[..320], f.y[107 * 320..108 * 320]);
        assert_eq!(f.u[..160], f.u[53 * 160..54 * 160]);
        assert_ne!(f.u[..160], [128; 160]);
        assert_ne!(f.v[..160], [128; 160]);
        // Beep in the first 100 ms, silence after.
        let a = p.audio(480);
        assert!(a.as_chunks::<4>().0.iter().any(|s| s[0] != 0 || s[1] != 0));
        p.samples = 4800;
        let a = p.audio(480);
        assert!(a.iter().all(|&b| b == 0));
    }
}

#[cfg(test)]
mod preview {
    use super::*;

    /// Writes one pattern frame as raw I420 to `$CRABPLAY_PATTERN_OUT`.
    #[test]
    #[ignore = "writes a preview frame"]
    fn pattern_preview() {
        let out = std::env::var("CRABPLAY_PATTERN_OUT").expect("CRABPLAY_PATTERN_OUT");
        let p = TestPattern::new(
            Size {
                width: 1280,
                height: 720,
            },
            Ratio::integer(30),
            48_000,
            Stop::new(),
        )
        .unwrap();
        let wall = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        std::fs::write(out, p.frame(42, 1_040_000, wall).to_i420()).unwrap();
    }
}
