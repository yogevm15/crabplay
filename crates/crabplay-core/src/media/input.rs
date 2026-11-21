//! Media inputs: where the session's frames come from.
//!
//! An [`Input`] yields the stream info the sinks start with and then
//! [`EncodedFrame`]s. Implementations:
//!
//! - [`FfmpegInput`]: ffmpeg encodes (files, URLs, capture, the test
//!   pattern, a program's raw frames through `rawin`).
//! - [`SlrwEncodedInput`]: a program sends H.264 it encoded itself (and
//!   PCM) as SLRW (`media::slrw`), with keyframes on demand through the
//!   back channel. No ffmpeg.
//! - `media::builtin::BuiltinInput`: the built-in encoder.
//!
//! The session loop is the same for all: `info()`, then `next_frame()`
//! until `None`, pushing into the fanout and calling `request_keyframe()`
//! while `Fanout::keyframe_wanted()`; then `finish()`. Every
//! implementation returns `None` soon after a stop request, also while
//! waiting for input.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
#[cfg(feature = "ffmpeg")]
use std::path::Path;
#[cfg(feature = "ffmpeg")]
use std::process::ChildStdout;
#[cfg(feature = "ffmpeg")]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex};
#[cfg(feature = "ffmpeg")]
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::error::{Error, Result};
#[cfg(feature = "ffmpeg")]
use crate::log::Level;
#[cfg(feature = "ffmpeg")]
use crate::media::ffmpeg::{self, Process, Source};
use crate::media::h264::{self, AvcConfig};
#[cfg(feature = "ffmpeg")]
use crate::media::rawin::{Forwarder, RawInput};
use crate::media::slrw::{self, Kind, Packet, SlrwReader};
#[cfg(feature = "ffmpeg")]
use crate::media::source::MediaReader;
use crate::opts::{RawAudioSpec, RawVideoSpec};
#[cfg(feature = "ffmpeg")]
use crate::types::EncodePlan;
use crate::types::{
    AudioCodec, AudioFormat, AudioInfo, Capabilities, EncodedFrame, StreamInfo, TrackKind,
    VideoCodec, VideoInfo, VIDEO_CLOCK_RATE,
};

/// How often blocking waits look at the stop flag.
pub(crate) const STOP_POLL: Duration = Duration::from_millis(50);
/// After a stop request, ffmpeg gets this long to exit by itself before
/// it is killed (it got SIGINT too).
#[cfg(feature = "ffmpeg")]
const KILL_GRACE: Duration = Duration::from_millis(300);
/// Keyframe requests to the game are at most this frequent.
pub(crate) const KEYFRAME_REQUEST_INTERVAL: Duration = Duration::from_millis(200);
/// PCM frame size for AirPlay (what the ffmpeg path produces, too).
pub const AIRPLAY_PCM_FRAME_SAMPLES: u32 = 352;
/// Audio whose pts drifts this far from its sample count resyncs.
const AUDIO_RESYNC: Duration = Duration::from_millis(50);
/// SLRW records buffered between the reader thread and the session.
const SLRW_QUEUE: usize = 64;

/// The stop condition inputs poll (Ctrl-C by default; tests use their own).
pub use crate::util::stop::Stop;

/// A source of encoded frames for the fanout.
pub trait Input: Send {
    /// Video info plus the audio track of each family in use.
    fn info(&self) -> &StreamInfo;

    /// The next frame; `None` at the end of the input or after a stop
    /// request.
    fn next_frame(&mut self) -> Result<Option<EncodedFrame>>;

    /// A sink wants a keyframe (see `Fanout::keyframe_wanted`). Returns
    /// whether this input can make one on demand; inputs rate-limit.
    fn request_keyframe(&mut self) -> bool {
        false
    }

    /// For logs: `"ffmpeg (libx264)"`, `"passthrough MP4"`, ...
    fn describe(&self) -> String;

    /// Ends the input. `clean_eof`: `next_frame` returned `None` without a
    /// stop request, so a subprocess should have exited by itself and its
    /// failure is reported; otherwise it is killed.
    fn finish(self: Box<Self>, clean_eof: bool) -> Result<()>;
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(feature = "ffmpeg")]
/// Kills ffmpeg a grace period after a stop request so the demuxer's
/// read ends.
struct Watcher {
    done: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

#[cfg(feature = "ffmpeg")]
impl Watcher {
    fn start(proc: Arc<Mutex<Process>>, stop: Stop) -> Result<Watcher> {
        let done = Arc::new(AtomicBool::new(false));
        let flag = done.clone();
        let thread = std::thread::Builder::new()
            .name("ffmpeg-watch".into())
            .spawn(move || {
                let mut stop_at = None;
                while !flag.load(Ordering::Acquire) {
                    if stop.requested() {
                        let at = *stop_at.get_or_insert_with(|| Instant::now() + KILL_GRACE);
                        if Instant::now() >= at {
                            lock(&proc).kill();
                            return;
                        }
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
            })
            .map_err(|e| Error::io("spawn ffmpeg watcher", e))?;
        Ok(Watcher {
            done,
            thread: Some(thread),
        })
    }
}

#[cfg(feature = "ffmpeg")]
impl Drop for Watcher {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(feature = "ffmpeg")]
/// ffmpeg → Matroska → [`MediaReader`].
pub struct FfmpegInput {
    proc: Arc<Mutex<Process>>,
    watcher: Option<Watcher>,
    forwarder: Option<Forwarder>,
    reader: MediaReader<ChildStdout>,
    info: StreamInfo,
    encoder: crate::types::Encoder,
    stop: Stop,
}

#[cfg(feature = "ffmpeg")]
impl FfmpegInput {
    /// Starts ffmpeg on `source` with `plan`. For SLRW raw input pass the
    /// bound [`RawInput`] (whose [`RawInput::source`] is `source`) and the
    /// game's stream.
    pub fn start(
        bin: &Path,
        probe: &ffmpeg::Probe,
        source: &Source,
        plan: &EncodePlan,
        raw: Option<(RawInput, Box<dyn Read + Send>)>,
        stop: Stop,
    ) -> Result<FfmpegInput> {
        let (loglevel, level) = if crate::log::enabled(Level::Debug) {
            ("info", Level::Debug)
        } else {
            ("warning", Level::Warn)
        };
        let inv = ffmpeg::build(source, plan, probe, loglevel)?;
        let mut proc = Process::spawn_logging(bin, &inv.args, level)?;
        let stdout = proc
            .take_stdout()
            .ok_or_else(|| Error::process("ffmpeg stdout not piped"))?;
        let proc = Arc::new(Mutex::new(proc));
        let watcher = Watcher::start(proc.clone(), stop.clone())?;
        let forwarder = raw.map(|(r, input)| r.start(input)).transpose()?;
        let reader = match MediaReader::new(stdout, &inv.tracks) {
            Ok(r) => r,
            Err(e) => return Err(lock(&proc).failure().unwrap_or(e)),
        };
        let info = reader.info().clone();
        Ok(FfmpegInput {
            proc,
            watcher: Some(watcher),
            forwarder,
            reader,
            info,
            encoder: inv.encoder,
            stop,
        })
    }
}

#[cfg(feature = "ffmpeg")]
impl Input for FfmpegInput {
    fn info(&self) -> &StreamInfo {
        &self.info
    }

    fn next_frame(&mut self) -> Result<Option<EncodedFrame>> {
        match self.reader.next_frame() {
            Ok(f) => Ok(f),
            Err(e) if self.stop.requested() => {
                debug!("demuxer after stop request: {e}");
                Ok(None)
            }
            Err(e) => Err(lock(&self.proc).failure().unwrap_or(e)),
        }
    }

    fn describe(&self) -> String {
        format!("ffmpeg ({:?})", self.encoder)
    }

    fn finish(mut self: Box<Self>, clean_eof: bool) -> Result<()> {
        drop(self.watcher.take());
        let result = {
            let mut p = lock(&self.proc);
            if clean_eof {
                p.wait().map(|_| ())
            } else {
                p.kill();
                let _ = p.wait();
                Ok(())
            }
        };
        if let Some(f) = self.forwarder.take() {
            match f.finish() {
                Ok(s) => debug!("raw input: {s:?}"),
                Err(e) => debug!("raw input: {e}"),
            }
        }
        result
    }
}

// ---------------------------------------------------------------------------
// Passthrough

// ---------------------------------------------------------------------------
// SLRW with encoded H.264

/// Whether every receiver takes the program's PCM as it is (AirPlay
/// receivers: 44.1 kHz stereo s16le, which `crate::Stream` resamples
/// to); `Err` says who does not.
pub fn pcm_accepted(
    a: &RawAudioSpec,
    sinks: &[(&str, &Capabilities)],
) -> std::result::Result<(), String> {
    let fmt = AudioFormat {
        codec: AudioCodec::Alac,
        sample_rate: a.sample_rate,
        channels: a.channels,
    };
    let refusing: Vec<&str> = sinks
        .iter()
        .filter(|(_, c)| a.sample_fmt != "s16le" || !c.accepts_audio(&fmt))
        .map(|(n, _)| *n)
        .collect();
    if refusing.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "{} cannot take the program's {} {} Hz {} ch audio; sending video only",
            refusing.join(", "),
            a.sample_fmt,
            a.sample_rate,
            a.channels
        ))
    }
}

/// Writes keyframe requests to the game (docs/slrw.md).
struct BackChannel {
    state: Arc<(Mutex<(bool, bool)>, Condvar)>,
    last: Option<Instant>,
}

impl BackChannel {
    fn start(mut out: Box<dyn Write + Send>) -> Result<BackChannel> {
        let state = Arc::new((Mutex::new((false, false)), Condvar::new()));
        let st = state.clone();
        std::thread::Builder::new()
            .name("slrw-keyframe".into())
            .spawn(move || loop {
                {
                    let (m, cv) = &*st;
                    let mut g = lock(m);
                    // (requested, shut down)
                    while !g.0 && !g.1 {
                        g = cv.wait(g).unwrap_or_else(|e| e.into_inner());
                    }
                    if g.1 {
                        return;
                    }
                    g.0 = false;
                }
                let r = out
                    .write_all(slrw::KEYFRAME_REQUEST_LINE)
                    .and_then(|()| out.flush());
                if let Err(e) = r {
                    debug!("slrw: keyframe back channel closed: {e}");
                    return;
                }
            })
            .map_err(|e| Error::io("spawn keyframe back channel", e))?;
        Ok(BackChannel { state, last: None })
    }

    fn request(&mut self) {
        let now = Instant::now();
        if self
            .last
            .is_some_and(|l| now.duration_since(l) < KEYFRAME_REQUEST_INTERVAL)
        {
            return;
        }
        self.last = Some(now);
        let (m, cv) = &*self.state;
        lock(m).0 = true;
        cv.notify_one();
    }
}

impl Drop for BackChannel {
    fn drop(&mut self) {
        let (m, cv) = &*self.state;
        lock(m).1 = true;
        cv.notify_one();
    }
}

/// Options for [`SlrwEncodedInput`].
pub struct EncodedOptions {
    pub video: RawVideoSpec,
    /// The program's PCM, if the receivers take it ([`pcm_accepted`]).
    pub audio: Option<RawAudioSpec>,
    /// Where keyframe requests go once the game enables them (stdout).
    pub back_channel: Option<Box<dyn Write + Send>>,
}

/// Encoded H.264 + PCM from a game over SLRW (docs/slrw.md).
pub struct SlrwEncodedInput {
    rx: Receiver<std::io::Result<Option<Packet>>>,
    info: StreamInfo,
    st: EncodedState,
    stop: Stop,
}

/// The program's PCM cut into the sink's frames, on a timeline of its own
/// that follows the record timestamps.
struct PcmFramer {
    /// Samples per channel per frame.
    frame: usize,
    /// PCM not yet cut into frames, and the pts (sample ticks) of its
    /// first sample.
    pcm: Vec<u8>,
    pcm_pts: Option<u64>,
}

impl PcmFramer {
    fn info(&self, a: &RawAudioSpec) -> AudioInfo {
        AudioInfo {
            codec: AudioCodec::PcmS16le,
            sample_rate: a.sample_rate,
            channels: a.channels,
            frame_samples: self.frame as u32,
            config: Vec::new(),
        }
    }

    /// Adds PCM whose first sample is due at `expected` (sample ticks).
    fn push(
        &mut self,
        payload: &[u8],
        expected: u64,
        bpf: usize,
        tolerance: u64,
        out: &mut VecDeque<EncodedFrame>,
    ) {
        let buffered = (self.pcm.len() / bpf) as u64;
        let resync = match self.pcm_pts {
            Some(start) if (start + buffered).abs_diff(expected) <= tolerance => false,
            Some(start) => {
                debug!(
                    "slrw: audio resync: expected {} got {} samples",
                    start + buffered,
                    expected
                );
                true
            }
            None => true,
        };
        if resync {
            self.pcm.clear();
            self.pcm_pts = Some(expected);
        }
        self.pcm.extend_from_slice(payload);
        let frame_bytes = self.frame * bpf;
        while self.pcm.len() >= frame_bytes {
            let chunk: Vec<u8> = self.pcm.drain(..frame_bytes).collect();
            let pts = self.pcm_pts.unwrap_or(0);
            self.pcm_pts = Some(pts + self.frame as u64);
            out.push_back(EncodedFrame {
                track: TrackKind::Audio,
                pts,
                keyframe: true,
                data: Arc::from(chunk),
            });
        }
    }
}

/// The encoded-SLRW timeline and audio paths (docs/slrw.md), shared with
/// `media::builtin`, which feeds it the access units it encodes.
pub(crate) struct EncodedState {
    video: RawVideoSpec,
    audio: Option<RawAudioSpec>,
    framer: Option<PcmFramer>,
    avcc: Option<Vec<u8>>,
    first_sps: Option<Vec<u8>>,
    /// A later SPS differed in its VUI only (logged once).
    vui_changed: bool,
    started: bool,
    origin_us: Option<u64>,
    last_video_pts: Option<u64>,
    bumped: bool,
    flag_mismatch: bool,
    dropped_before_key: u64,
    out: VecDeque<EncodedFrame>,
    back_out: Option<Box<dyn Write + Send>>,
    back: Option<BackChannel>,
    ended: bool,
}

impl SlrwEncodedInput {
    /// Starts reading `input` (the game's SLRW stream) and waits for the
    /// decoder configuration (an `h264-config` record or the first
    /// keyframe's SPS/PPS).
    pub fn open<R: Read + Send + 'static>(
        input: R,
        opts: EncodedOptions,
        stop: Stop,
    ) -> Result<Self> {
        if opts.video.pix_fmt != crate::media::slrw::ENCODED_PIX_FMT {
            return Err(Error::usage(
                "encoded SLRW input needs --raw-video WxH@FPS:h264",
            ));
        }
        let (tx, rx) = mpsc::sync_channel(SLRW_QUEUE);
        std::thread::Builder::new()
            .name("slrw-encoded".into())
            .spawn(move || {
                let mut r = SlrwReader::new(input).with_limits(slrw::MAX_H264_PAYLOAD, 16 << 20);
                loop {
                    let p = r.next_packet();
                    let last = !matches!(p, Ok(Some(_)));
                    if tx.send(p).is_err() || last {
                        return;
                    }
                }
            })
            .map_err(|e| Error::io("spawn SLRW reader", e))?;
        let mut me = SlrwEncodedInput {
            rx,
            info: StreamInfo {
                video: VideoInfo {
                    codec: VideoCodec::H264,
                    width: 0,
                    height: 0,
                    fps: opts.video.fps,
                    avcc: Vec::new(),
                },
                audio: None,
            },
            st: EncodedState::new(opts.video, opts.audio, opts.back_channel),
            stop,
        };
        while !me.st.started {
            if me.st.ended {
                return Err(Error::closed(
                    "slrw: the game's stream ended before the first keyframe",
                ));
            }
            if !me.pump()? {
                return Err(Error::closed("slrw: stopped before the first keyframe"));
            }
        }
        me.info = me.st.stream_info()?;
        Ok(me)
    }

    /// Handles one record; `false` on a stop request.
    fn pump(&mut self) -> Result<bool> {
        loop {
            if self.stop.requested() {
                return Ok(false);
            }
            match self.rx.recv_timeout(STOP_POLL) {
                Ok(Ok(Some(p))) => {
                    self.st.handle(p)?;
                    return Ok(true);
                }
                Ok(Ok(None)) | Err(RecvTimeoutError::Disconnected) => {
                    self.st.end();
                    return Ok(true);
                }
                Ok(Err(e)) if e.kind() == io::ErrorKind::InvalidData => {
                    return Err(Error::malformed(e.to_string()))
                }
                Ok(Err(e)) => return Err(Error::io("read SLRW input", e)),
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }
}

impl EncodedState {
    pub(crate) fn new(
        video: RawVideoSpec,
        audio: Option<RawAudioSpec>,
        back_out: Option<Box<dyn Write + Send>>,
    ) -> EncodedState {
        let framer = audio
            .as_ref()
            .filter(|a| a.sample_fmt == "s16le" && a.channels > 0)
            .map(|_| PcmFramer {
                frame: AIRPLAY_PCM_FRAME_SAMPLES as usize,
                pcm: Vec::new(),
                pcm_pts: None,
            });
        EncodedState {
            video,
            audio,
            framer,
            avcc: None,
            first_sps: None,
            vui_changed: false,
            started: false,
            origin_us: None,
            last_video_pts: None,
            bumped: false,
            flag_mismatch: false,
            dropped_before_key: 0,
            out: VecDeque::new(),
            back_out,
            back: None,
            ended: false,
        }
    }

    /// Fixes media time 0 (for records already relative to it).
    #[cfg(feature = "h264")]
    pub(crate) fn set_origin(&mut self, us: u64) {
        self.origin_us = Some(us);
    }

    #[cfg(feature = "h264")]
    pub(crate) fn ended(&self) -> bool {
        self.ended
    }

    /// The next frame ready for the fanout.
    #[cfg(feature = "h264")]
    pub(crate) fn pop(&mut self) -> Option<EncodedFrame> {
        self.out.pop_front()
    }

    /// The program's stream ended.
    pub(crate) fn end(&mut self) {
        self.ended = true;
    }

    pub(crate) fn stream_info(&self) -> Result<StreamInfo> {
        let avcc = self
            .avcc
            .clone()
            .ok_or_else(|| Error::malformed("slrw: no H.264 configuration"))?;
        let cfg = AvcConfig::parse(&avcc)?;
        let sps = h264::parse_sps(
            cfg.sps
                .first()
                .ok_or_else(|| Error::malformed("slrw: avcC without SPS"))?,
        )?;
        let want = &self.video.size;
        if (sps.width, sps.height) != (want.width, want.height) {
            warn!(
                "slrw: the game's H.264 is {}x{}, --raw-video says {}x{}",
                sps.width, sps.height, want.width, want.height
            );
        }
        let audio = match (&self.audio, &self.framer) {
            (Some(a), Some(f)) => Some(f.info(a)),
            _ => None,
        };
        Ok(StreamInfo {
            video: VideoInfo {
                codec: VideoCodec::H264,
                width: sps.width,
                height: sps.height,
                fps: sps.fps.unwrap_or(self.video.fps),
                avcc,
            },
            audio,
        })
    }

    fn set_config(&mut self, avcc: Vec<u8>) -> Result<()> {
        let cfg = AvcConfig::parse(&avcc)?;
        let sps = cfg.sps.first().cloned();
        if self.started {
            if sps != self.first_sps && !self.vui_only(sps.as_deref()) {
                return Err(Error::unsupported(
                    "slrw: the H.264 configuration changed mid-stream",
                ));
            }
            return Ok(());
        }
        // Validate before accepting.
        h264::parse_sps(
            sps.as_deref()
                .ok_or_else(|| Error::malformed("slrw: H.264 configuration without SPS"))?,
        )?;
        let avcc = if cfg.length_size == 4 {
            avcc
        } else {
            AvcConfig {
                length_size: 4,
                ..cfg
            }
            .to_bytes()?
        };
        self.first_sps = sps;
        self.avcc = Some(avcc);
        Ok(())
    }

    /// A new SPS that differs from the first only in its VUI (slices
    /// decode the same; receivers keep the first). Logged once.
    fn vui_only(&mut self, sps: Option<&[u8]>) -> bool {
        let same = match (sps, &self.first_sps) {
            (Some(new), Some(first)) => h264::same_decoding(first, new),
            _ => false,
        };
        if same && !self.vui_changed {
            self.vui_changed = true;
            debug!("slrw: the H.264 SPS changed in its VUI only; keeping the first");
        }
        same
    }

    pub(crate) fn handle(&mut self, p: Packet) -> Result<()> {
        match p.kind {
            Kind::End => self.end(),
            Kind::Video => {
                return Err(Error::malformed(format!(
                    "slrw: raw video record in encoded mode (--raw-video ...:{}); \
                     use a pixel format for raw frames",
                    crate::media::slrw::ENCODED_PIX_FMT
                )))
            }
            Kind::Control => {
                let flags =
                    u32::from_le_bytes([p.payload[0], p.payload[1], p.payload[2], p.payload[3]]);
                if flags & slrw::CONTROL_KEYFRAME_REQUESTS != 0 {
                    if self.back.is_none() {
                        match self.back_out.take() {
                            Some(out) => {
                                debug!("slrw: keyframe requests enabled");
                                self.back = Some(BackChannel::start(out)?);
                            }
                            None => debug!("slrw: keyframe requests unavailable"),
                        }
                    }
                } else if self.back.is_some() {
                    // Disabling drops the writer; it cannot be enabled again.
                    self.back = None;
                }
            }
            Kind::H264Config => {
                let data = &p.payload[1..];
                let avcc = match p.payload[0] {
                    slrw::CONFIG_AVCC => data.to_vec(),
                    slrw::CONFIG_ANNEX_B => {
                        let (sps, pps) = parameter_sets(h264::annexb_nals(data));
                        AvcConfig::from_parameter_sets(sps, pps)?.to_bytes()?
                    }
                    n => {
                        return Err(Error::malformed(format!(
                            "slrw: unknown h264-config format {n}"
                        )))
                    }
                };
                self.set_config(avcc)?;
            }
            Kind::H264 => self.video(p)?,
            Kind::Audio => self.audio(p)?,
        }
        Ok(())
    }

    fn video(&mut self, p: Packet) -> Result<()> {
        let flags = p.payload[0];
        let body = &p.payload[1..];
        let data = if flags & slrw::H264_ANNEX_B != 0 {
            h264::annexb_to_avcc(body)
        } else {
            for nal in h264::avcc_nals(body, 4) {
                nal.map_err(|_| {
                    Error::malformed("slrw: h264 record is not AVCC (4-byte lengths)")
                })?;
            }
            body.to_vec()
        };
        if data.is_empty() {
            return Err(Error::malformed("slrw: empty h264 access unit"));
        }
        let (sps, pps) = parameter_sets(h264::avcc_nals(&data, 4).filter_map(|n| n.ok()));
        if !sps.is_empty() && !pps.is_empty() {
            if !self.started && self.avcc.is_none() {
                self.set_config(AvcConfig::from_parameter_sets(sps, pps)?.to_bytes()?)?;
            } else if self.started
                && sps.first() != self.first_sps.as_ref()
                && !self.vui_only(sps.first().map(Vec::as_slice))
            {
                return Err(Error::unsupported(
                    "slrw: the H.264 SPS changed mid-stream (a resolution change?)",
                ));
            }
        }
        let key = h264::is_idr(&data, 4)?;
        if key != (flags & slrw::H264_KEYFRAME != 0) && !self.flag_mismatch {
            self.flag_mismatch = true;
            warn!("slrw: h264 keyframe flag does not match the access unit (IDR: {key}); using the access unit");
        }
        if !self.started {
            if !key {
                self.dropped_before_key += 1;
                return Ok(());
            }
            if self.avcc.is_none() {
                return Err(Error::malformed(
                    "slrw: first keyframe without SPS/PPS and no h264-config record",
                ));
            }
            self.started = true;
            if self.dropped_before_key > 0 {
                debug!(
                    "slrw: dropped {} frames before the first keyframe",
                    self.dropped_before_key
                );
            }
        }
        let origin = *self.origin_us.get_or_insert(p.pts_us);
        let rel = p.pts_us.saturating_sub(origin) as u128;
        let mut pts = ((rel * VIDEO_CLOCK_RATE as u128 + 500_000) / 1_000_000) as u64;
        if let Some(last) = self.last_video_pts {
            if pts <= last {
                if !self.bumped {
                    self.bumped = true;
                    warn!("slrw: h264 pts_us does not increase (B-frames?); adjusting");
                }
                pts = last + 1;
            }
        }
        self.last_video_pts = Some(pts);
        self.out.push_back(EncodedFrame {
            track: TrackKind::Video,
            pts,
            keyframe: key,
            data: Arc::from(data),
        });
        Ok(())
    }

    fn audio(&mut self, p: Packet) -> Result<()> {
        let (Some(a), Some(framer)) = (&self.audio, &mut self.framer) else {
            return Ok(());
        };
        let bpf = a.channels as usize * 2;
        if a.sample_fmt != "s16le" || bpf == 0 {
            return Ok(());
        }
        if p.payload.len() % bpf != 0 {
            return Err(Error::malformed(format!(
                "slrw: audio record of {} bytes is not a whole number of samples",
                p.payload.len()
            )));
        }
        let rate = a.sample_rate as u128;
        let origin = *self.origin_us.get_or_insert(p.pts_us);
        let expected = (p.pts_us.saturating_sub(origin) as u128 * rate / 1_000_000) as u64;
        let tolerance = (AUDIO_RESYNC.as_micros() * rate / 1_000_000) as u64;
        framer.push(&p.payload, expected, bpf, tolerance, &mut self.out);
        Ok(())
    }
}

fn parameter_sets<'a>(nals: impl Iterator<Item = &'a [u8]>) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
    let (mut sps, mut pps) = (Vec::new(), Vec::new());
    for nal in nals {
        match h264::nal_unit_type(nal) {
            Some(h264::nal_type::SPS) => sps.push(nal.to_vec()),
            Some(h264::nal_type::PPS) => pps.push(nal.to_vec()),
            _ => {}
        }
    }
    (sps, pps)
}

impl Input for SlrwEncodedInput {
    fn info(&self) -> &StreamInfo {
        &self.info
    }

    fn next_frame(&mut self) -> Result<Option<EncodedFrame>> {
        loop {
            if let Some(f) = self.st.out.pop_front() {
                return Ok(Some(f));
            }
            if self.st.ended {
                return Ok(None);
            }
            if !self.pump()? {
                return Ok(None);
            }
        }
    }

    fn request_keyframe(&mut self) -> bool {
        match &mut self.st.back {
            Some(b) => {
                b.request();
                true
            }
            None => false,
        }
    }

    fn describe(&self) -> String {
        "SLRW encoded H.264".into()
    }

    fn finish(self: Box<Self>, _clean_eof: bool) -> Result<()> {
        // The reader thread may be blocked on the game's stdin; it ends
        // with the process (like the raw forwarder).
        Ok(())
    }
}
