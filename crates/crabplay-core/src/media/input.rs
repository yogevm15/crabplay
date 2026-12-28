//! Media inputs: where the session's frames come from.
//!
//! An [`Input`] yields the stream info the sinks start with and then
//! [`EncodedFrame`]s. Implementations:
//!
//! - [`FfmpegInput`]: ffmpeg reads and encodes (files, URLs, its own
//!   capture devices);
//! - `media::live::LiveInput`: ffmpeg encodes the frames of a screen
//!   share;
//! - [`EncodedInput`]: the program sends H.264 it encoded itself;
//! - `media::builtin::BuiltinInput`: the built-in encoder, for a program's
//!   raw frames and the test pattern.

use std::collections::VecDeque;
use std::io;
#[cfg(feature = "ffmpeg")]
use std::path::{Path, PathBuf};
#[cfg(feature = "ffmpeg")]
use std::process::ChildStdout;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::Arc;
#[cfg(feature = "ffmpeg")]
use std::sync::Mutex;
#[cfg(feature = "ffmpeg")]
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::error::{Error, Result};
#[cfg(feature = "ffmpeg")]
use crate::log::Level;
#[cfg(feature = "ffmpeg")]
use crate::media::ffmpeg::{self, Invocation, Process, Source};
use crate::media::h264::{self, AvcConfig};
use crate::media::packet::{Kind, Packet, PacketSource};
#[cfg(feature = "ffmpeg")]
use crate::media::source::MediaReader;
use crate::opts::{RawAudioSpec, RawVideoSpec};
#[cfg(feature = "ffmpeg")]
use crate::types::EncodePlan;
use crate::types::{
    AudioInfo, EncodedFrame, StreamInfo, TrackKind, VideoCodec, VideoInfo, PCM_FRAME,
    VIDEO_CLOCK_RATE,
};
#[cfg(feature = "ffmpeg")]
use crate::util::time::{rescale, ticks_to_duration};

/// How often blocking waits look at the stop flag.
pub(crate) const STOP_POLL: Duration = Duration::from_millis(50);
/// After a stop request, ffmpeg gets this long to exit by itself before
/// it is killed (it got SIGINT too).
#[cfg(feature = "ffmpeg")]
const KILL_GRACE: Duration = Duration::from_millis(300);
/// Keyframe requests to an encoder are at most this frequent.
pub(crate) const KEYFRAME_REQUEST_INTERVAL: Duration = Duration::from_millis(200);
/// Audio whose pts drifts this far from its sample count resyncs.
const AUDIO_RESYNC: Duration = Duration::from_millis(50);
/// Packets buffered between the reader thread and the session.
const PACKET_QUEUE: usize = 64;

/// What the thread that reads the program's packets passes on; `None` is
/// the end.
pub(crate) type PacketEvent = io::Result<Option<Packet>>;

/// The stop condition inputs poll.
pub use crate::util::stop::Stop;

/// A source of encoded frames for the fanout.
pub trait Input: Send {
    /// The video, and the sound if there is any.
    fn info(&self) -> &StreamInfo;

    /// The next frame; `None` at the end of the input or after a stop
    /// request.
    fn next_frame(&mut self) -> Result<Option<EncodedFrame>>;

    /// Whether a sink wants a keyframe (see `Fanout::keyframe_wanted`),
    /// said with every frame; inputs that can make one rate-limit.
    fn want_keyframe(&mut self, wanted: bool) {
        let _ = wanted;
    }

    /// How long the frames wait for the slowest receiver's network, said
    /// with every frame.
    fn network_wait(&mut self, waiting: Duration) {
        let _ = waiting;
    }

    /// Whether the frames have a lower bitrate for now because of
    /// [`network_wait`](Input::network_wait).
    fn quality_lowered(&self) -> bool {
        false
    }

    /// The instant of pts 0, for inputs whose timestamps are capture
    /// times. The others are timed by when their frames come out.
    fn epoch(&self) -> Option<Instant> {
        None
    }

    /// Whether frames are made before anyone takes them: what comes while
    /// the receivers are still setting up is old by the time they are
    /// ready, and has to be read and dropped.
    fn runs_ahead(&self) -> bool {
        false
    }

    /// Goes on from `at` in the file that it reads. The timestamps go on, too:
    /// returns that of the place.
    fn restart(&mut self, at: Duration) -> Result<Duration> {
        Err(Error::usage(format!(
            "{} cannot go to {at:?}",
            self.describe()
        )))
    }

    /// For logs: `"ffmpeg (X264)"`, ...
    fn describe(&self) -> String;

    /// Ends the input. `clean_eof`: `next_frame` returned `None` without a
    /// stop request, so a subprocess should have exited by itself and its
    /// failure is reported; otherwise it is killed.
    fn finish(self: Box<Self>, clean_eof: bool) -> Result<()>;
}

#[cfg(feature = "ffmpeg")]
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

/// A running ffmpeg and what it writes.
#[cfg(feature = "ffmpeg")]
struct Run {
    proc: Arc<Mutex<Process>>,
    watcher: Option<Watcher>,
    reader: MediaReader<ChildStdout>,
}

#[cfg(feature = "ffmpeg")]
impl Run {
    fn start(bin: &Path, inv: &Invocation, stop: &Stop) -> Result<Run> {
        let mut proc = Process::spawn_logging(bin, &inv.args, stderr_level().1)?;
        let stdout = proc
            .take_stdout()
            .ok_or_else(|| Error::process("ffmpeg stdout not piped"))?;
        let proc = Arc::new(Mutex::new(proc));
        let watcher = Some(Watcher::start(proc.clone(), stop.clone())?);
        let reader = match MediaReader::new(stdout, &inv.tracks) {
            Ok(r) => r,
            Err(e) => return Err(lock(&proc).failure().unwrap_or(e)),
        };
        Ok(Run {
            proc,
            watcher,
            reader,
        })
    }

    /// See [`Input::finish`].
    fn finish(&mut self, clean_eof: bool) -> Result<()> {
        drop(self.watcher.take());
        let mut p = lock(&self.proc);
        if clean_eof {
            return p.wait().map(|_| ());
        }
        p.kill();
        let _ = p.wait();
        Ok(())
    }
}

/// How much ffmpeg says, and the level to log it at.
#[cfg(feature = "ffmpeg")]
fn stderr_level() -> (&'static str, Level) {
    match crate::log::enabled(Level::Debug) {
        true => ("info", Level::Debug),
        false => ("warning", Level::Warn),
    }
}

/// ffmpeg → Matroska → [`MediaReader`].
#[cfg(feature = "ffmpeg")]
pub struct FfmpegInput {
    run: Run,
    bin: PathBuf,
    probe: ffmpeg::Probe,
    plan: EncodePlan,
    /// What `run` reads.
    source: Source,
    /// The time at which `run` began, and that of the newest frame.
    begin: Duration,
    end: Duration,
    info: StreamInfo,
    encoder: crate::types::Encoder,
    stop: Stop,
}

#[cfg(feature = "ffmpeg")]
impl FfmpegInput {
    /// Starts ffmpeg on `source` with `plan`.
    pub fn start(
        bin: &Path,
        probe: &ffmpeg::Probe,
        source: &Source,
        plan: &EncodePlan,
        stop: Stop,
    ) -> Result<FfmpegInput> {
        let inv = ffmpeg::build(source, plan, probe, stderr_level().0)?;
        let run = Run::start(bin, &inv, &stop)?;
        Ok(FfmpegInput {
            info: run.reader.info().clone(),
            run,
            bin: bin.to_owned(),
            probe: probe.clone(),
            plan: plan.clone(),
            source: source.clone(),
            begin: Duration::ZERO,
            end: Duration::ZERO,
            encoder: inv.encoder,
            stop,
        })
    }

    /// Goes on with `source` where the timestamps are.
    fn go_on(&mut self, source: Source) -> Result<()> {
        let inv = ffmpeg::build(&source, &self.plan, &self.probe, stderr_level().0)?;
        // The last picture has its time, too.
        let fps = self.info.video.fps.as_f64();
        self.begin = self.end + Duration::from_secs_f64(1.0 / fps.max(1.0));
        self.run = Run::start(&self.bin, &inv, &self.stop)?;
        self.source = source;
        Ok(())
    }

    fn rate(&self, track: TrackKind) -> u32 {
        let audio = self.info.audio.as_ref().map(|a| a.sample_rate);
        match track {
            TrackKind::Video => VIDEO_CLOCK_RATE,
            TrackKind::Audio => audio.unwrap_or(VIDEO_CLOCK_RATE),
        }
    }
}

#[cfg(feature = "ffmpeg")]
impl Input for FfmpegInput {
    fn info(&self) -> &StreamInfo {
        &self.info
    }

    fn next_frame(&mut self) -> Result<Option<EncodedFrame>> {
        loop {
            match self.run.reader.next_frame() {
                Ok(Some(mut frame)) => {
                    let rate = self.rate(frame.track);
                    frame.pts += rescale(self.begin.as_nanos() as u64, 1_000_000_000, rate);
                    self.end = self.end.max(ticks_to_duration(frame.pts, rate));
                    return Ok(Some(frame));
                }
                Ok(None) if self.stop.requested() => return Ok(None),
                Ok(None) => {
                    let Some(next) = self.source.afterwards() else {
                        return Ok(None);
                    };
                    self.run.finish(true)?;
                    self.go_on(next)?;
                }
                Err(e) if self.stop.requested() => {
                    debug!("demuxer after stop request: {e}");
                    return Ok(None);
                }
                Err(e) => return Err(lock(&self.run.proc).failure().unwrap_or(e)),
            }
        }
    }

    fn restart(&mut self, at: Duration) -> Result<Duration> {
        self.run.finish(false)?;
        self.go_on(self.source.from(at))?;
        Ok(self.begin)
    }

    fn runs_ahead(&self) -> bool {
        // Whatever ffmpeg captures.
        matches!(self.source, Source::Args(_))
    }

    fn describe(&self) -> String {
        format!("ffmpeg ({:?})", self.encoder)
    }

    fn finish(mut self: Box<Self>, clean_eof: bool) -> Result<()> {
        self.run.finish(clean_eof)
    }
}

// ---------------------------------------------------------------------------
// The program's own H.264 and PCM

/// At most one keyframe request per [`KEYFRAME_REQUEST_INTERVAL`], as a
/// flag the encoder takes.
#[derive(Default)]
pub(crate) struct KeyframeRequests {
    pub flag: Arc<AtomicBool>,
    last: Option<Instant>,
}

impl KeyframeRequests {
    pub fn new(flag: Arc<AtomicBool>) -> KeyframeRequests {
        KeyframeRequests { flag, last: None }
    }

    pub fn want(&mut self, wanted: bool) {
        let now = Instant::now();
        let due = self
            .last
            .is_none_or(|l| now.duration_since(l) >= KEYFRAME_REQUEST_INTERVAL);
        if wanted && due {
            self.last = Some(now);
            self.flag.store(true, Ordering::Release);
        }
    }
}

/// Options for [`EncodedInput`].
pub struct EncodedOptions {
    pub video: RawVideoSpec,
    /// The program's PCM, if a receiver takes sound.
    pub audio: Option<RawAudioSpec>,
    /// Set when the program should make its next picture a keyframe.
    pub keyframe: Arc<AtomicBool>,
}

/// Encoded H.264 + PCM from the program.
pub struct EncodedInput {
    rx: Receiver<PacketEvent>,
    info: StreamInfo,
    st: EncodedState,
    /// Pictures and sound are dropped: the configuration is known, and the
    /// session does not pull yet.
    hold: Arc<AtomicBool>,
    keyframe: KeyframeRequests,
    stop: Stop,
}

/// The program's PCM cut into the session's frames, on a timeline of its own
/// that follows the packets' timestamps.
pub(crate) struct PcmTrack {
    spec: RawAudioSpec,
    /// PCM not yet cut into frames, and the pts (sample ticks) of its
    /// first sample.
    pcm: Vec<u8>,
    pcm_pts: Option<u64>,
}

impl PcmTrack {
    pub fn new(spec: RawAudioSpec) -> PcmTrack {
        PcmTrack {
            spec,
            pcm: Vec::new(),
            pcm_pts: None,
        }
    }

    /// Drops what is not cut yet; the next packet sets the time.
    fn reset(&mut self) {
        self.pcm.clear();
        self.pcm_pts = None;
    }

    pub fn info(&self) -> AudioInfo {
        AudioInfo {
            sample_rate: self.spec.sample_rate,
            channels: self.spec.channels,
        }
    }

    /// Adds a packet of PCM; `origin_us` is media time 0.
    pub fn push(
        &mut self,
        p: &Packet,
        origin_us: u64,
        out: &mut VecDeque<EncodedFrame>,
    ) -> Result<()> {
        let bpf = usize::from(self.spec.channels) * 2;
        if !p.payload.len().is_multiple_of(bpf) {
            return Err(Error::malformed(format!(
                "{} bytes of PCM are not a whole number of samples",
                p.payload.len()
            )));
        }
        let ticks = |us: u128| (us * u128::from(self.spec.sample_rate) / 1_000_000) as u64;
        let expected = ticks(p.pts_us.saturating_sub(origin_us).into());
        let next = self
            .pcm_pts
            .map(|start| start + (self.pcm.len() / bpf) as u64);
        if next.is_none_or(|n| n.abs_diff(expected) > ticks(AUDIO_RESYNC.as_micros())) {
            if let Some(n) = next {
                debug!("audio resync: expected {n} got {expected} samples");
            }
            self.pcm.clear();
            self.pcm_pts = Some(expected);
        }
        self.pcm.extend_from_slice(&p.payload);
        let samples = PCM_FRAME as usize;
        let whole = self.pcm.len() / (samples * bpf) * samples * bpf;
        let mut pts = self.pcm_pts.unwrap_or(expected);
        for chunk in self.pcm[..whole].chunks_exact(samples * bpf) {
            out.push_back(EncodedFrame {
                track: TrackKind::Audio,
                pts,
                keyframe: true,
                data: Arc::from(chunk),
            });
            pts += samples as u64;
        }
        self.pcm.drain(..whole);
        self.pcm_pts = Some(pts);
        Ok(())
    }
}

/// The timeline of encoded packets, shared with `media::builtin`, which
/// feeds it the access units it encodes.
pub(crate) struct EncodedState {
    video: RawVideoSpec,
    audio: Option<PcmTrack>,
    avcc: Option<Vec<u8>>,
    first_sps: Option<Vec<u8>>,
    /// A later SPS differed in its VUI only (logged once).
    vui_changed: bool,
    started: bool,
    /// Media time 0. Until it is known everything before the next keyframe,
    /// which sets it, is dropped.
    origin_us: Option<u64>,
    last_video_pts: Option<u64>,
    bumped: bool,
    dropped_before_key: u64,
    out: VecDeque<EncodedFrame>,
    ended: bool,
}

impl EncodedInput {
    /// Starts reading `source` and waits for the decoder configuration (a
    /// packet of its own, or the first keyframe's SPS/PPS).
    pub fn open(
        mut source: Box<dyn PacketSource>,
        opts: EncodedOptions,
        stop: Stop,
    ) -> Result<Self> {
        let (tx, rx) = mpsc::sync_channel(PACKET_QUEUE);
        let hold = Arc::new(AtomicBool::new(false));
        let held = hold.clone();
        std::thread::Builder::new()
            .name("encoded-reader".into())
            .spawn(move || loop {
                let p = source.next_packet();
                let last = !matches!(p, Ok(Some(_)));
                let config = matches!(&p, Ok(Some(p)) if matches!(p.kind, Kind::H264Config { .. }));
                if held.load(Ordering::Acquire) && !last && !config {
                    continue;
                }
                if tx.send(p).is_err() || last {
                    return;
                }
            })
            .map_err(|e| Error::io("spawn the packet reader", e))?;
        let mut me = EncodedInput {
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
            st: EncodedState::new(opts.video, opts.audio),
            hold,
            keyframe: KeyframeRequests::new(opts.keyframe),
            stop,
        };
        while !me.st.started {
            if me.st.ended {
                return Err(Error::closed(
                    "the program's stream ended before the first keyframe",
                ));
            }
            if !me.st.pump(&me.rx, &me.stop)? {
                return Err(Error::closed("stopped before the first keyframe"));
            }
        }
        me.hold.store(true, Ordering::Release);
        me.info = me.st.stream_info()?;
        Ok(me)
    }

    /// Starts the timeline, now that the receivers are ready. Setting them
    /// up takes seconds; pictures from before would stay that much late
    /// for the whole stream, so it starts with the next keyframe instead.
    fn go_live(&mut self) -> Result<()> {
        while let Ok(p) = self.rx.try_recv() {
            self.st.receive(p)?;
        }
        self.st.restart();
        self.hold.store(false, Ordering::Release);
        Ok(())
    }
}

impl EncodedState {
    pub(crate) fn new(video: RawVideoSpec, audio: Option<RawAudioSpec>) -> EncodedState {
        EncodedState {
            video,
            audio: audio.map(PcmTrack::new),
            avcc: None,
            first_sps: None,
            vui_changed: false,
            started: false,
            origin_us: None,
            last_video_pts: None,
            bumped: false,
            dropped_before_key: 0,
            out: VecDeque::new(),
            ended: false,
        }
    }

    /// Fixes media time 0 (for packets already relative to it).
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

    /// Handles the next packet of the reader thread; `false` on a stop
    /// request.
    pub(crate) fn pump(&mut self, rx: &Receiver<PacketEvent>, stop: &Stop) -> Result<bool> {
        while !stop.requested() {
            match rx.recv_timeout(STOP_POLL) {
                Ok(p) => return self.receive(p).map(|()| true),
                Err(RecvTimeoutError::Disconnected) => {
                    self.ended = true;
                    return Ok(true);
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
        Ok(false)
    }

    fn receive(&mut self, p: PacketEvent) -> Result<()> {
        match p {
            Ok(Some(p)) => self.handle(p),
            Ok(None) => {
                self.ended = true;
                Ok(())
            }
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                Err(Error::malformed(e.to_string()))
            }
            Err(e) => Err(Error::io("read the program's frames", e)),
        }
    }

    /// Forgets the timeline and what is on it, but not the configuration.
    fn restart(&mut self) {
        self.out.clear();
        self.origin_us = None;
        self.last_video_pts = None;
        if let Some(track) = &mut self.audio {
            track.reset();
        }
    }

    pub(crate) fn stream_info(&self) -> Result<StreamInfo> {
        let avcc = self
            .avcc
            .clone()
            .ok_or_else(|| Error::malformed("no H.264 configuration"))?;
        let cfg = AvcConfig::parse(&avcc)?;
        let sps = h264::parse_sps(
            cfg.sps
                .first()
                .ok_or_else(|| Error::malformed("avcC without SPS"))?,
        )?;
        let want = &self.video.size;
        if (sps.width, sps.height) != (want.width, want.height) {
            debug!(
                "the program's H.264 is {}x{}, the receivers want {}x{}",
                sps.width, sps.height, want.width, want.height
            );
        }
        Ok(StreamInfo {
            video: VideoInfo {
                codec: VideoCodec::H264,
                width: sps.width,
                height: sps.height,
                fps: sps.fps.unwrap_or(self.video.fps),
                avcc,
            },
            audio: self.audio.as_ref().map(PcmTrack::info),
        })
    }

    fn set_config(&mut self, avcc: Vec<u8>) -> Result<()> {
        let cfg = AvcConfig::parse(&avcc)?;
        let sps = cfg.sps.first().cloned();
        if self.started {
            if sps != self.first_sps && !self.vui_only(sps.as_deref()) {
                return Err(Error::unsupported(
                    "the H.264 configuration changed mid-stream",
                ));
            }
            return Ok(());
        }
        // Validate before accepting.
        h264::parse_sps(
            sps.as_deref()
                .ok_or_else(|| Error::malformed("H.264 configuration without SPS"))?,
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
            debug!("the H.264 SPS changed in its VUI only; keeping the first");
        }
        same
    }

    pub(crate) fn handle(&mut self, p: Packet) -> Result<()> {
        match p.kind {
            Kind::Video => Err(Error::usage("a raw frame in a stream of H.264")),
            Kind::H264Config { annex_b: false } => self.set_config(p.payload.to_vec()),
            Kind::H264Config { annex_b: true } => {
                let (sps, pps) = parameter_sets(h264::annexb_nals(&p.payload));
                self.set_config(AvcConfig::from_parameter_sets(sps, pps)?.to_bytes()?)
            }
            Kind::H264 { annex_b } => self.video(&p, annex_b),
            Kind::Audio => match (&mut self.audio, self.origin_us) {
                (Some(track), Some(origin)) => track.push(&p, origin, &mut self.out),
                _ => Ok(()),
            },
        }
    }

    fn video(&mut self, p: &Packet, annex_b: bool) -> Result<()> {
        let data = if annex_b {
            h264::annexb_to_avcc(&p.payload)
        } else {
            for nal in h264::avcc_nals(&p.payload, 4) {
                nal.map_err(|_| Error::malformed("the H.264 is not AVCC (4-byte lengths)"))?;
            }
            p.payload.to_vec()
        };
        if data.is_empty() {
            return Err(Error::malformed("empty H.264 access unit"));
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
                    "the H.264 SPS changed mid-stream (a resolution change?)",
                ));
            }
        }
        let key = h264::is_idr(&data, 4)?;
        let origin = match self.origin_us {
            Some(origin) => origin,
            None if key => {
                debug!(
                    "dropped {} pictures waiting for a keyframe",
                    std::mem::take(&mut self.dropped_before_key)
                );
                *self.origin_us.insert(p.pts_us)
            }
            None => {
                self.dropped_before_key += 1;
                return Ok(());
            }
        };
        if self.avcc.is_none() {
            return Err(Error::malformed(
                "the first keyframe has no SPS/PPS and no configuration came before it",
            ));
        }
        self.started = true;
        let rel = p.pts_us.saturating_sub(origin) as u128;
        let mut pts = ((rel * VIDEO_CLOCK_RATE as u128 + 500_000) / 1_000_000) as u64;
        if let Some(last) = self.last_video_pts {
            if pts <= last {
                if !self.bumped {
                    self.bumped = true;
                    warn!("H.264 timestamps do not increase (B-frames?); adjusting");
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

impl Input for EncodedInput {
    fn info(&self) -> &StreamInfo {
        &self.info
    }

    fn next_frame(&mut self) -> Result<Option<EncodedFrame>> {
        if self.hold.load(Ordering::Acquire) {
            self.go_live()?;
        }
        loop {
            if let Some(f) = self.st.out.pop_front() {
                return Ok(Some(f));
            }
            if self.st.ended {
                return Ok(None);
            }
            self.keyframe.want(self.st.origin_us.is_none());
            if !self.st.pump(&self.rx, &self.stop)? {
                return Ok(None);
            }
        }
    }

    fn want_keyframe(&mut self, wanted: bool) {
        self.keyframe.want(wanted);
    }

    fn describe(&self) -> String {
        "the program's H.264".into()
    }

    fn finish(self: Box<Self>, _clean_eof: bool) -> Result<()> {
        // The reader thread ends when the program closes its stream.
        Ok(())
    }
}

#[cfg(all(test, feature = "h264"))]
mod tests {
    use super::*;
    use crate::media::convert::Yuv420Frame;
    use crate::media::h264enc;
    use crate::opts::Size;
    use crate::util::ratio::Ratio;
    use std::sync::mpsc::SyncSender;

    impl PacketSource for Receiver<Packet> {
        fn next_packet(&mut self) -> PacketEvent {
            Ok(self.recv().ok())
        }
    }

    /// A program that encodes H.264 by itself.
    struct Program {
        encoder: h264enc::Encoder,
        out: SyncSender<Packet>,
    }

    impl Program {
        fn picture(&mut self, pts_us: u64, keyframe: bool) {
            let frame = Yuv420Frame::new(32, 32);
            let au = self.encoder.encode(&frame, keyframe).unwrap();
            let kind = Kind::H264 { annex_b: false };
            self.out.send(Packet::new(kind, pts_us, au)).unwrap();
        }

        /// 10 ms.
        fn sound(&self, pts_us: u64) {
            let pcm = vec![0; 441 * 4];
            self.out
                .send(Packet::new(Kind::Audio, pts_us, pcm))
                .unwrap();
        }
    }

    #[test]
    fn the_receivers_start_up_time_does_not_stay_as_latency() {
        // Every send waits until the reader is there to take it.
        let (out, source) = mpsc::sync_channel(0);
        let video = RawVideoSpec {
            size: Size {
                width: 32,
                height: 32,
            },
            fps: Ratio::integer(60),
            pix_fmt: crate::opts::H264_PIX_FMT.into(),
        };
        let encoder = h264enc::Encoder::new(h264enc::Config {
            width: 32,
            height: 32,
            ..Default::default()
        })
        .unwrap();
        let config = Packet::new(Kind::H264Config { annex_b: false }, 0, encoder.avcc());
        let mut program = Program { encoder, out };
        let keyframe = Arc::<AtomicBool>::default();
        let wanted = keyframe.clone();
        let (ready, start) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            program.out.send(config).unwrap();
            program.picture(1_000_000, true);
            // The receivers take five seconds to start. More than all the
            // queues hold: the program is never held up.
            for n in 1..300 {
                program.picture(1_000_000 + n * 16_667, false);
                program.sound(1_000_000 + n * 16_667);
            }
            ready.send(()).unwrap();
            while !wanted.swap(false, Ordering::AcqRel) {
                std::thread::sleep(Duration::from_millis(1));
            }
            program.picture(6_000_000, false);
            program.sound(6_000_000);
            program.picture(6_100_000, true);
            program.sound(6_100_000);
            program.picture(6_116_667, false);
        });
        let opts = EncodedOptions {
            video,
            audio: Some(RawAudioSpec {
                sample_rate: 44_100,
                channels: 2,
            }),
            keyframe,
        };
        let mut input = EncodedInput::open(Box::new(source), opts, Stop::new()).unwrap();
        assert_eq!(input.info().video.width, 32);
        start.recv().unwrap();
        let mut frames = Vec::new();
        while let Some(f) = input.next_frame().unwrap() {
            frames.push((f.track, f.pts, f.keyframe));
        }
        thread.join().unwrap();
        assert_eq!(
            frames,
            [
                (TrackKind::Video, 0, true),
                (TrackKind::Audio, 0, true),
                (TrackKind::Video, 1500, false),
            ]
        );
    }
}

#[cfg(test)]
mod encoded_tests {
    use super::*;
    use crate::opts::Size;
    use crate::util::ratio::Ratio;

    /// A phone stamps its pictures and its sound with the time since boot:
    /// the two stay aligned and no sound is lost.
    #[test]
    fn both_tracks_share_a_clock_that_starts_anywhere() {
        let mut st = EncodedState::new(
            RawVideoSpec {
                size: Size {
                    width: 1280,
                    height: 720,
                },
                fps: Ratio::integer(30),
                pix_fmt: crate::opts::H264_PIX_FMT.into(),
            },
            Some(RawAudioSpec {
                sample_rate: 44_100,
                channels: 2,
            }),
        );
        let boot_us = 100_000_000_000;
        let sps = "2742001f898a300a00b74d40434041e10084d0";
        let config = crate::util::hex::decode(&format!("00000001{sps}0000000168ce3c80")).unwrap();
        st.handle(Packet::new(Kind::H264Config { annex_b: true }, 0, config))
            .unwrap();
        let mut frames = Vec::new();
        for ms in (0..10_000).step_by(20) {
            let pts = boot_us + ms * 1000;
            let au = vec![0, 0, 0, 1, if ms == 0 { 0x65 } else { 0x61 }, 0x88, 0x80];
            st.handle(Packet::new(Kind::H264 { annex_b: true }, pts, au))
                .unwrap();
            // The sound was captured a little after the picture.
            let pcm = vec![0; 882 * 4];
            st.handle(Packet::new(Kind::Audio, pts + 5_000, pcm))
                .unwrap();
            frames.extend(st.out.drain(..));
        }
        let pts = |track| {
            let of = move |f: &&EncodedFrame| f.track == track;
            frames.iter().filter(of).map(|f| f.pts).collect::<Vec<_>>()
        };
        let video = pts(TrackKind::Video);
        assert_eq!(video.len(), 500);
        assert!(video.windows(2).all(|w| w[1] - w[0] == 1800));
        let audio = pts(TrackKind::Audio);
        assert_eq!(audio.len(), 500 * 882 / 352);
        assert_eq!(audio[0], 44_100 * 5 / 1000);
        assert!(audio.windows(2).all(|w| w[1] - w[0] == 352));
    }
}

#[cfg(all(test, feature = "ffmpeg"))]
mod ffmpeg_tests {
    use super::*;
    use crate::media::ffmpeg::tests::{plan, real_ffmpeg};

    /// Plays a film of six seconds, of which the last two are neither black
    /// nor silent, over and over, but from its fifth second on: at once, or
    /// after a while of its beginning.
    #[test]
    fn a_looped_film_starts_part_way() {
        let Some((bin, probe)) = real_ffmpeg() else {
            return;
        };
        let dir = crate::storage::tests::temp_dir("start-part-way");
        let film = dir.join("film.mp4");
        let made = ffmpeg::command(&bin)
            .args(["-v", "error", "-f", "lavfi", "-i"])
            .arg("testsrc2=s=320x180:r=25:d=6,drawbox=t=fill:c=black:enable='lt(t,4)'")
            .args(["-f", "lavfi", "-i", "sine=d=6,volume=0:enable='lt(t,4)'"])
            .args(["-c:v", "libx264", "-g", "10", "-c:a", "aac"])
            .arg(&film)
            .status();
        assert!(made.unwrap().success());
        for name in ["film.mkv", "film.ts"] {
            let copied = ffmpeg::command(&bin)
                .args(["-v", "error", "-i"])
                .arg(&film)
                .args(["-c", "copy"])
                .arg(dir.join(name))
                .status();
            assert!(copied.unwrap().success());
        }
        let fifth = Duration::from_secs(5);
        let play = |name: &str, at_once: bool| {
            let source = Source::Url {
                url: dir.join(name).into(),
                realtime: true,
                start: if at_once { fifth } else { Duration::ZERO },
                looped: true,
                mpeg: name.ends_with(".ts"),
            };
            // As a session reads it, or as fast as it is played.
            let mut plan = plan();
            plan.held_back = at_once;
            let mut input = FfmpegInput::start(&bin, &probe, &source, &plan, Stop::new()).unwrap();
            let rate = input.info().audio.as_ref().unwrap().sample_rate;
            let mut begin = Duration::ZERO;
            if !at_once {
                let mut last = Duration::ZERO;
                while last < Duration::from_secs(1) {
                    let frame = input.next_frame().unwrap().unwrap();
                    let rate = input.rate(frame.track);
                    last = last.max(ticks_to_duration(frame.pts, rate));
                }
                begin = input.restart(fifth).unwrap();
                assert!(begin > last);
            }
            // When there is something to see and to hear.
            let mut times = [Vec::new(), Vec::new()];
            let mut samples = 0;
            loop {
                let frame = input.next_frame().unwrap().unwrap();
                let (times, rate, something) = match frame.track {
                    TrackKind::Video => {
                        let something = !frame.keyframe && frame.data.len() > 3000;
                        (&mut times[0], VIDEO_CLOCK_RATE, something)
                    }
                    TrackKind::Audio => {
                        samples += frame.data.len() / 4;
                        let loud = |s: &[u8; 2]| i16::from_le_bytes(*s).unsigned_abs() > 500;
                        let something = frame.data.as_chunks().0.iter().any(loud);
                        (&mut times[1], rate, something)
                    }
                };
                let at = ticks_to_duration(frame.pts, rate).as_secs_f64() - begin.as_secs_f64();
                assert!(at > -0.001, "{name}: back in time");
                if at > 6.0 {
                    break;
                }
                if something {
                    times.push(at);
                }
            }
            Box::new(input).finish(false).unwrap();
            (times, samples as f64 / f64::from(rate))
        };
        std::thread::scope(|scope| {
            let films = ["film.mp4", "film.mkv", "film.ts"];
            let ways = |name| [(name, true), (name, false)];
            for (name, at_once) in films.into_iter().flat_map(ways) {
                let play = &play;
                scope.spawn(move || {
                    let (times, seconds) = play(name, at_once);
                    let near = |a: f64, b: f64| (a - b).abs() < 0.2;
                    assert!(near(seconds, 6.0), "{name}: {seconds} s of sound");
                    for times in times {
                        // Its end, and the same place in the next round.
                        let breaks = times.windows(2).filter(|w| w[1] - w[0] > 0.5);
                        let breaks: Vec<_> = breaks.collect();
                        let [[end, again]] = breaks[..] else {
                            panic!("{name}: {breaks:?}");
                        };
                        assert!(near(*end, 1.0) && near(*again, 5.0), "{name}: {breaks:?}");
                    }
                });
            }
        });
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
