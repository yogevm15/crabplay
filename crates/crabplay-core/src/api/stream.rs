//! [`Stream`]: a program's own frames and sound, in process.
//!
//! The writers queue packets that the session reads: raw
//! frames go to the built-in H.264 encoder (keyframes on demand), the
//! program's own H.264 is passed through. Writing never blocks: a frame
//! the encoder has no room for is dropped and reported as
//! [`Written::Dropped`].

use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use super::options::{Options, PixelFormat, VideoSpec};
use super::session::{ReceiverInfo, Session, SessionState, Stopper};
use crate::error::{Error, Result};
use crate::events::{EndInfo, Event, Started, Stats};
use crate::media::pacer::FramePacer;
use crate::media::packet::{Buffer, Kind, Packet, PacketSource, Pool};
use crate::opts::InputSpec;
use crate::session::Frames;
use crate::util::ratio::Ratio;

/// Raw frames (or access units) waiting for the session; more are
/// dropped. The encoder keeps a queue of its own.
const VIDEO_QUEUE: usize = 2;
/// Access units of the program's own H.264 waiting; more are dropped.
const H264_QUEUE: usize = 8;
/// PCM waiting, in bytes; more is dropped.
const AUDIO_QUEUE_BYTES: usize = 4 << 20;

/// What became of a frame.
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Written {
    /// It goes to the receivers.
    Queued,
    /// It was dropped: the receivers are not connected yet, the encoder
    /// is busy, or it came sooner than the stream's frame rate.
    Dropped,
}

/// A raw frame whose rows are `stride` bytes apart (a GPU readback's
/// padded rows, a sub-rectangle of a larger buffer), optionally stored
/// bottom row first (OpenGL's `glReadPixels`).
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct Frame<'a> {
    /// The first plane, `stride * height` bytes (the last row may be
    /// shorter).
    pub data: &'a [u8],
    /// Bytes from one row to the next.
    pub stride: usize,
    /// Rows are stored bottom to top.
    pub bottom_up: bool,
    /// The other planes of NV12 (UV) and YUV 4:2:0 (U, V) with their
    /// strides.
    pub planes: [Option<(&'a [u8], usize)>; 2],
}

impl<'a> Frame<'a> {
    /// Packed or padded rows, top to bottom.
    pub fn new(data: &'a [u8], stride: usize) -> Frame<'a> {
        Frame {
            data,
            stride,
            bottom_up: false,
            planes: [None, None],
        }
    }

    /// Rows bottom to top.
    pub fn bottom_up(mut self, bottom_up: bool) -> Frame<'a> {
        self.bottom_up = bottom_up;
        self
    }

    /// A planar frame: Y, then UV (NV12) or U and V (YUV 4:2:0), each with
    /// its stride.
    pub fn planes(planes: &[(&'a [u8], usize)]) -> Frame<'a> {
        let (data, stride) = planes.first().copied().unwrap_or((&[], 0));
        Frame {
            data,
            stride,
            bottom_up: false,
            planes: [planes.get(1).copied(), planes.get(2).copied()],
        }
    }
}

/// How [`Stream::write_h264_config`] describes the decoder configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConfigFormat {
    /// An `avcC` record (AVCDecoderConfigurationRecord).
    Avcc,
    /// Annex B NAL units with at least one SPS and one PPS.
    AnnexB,
}

/// One access unit of the program's own H.264.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct H264 {
    /// It is an IDR picture (a hint; crabplay checks the NAL units too).
    pub keyframe: bool,
    /// Start codes (Annex B); otherwise 4-byte big-endian lengths (AVCC).
    pub annex_b: bool,
    /// Presentation time; must increase (no B-frames). On the same clock as
    /// the sound: any clock with [`Stream::write_audio`], but
    /// [`Stream::elapsed`] with an [`AudioWriter`].
    pub pts: Duration,
}

impl H264 {
    /// An access unit shown at `pts`.
    pub fn new(pts: Duration, keyframe: bool, annex_b: bool) -> H264 {
        H264 {
            keyframe,
            annex_b,
            pts,
        }
    }
}

// ---------------------------------------------------------------------------
// The pipe

#[derive(Default)]
struct PipeState {
    packets: VecDeque<Packet>,
    /// Pictures and PCM bytes among them.
    video: usize,
    audio_bytes: usize,
    closed: bool,
}

/// Packets from the writers to the session's reader.
#[derive(Default)]
struct Pipe {
    state: Mutex<PipeState>,
    cv: Condvar,
    /// The raw frames' buffers.
    pool: Pool,
}

impl Pipe {
    fn lock(&self) -> MutexGuard<'_, PipeState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn push(&self, kind: Kind, pts: Duration, payload: impl Into<Buffer>) {
        let p = Packet::new(kind, micros(pts), payload);
        let mut st = self.lock();
        if st.closed {
            return;
        }
        match kind {
            Kind::Video | Kind::H264 { .. } => st.video += 1,
            Kind::Audio => st.audio_bytes += p.payload.len(),
            Kind::H264Config { .. } => {}
        }
        st.packets.push_back(p);
        drop(st);
        self.cv.notify_all();
    }

    fn close(&self) {
        self.lock().closed = true;
        self.cv.notify_all();
    }
}

struct PipeReader(Arc<Pipe>);

impl PacketSource for PipeReader {
    fn next_packet(&mut self) -> io::Result<Option<Packet>> {
        let mut st = self.0.lock();
        loop {
            if let Some(p) = st.packets.pop_front() {
                match p.kind {
                    Kind::Video | Kind::H264 { .. } => st.video -= 1,
                    Kind::Audio => st.audio_bytes -= p.payload.len(),
                    Kind::H264Config { .. } => {}
                }
                return Ok(Some(p));
            }
            if st.closed {
                return Ok(None);
            }
            st = self.0.cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
    }
}

/// A raw frame to fill in place (a GPU readback writing straight into
/// it skips a copy): from [`Stream::frame_buffer`], queued with
/// [`Stream::submit`]. Derefs to the frame's packed bytes.
pub struct FrameBuffer(Buffer);

impl std::fmt::Debug for FrameBuffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FrameBuffer")
            .field("len", &self.0.len())
            .finish()
    }
}

impl std::ops::Deref for FrameBuffer {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.0
    }
}

impl std::ops::DerefMut for FrameBuffer {
    fn deref_mut(&mut self) -> &mut [u8] {
        &mut self.0
    }
}

// ---------------------------------------------------------------------------
// The stream

/// Cuts the program's raw frames down to the stream's rate.
struct RateLimit {
    /// By the frames' timestamps.
    pts: FramePacer,
    last_pts: Duration,
    /// By when the frames were given: [`Stream::wants_frame`] has no
    /// timestamp, and the program's may be on a clock of its own.
    given: FramePacer,
}

fn micros(t: Duration) -> u64 {
    u64::try_from(t.as_micros()).unwrap_or(u64::MAX)
}

impl RateLimit {
    fn new(fps: u32) -> RateLimit {
        let pacer = FramePacer::new(Ratio::integer(fps));
        RateLimit {
            pts: pacer.clone(),
            last_pts: Duration::ZERO,
            given: pacer,
        }
    }

    /// Whether a frame given at `now` would be taken.
    fn wants(&self, now: Duration) -> bool {
        micros(now) >= self.given.next()
    }

    /// Whether the frame with `pts` is taken.
    fn accepts(&self, pts: Duration) -> Result<bool> {
        if pts < self.last_pts {
            return Err(Error::usage(format!(
                "a frame at {pts:?} after one at {:?}: the timestamps have to go forward, \
                 also when a clip starts over (Stream::elapsed does)",
                self.last_pts
            )));
        }
        Ok(micros(pts) >= self.pts.next())
    }

    /// The frame with `pts` was taken at `now`.
    fn take(&mut self, pts: Duration, now: Duration) {
        self.pts.keep(micros(pts));
        self.given.keep(micros(now));
        self.last_pts = pts;
    }
}

/// A live stream of the program's own frames and sound to the receivers
/// of its [`Options`]. Dropping it stops it: every receiver gets its
/// teardown before `drop` returns.
///
/// ```no_run
/// use std::time::Duration;
/// use crabplay_core::{Options, PixelFormat};
///
/// # fn main() -> crabplay_core::Result<()> {
/// let mut s = crabplay_core::stream(
///     Options::new().to("Living Room").video(640, 360, 30, PixelFormat::Rgba),
/// )?;
/// let frame = vec![0u8; 640 * 360 * 4];
/// for i in 0..300u64 {
///     let _ = s.write_video(&frame, Duration::from_millis(i * 1000 / 30))?;
///     std::thread::sleep(Duration::from_millis(33));
/// }
/// s.finish()?;
/// # Ok(())
/// # }
/// ```
pub struct Stream {
    session: Option<Session>,
    pipe: Arc<Pipe>,
    keyframe: Arc<AtomicBool>,
    video: VideoSpec,
    audio: Option<(u32, u8)>,
    frame_size: usize,
    rate: RateLimit,
    /// The program's H.264: drop until the next IDR.
    need_idr: bool,
    t0: Instant,
    audio_clock: Arc<AudioClock>,
    /// The PCM given converted to 44.1 kHz stereo, when it is not.
    convert: Option<Arc<Mutex<Resampler>>>,
    scratch: Vec<u8>,
}

impl std::fmt::Debug for Stream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Stream")
            .field("video", &self.video)
            .field("audio", &self.audio)
            .field("session", &self.session)
            .finish_non_exhaustive()
    }
}

/// Where [`AudioWriter`]s are on the stream clock.
struct AudioClock {
    t0: Instant,
    /// Media time of the first sample, in µs past `t0` (+1; 0: not yet).
    origin_us: AtomicU64,
    samples: AtomicU64,
}

impl Stream {
    /// Starts streaming and returns at once (state
    /// [`SessionState::Connecting`]); frames written before the receivers
    /// are connected are dropped. [`stream`](crate::stream()) waits for
    /// them instead.
    pub fn start(options: Options) -> Result<Stream> {
        let video = options.video.ok_or_else(|| {
            Error::usage("a stream needs Options::video (raw frames) or Options::h264")
        })?;
        if video.width == 0 || video.height == 0 || video.fps == 0 {
            return Err(Error::usage(
                "the video size and frame rate must be positive",
            ));
        }
        if let Some((rate, ch)) = options.audio {
            if rate == 0 || ch == 0 {
                return Err(Error::usage("the audio rate and channels must be positive"));
            }
        }
        let pipe = Arc::<Pipe>::default();
        let keyframe = Arc::new(AtomicBool::new(false));
        // The session gets 44.1 kHz stereo whatever the program writes.
        let convert = options
            .audio
            .and_then(|(rate, ch)| Resampler::new(rate, ch))
            .map(|r| Arc::new(Mutex::new(r)));
        let mut session_options = options.clone();
        if session_options.audio.is_some() {
            session_options.audio = Some((AIRPLAY_RATE, 2));
        }
        let mut opts = session_options.play_options(InputSpec::Frames);
        if video.format.is_some() {
            // In process, the encoder is ours: keyframes on demand.
            opts.encoder = crate::types::Encoder::Builtin;
        }
        opts.threads = options.encoder_threads;
        let frames = Frames {
            source: Box::new(PipeReader(pipe.clone())),
            keyframe: keyframe.clone(),
        };
        let session = Session::spawn(
            move |ctx| crate::session::play(opts, frames, ctx),
            options.ctx(),
            super::callback(&options),
        )?;
        let t0 = Instant::now();
        Ok(Stream {
            session: Some(session),
            pipe,
            keyframe,
            frame_size: video
                .format
                .map_or(0, |f| f.frame_size(video.width, video.height)),
            rate: RateLimit::new(video.fps),
            video,
            audio: options.audio,
            need_idr: true,
            t0,
            convert,
            audio_clock: Arc::new(AudioClock {
                t0,
                origin_us: AtomicU64::new(0),
                samples: AtomicU64::new(0),
            }),
            scratch: Vec::new(),
        })
    }

    fn session(&self) -> &Session {
        self.session.as_ref().expect("the stream's session")
    }

    /// Whether the receivers are connected (the input opens).
    fn open(&self) -> bool {
        self.session().state_handle().connected()
    }

    /// Time since the stream started: the clock of [`AudioWriter`], and
    /// one to take the timestamps of frames from.
    pub fn elapsed(&self) -> Duration {
        self.t0.elapsed()
    }

    /// Whether a frame written now would be encoded: skip the GPU readback
    /// when it would not.
    pub fn wants_frame(&self) -> bool {
        self.video.format.is_some()
            && self.open()
            && self.pipe.lock().video < VIDEO_QUEUE
            && self.rate.wants(self.elapsed())
    }

    fn raw_format(&self) -> Result<PixelFormat> {
        self.video
            .format
            .ok_or_else(|| Error::usage("this stream takes H.264 (write_h264)"))
    }

    fn accepts_video(&self, pts: Duration) -> Result<bool> {
        Ok(self.rate.accepts(pts)? && self.open() && self.pipe.lock().video < VIDEO_QUEUE)
    }

    fn queue_video(&mut self, frame: Buffer, pts: Duration) -> Written {
        self.pipe.push(Kind::Video, pts, frame);
        self.rate.take(pts, self.elapsed());
        Written::Queued
    }

    /// One raw frame in the stream's size and pixel format, rows packed.
    ///
    /// `pts` is when to show it, on the clock of the sound's timestamps.
    /// With an [`AudioWriter`] that is [`elapsed`](Stream::elapsed); else
    /// any clock will do, as long as it goes forward: a frame from before
    /// the last one is an error.
    pub fn write_video(&mut self, frame: &[u8], pts: Duration) -> Result<Written> {
        let format = self.raw_format()?;
        if frame.len() != self.frame_size {
            return Err(Error::usage(format!(
                "a {}x{} {} frame is {} bytes, not {}",
                self.video.width,
                self.video.height,
                format.as_str(),
                self.frame_size,
                frame.len()
            )));
        }
        if !self.accepts_video(pts)? {
            return Ok(Written::Dropped);
        }
        let mut buffer = self.pipe.pool.get(frame.len());
        buffer.copy_from_slice(frame);
        Ok(self.queue_video(buffer, pts))
    }

    /// One raw frame with padded rows, bottom-up rows or separate planes
    /// (see [`Frame`]); packed while copied.
    pub fn write_video_frame(&mut self, frame: Frame<'_>, pts: Duration) -> Result<Written> {
        let format = self.raw_format()?;
        if !self.accepts_video(pts)? {
            return Ok(Written::Dropped);
        }
        let mut buffer = self.pipe.pool.get(self.frame_size);
        let mut out = &mut buffer[..];
        let planes = format.planes(self.video.width as usize, self.video.height as usize);
        let sources = [
            Some((frame.data, frame.stride)),
            frame.planes[0],
            frame.planes[1],
        ];
        for (i, &(row, rows)) in planes.iter().enumerate() {
            let (data, stride) = sources[i].ok_or_else(|| {
                Error::usage(format!(
                    "a {} frame has {} planes",
                    format.as_str(),
                    planes.len()
                ))
            })?;
            if stride < row || (rows > 0 && data.len() < stride * (rows - 1) + row) {
                return Err(Error::usage(format!(
                    "plane {i}: {} bytes with stride {stride} is too small for {rows} rows of \
                     {row} bytes",
                    data.len()
                )));
            }
            for y in 0..rows {
                let src = if frame.bottom_up { rows - 1 - y } else { y };
                let (to, rest) = out.split_at_mut(row);
                to.copy_from_slice(&data[src * stride..src * stride + row]);
                out = rest;
            }
        }
        Ok(self.queue_video(buffer, pts))
    }

    /// A buffer for one packed raw frame (reused between frames) to fill
    /// and [`submit`](Stream::submit): no copy of the frame on the
    /// caller's thread.
    pub fn frame_buffer(&mut self) -> FrameBuffer {
        FrameBuffer(self.pipe.pool.get(self.frame_size))
    }

    /// Queues a filled [`FrameBuffer`] (or drops it, like
    /// [`write_video`](Stream::write_video); the buffer is reused).
    pub fn submit(&mut self, buffer: FrameBuffer, pts: Duration) -> Result<Written> {
        self.raw_format()?;
        if buffer.len() != self.frame_size {
            return Err(Error::usage("a frame buffer of another stream"));
        }
        if !self.accepts_video(pts)? {
            return Ok(Written::Dropped);
        }
        Ok(self.queue_video(buffer.0, pts))
    }

    /// One frame of `0x00RRGGBB` pixels (softbuffer, minifb): the
    /// stream's format must be [`PixelFormat::Bgr0`] on little-endian
    /// machines.
    pub fn write_video_u32(&mut self, frame: &[u32], pts: Duration) -> Result<Written> {
        let mut bytes = std::mem::take(&mut self.scratch);
        bytes.clear();
        bytes.reserve(frame.len() * 4);
        for p in frame {
            bytes.extend_from_slice(&p.to_le_bytes());
        }
        let r = self.write_video(&bytes, pts);
        self.scratch = bytes;
        r
    }

    /// Interleaved 16-bit PCM in the stream's rate and channels. `pts` is
    /// on the clock of the frames' timestamps.
    pub fn write_audio(&mut self, pcm: &[i16], pts: Duration) -> Result<()> {
        let Some((_, ch)) = self.audio else {
            return Err(Error::usage("this stream has no audio (Options::audio)"));
        };
        if !pcm.len().is_multiple_of(ch as usize) {
            return Err(Error::usage("PCM must hold whole sample frames"));
        }
        push_converted(
            &self.pipe,
            self.open(),
            self.convert.as_deref(),
            pcm.to_vec(),
            pts,
        );
        Ok(())
    }

    /// Interleaved float PCM (-1.0..1.0) in the stream's rate and
    /// channels.
    pub fn write_audio_f32(&mut self, pcm: &[f32], pts: Duration) -> Result<()> {
        let Some((_, ch)) = self.audio else {
            return Err(Error::usage("this stream has no audio (Options::audio)"));
        };
        if !pcm.len().is_multiple_of(ch as usize) {
            return Err(Error::usage("PCM must hold whole sample frames"));
        }
        let pcm: Vec<i16> = pcm.iter().map(|&s| f32_to_i16(s)).collect();
        push_converted(&self.pipe, self.open(), self.convert.as_deref(), pcm, pts);
        Ok(())
    }

    /// A writer for an audio thread: timestamps by sample count from its
    /// first write, on the stream's clock.
    pub fn audio_writer(&self) -> AudioWriter {
        AudioWriter {
            pipe: self.pipe.clone(),
            clock: self.audio_clock.clone(),
            format: self.audio,
            convert: self.convert.clone(),
            session_open: self.session().state_handle(),
        }
    }

    /// The program's own H.264: one access unit. When the session has no
    /// room for it, it and every following non-IDR picture are dropped and
    /// a keyframe is requested ([`take_keyframe_request`]).
    ///
    /// The picture on the receivers starts with the first keyframe after
    /// they are set up, a second or more after they are connected; one is
    /// requested then.
    ///
    /// [`take_keyframe_request`]: Stream::take_keyframe_request
    pub fn write_h264(&mut self, au: &[u8], h: H264) -> Result<Written> {
        if self.video.format.is_some() {
            return Err(Error::usage("this stream takes raw frames (write_video)"));
        }
        if !self.open() {
            self.need_idr = true;
            return Ok(Written::Dropped);
        }
        if self.need_idr && !h.keyframe {
            self.keyframe.store(true, Ordering::Release);
            return Ok(Written::Dropped);
        }
        if self.pipe.lock().video >= H264_QUEUE {
            self.need_idr = true;
            self.keyframe.store(true, Ordering::Release);
            return Ok(Written::Dropped);
        }
        self.need_idr = false;
        let kind = Kind::H264 { annex_b: h.annex_b };
        self.pipe.push(kind, h.pts, au.to_vec());
        Ok(Written::Queued)
    }

    /// The decoder configuration (SPS/PPS), when the access units do not
    /// carry it in band before each IDR.
    pub fn write_h264_config(&mut self, config: &[u8], format: ConfigFormat) -> Result<()> {
        if self.video.format.is_some() {
            return Err(Error::usage("this stream takes raw frames (write_video)"));
        }
        let annex_b = format == ConfigFormat::AnnexB;
        self.pipe.push(
            Kind::H264Config { annex_b },
            Duration::ZERO,
            config.to_vec(),
        );
        Ok(())
    }

    /// Whether a receiver asked for a keyframe since the last call (the
    /// program's own H.264): make the next picture an IDR.
    pub fn take_keyframe_request(&self) -> bool {
        self.keyframe.swap(false, Ordering::AcqRel)
    }

    /// Where the session is.
    pub fn state(&self) -> SessionState {
        self.session().state()
    }

    /// The events since the last call (at most the latest 256).
    pub fn poll_events(&mut self) -> Vec<Event> {
        self.session
            .as_mut()
            .map(Session::poll_events)
            .unwrap_or_default()
    }

    /// Every receiver's latest state.
    pub fn receivers(&self) -> Vec<ReceiverInfo> {
        self.session().receivers()
    }

    /// The latest counters.
    pub fn stats(&self) -> Option<Stats> {
        self.session().stats()
    }

    /// The plan, once streaming started.
    pub fn started(&self) -> Option<Started> {
        self.session().started()
    }

    /// A handle that stops the stream from another thread.
    pub fn stopper(&self) -> Stopper {
        self.session().stopper()
    }

    pub(crate) fn wait_connected(&mut self) -> Result<()> {
        match &mut self.session {
            Some(s) => s.wait_connected(),
            None => Err(Error::closed("the stream was stopped")),
        }
    }

    /// Stops now: every receiver gets its TEARDOWN/STOP.
    pub fn stop(mut self) -> Result<EndInfo> {
        self.pipe.close();
        self.session.take().map_or_else(
            || Err(Error::closed("the stream was stopped")),
            Session::stop,
        )
    }

    /// Ends the stream: what is queued plays out, then teardown.
    pub fn finish(mut self) -> Result<EndInfo> {
        self.pipe.close();
        self.session.take().map_or_else(
            || Err(Error::closed("the stream was stopped")),
            Session::wait,
        )
    }

    /// Waits until the session ends by itself (every receiver left).
    pub fn wait(mut self) -> Result<EndInfo> {
        self.session.take().map_or_else(
            || Err(Error::closed("the stream was stopped")),
            Session::wait,
        )
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.pipe.close();
        drop(self.session.take());
    }
}

/// -1.0..1.0 to s16: negative samples scale by 32768, positive ones by
/// 32767.
pub(crate) fn f32_to_i16(s: f32) -> i16 {
    let s = if s.is_nan() { 0.0 } else { s.clamp(-1.0, 1.0) };
    (if s < 0.0 { s * 32768.0 } else { s * 32767.0 }).round() as i16
}

/// AirPlay's audio format: everything a stream is given becomes this.
pub(crate) const AIRPLAY_RATE: u32 = 44_100;

/// Streaming conversion of interleaved PCM to 44.1 kHz stereo: linear
/// interpolation between samples, mono doubled, channels past the second
/// dropped. AirPlay receivers take only 44.1 kHz stereo (phones record at
/// 48 kHz, games often mix mono).
#[derive(Debug)]
pub(crate) struct Resampler {
    channels: usize,
    /// Input frames per output frame.
    step: f64,
    /// Position of the next output frame, in input frames counted from
    /// `prev` (index 0) when there is one.
    pos: f64,
    prev: Option<[f32; 2]>,
}

impl Resampler {
    /// `None` when the input already is 44.1 kHz stereo.
    pub(crate) fn new(rate: u32, channels: u8) -> Option<Resampler> {
        if rate == AIRPLAY_RATE && channels == 2 {
            return None;
        }
        Some(Resampler {
            channels: usize::from(channels.max(1)),
            step: f64::from(rate.max(1)) / f64::from(AIRPLAY_RATE),
            pos: 0.0,
            prev: None,
        })
    }

    pub(crate) fn process(&mut self, pcm: &[i16]) -> Vec<i16> {
        let mut src: Vec<[f32; 2]> = Vec::with_capacity(pcm.len() / self.channels + 1);
        src.extend(self.prev);
        src.extend(pcm.chunks_exact(self.channels).map(|f| {
            let l = f32::from(f[0]);
            let r = f.get(1).map_or(l, |&r| f32::from(r));
            [l, r]
        }));
        let mut out = Vec::with_capacity((src.len() as f64 / self.step) as usize * 2 + 4);
        while self.pos + 1.0 < src.len() as f64 {
            let i = self.pos as usize;
            let t = (self.pos - i as f64) as f32;
            for (a, b) in src[i].iter().zip(src[i + 1]) {
                let v = a + (b - a) * t;
                out.push(v.round().clamp(-32768.0, 32767.0) as i16);
            }
            self.pos += self.step;
        }
        if let Some(&last) = src.last() {
            self.pos -= (src.len() - 1) as f64;
            self.prev = Some(last);
        }
        out
    }
}

/// Converts (when needed) and queues PCM.
fn push_converted(
    pipe: &Pipe,
    open: bool,
    convert: Option<&Mutex<Resampler>>,
    pcm: Vec<i16>,
    pts: Duration,
) {
    match convert {
        None => push_audio(pipe, open, pcm.iter().copied(), pcm.len(), pts),
        Some(r) => {
            let out = r.lock().unwrap_or_else(|e| e.into_inner()).process(&pcm);
            push_audio(pipe, open, out.iter().copied(), out.len(), pts);
        }
    }
}

fn push_audio(
    pipe: &Pipe,
    open: bool,
    samples: impl Iterator<Item = i16>,
    n: usize,
    pts: Duration,
) {
    if !open || n == 0 {
        return;
    }
    if pipe.lock().audio_bytes + n * 2 > AUDIO_QUEUE_BYTES {
        trace!("stream: audio queue full; dropped {n} samples");
        return;
    }
    let pcm: Vec<u8> = samples.flat_map(i16::to_le_bytes).collect();
    pipe.push(Kind::Audio, pts, pcm);
}

/// Writes audio from another thread (a sound card callback): cloneable,
/// never blocks for long, timestamps by sample count from its first
/// write on the stream's clock.
#[derive(Clone)]
pub struct AudioWriter {
    pipe: Arc<Pipe>,
    clock: Arc<AudioClock>,
    format: Option<(u32, u8)>,
    convert: Option<Arc<Mutex<Resampler>>>,
    session_open: super::session::StateHandle,
}

impl std::fmt::Debug for AudioWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioWriter")
            .field("format", &self.format)
            .finish_non_exhaustive()
    }
}

impl AudioWriter {
    fn pts(&self, frames: u64) -> Option<Duration> {
        let (rate, _) = self.format?;
        let mut origin = self.clock.origin_us.load(Ordering::Acquire);
        if origin == 0 {
            let now = self.clock.t0.elapsed().as_micros() as u64 + 1;
            origin = match self.clock.origin_us.compare_exchange(
                0,
                now,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => now,
                Err(v) => v,
            };
        }
        let at = self.clock.samples.fetch_add(frames, Ordering::AcqRel);
        Some(Duration::from_micros(
            origin - 1 + at * 1_000_000 / u64::from(rate.max(1)),
        ))
    }

    /// Interleaved 16-bit PCM.
    pub fn write(&self, pcm: &[i16]) {
        let Some((_, ch)) = self.format else { return };
        let frames = (pcm.len() / ch as usize) as u64;
        if let Some(pts) = self.pts(frames) {
            let open = self.session_open.connected();
            push_converted(&self.pipe, open, self.convert.as_deref(), pcm.to_vec(), pts);
        }
    }

    /// Interleaved float PCM (-1.0..1.0).
    pub fn write_f32(&self, pcm: &[f32]) {
        let Some((_, ch)) = self.format else { return };
        let frames = (pcm.len() / ch as usize) as u64;
        if let Some(pts) = self.pts(frames) {
            let open = self.session_open.connected();
            let pcm: Vec<i16> = pcm.iter().map(|&s| f32_to_i16(s)).collect();
            push_converted(&self.pipe, open, self.convert.as_deref(), pcm, pts);
        }
    }
}

#[cfg(test)]
mod rate_tests {
    use super::*;

    /// Frames taken of ten seconds at `fps`, with the program's clock
    /// `ahead` of the stream's. The program asks first, like one that
    /// reads frames back from the GPU.
    fn taken(fps: u64, ahead: Duration) -> usize {
        let mut rate = RateLimit::new(60);
        (0..fps * 10)
            .map(|n| Duration::from_micros(3_000_000 + n * 1_000_000 / fps))
            .filter(|&now| {
                let take = rate.wants(now) && rate.accepts(now + ahead).unwrap();
                if take {
                    rate.take(now + ahead, now);
                }
                take
            })
            .count()
    }

    #[test]
    fn a_faster_display_still_gives_the_full_rate() {
        for fps in [60, 75, 90, 144] {
            let n = taken(fps, Duration::ZERO);
            assert!((597..=601).contains(&n), "{fps} Hz: {n}");
        }
    }

    #[test]
    fn frames_are_wanted_whatever_the_programs_clock() {
        let n = taken(75, Duration::from_secs(100_000));
        assert!((597..=601).contains(&n), "{n}");
    }

    #[test]
    fn timestamps_that_go_back_are_an_error() {
        let mut rate = RateLimit::new(60);
        let s = Duration::from_secs;
        assert!(rate.accepts(s(600)).unwrap());
        rate.take(s(600), s(1));
        assert!(rate.accepts(s(0)).is_err());
        assert!(!rate.accepts(s(600)).unwrap());
        assert!(rate.accepts(s(601)).unwrap());
    }
}

#[cfg(test)]
mod resampler_tests {
    use super::Resampler;

    #[test]
    fn airplay_format_passes_through() {
        assert!(Resampler::new(44_100, 2).is_none());
        assert!(Resampler::new(48_000, 2).is_some());
        assert!(Resampler::new(44_100, 1).is_some());
    }

    #[test]
    fn mono_48k_becomes_stereo_44k_and_keeps_levels() {
        let mut r = Resampler::new(48_000, 1).unwrap();
        // One second of a constant level.
        let out = r.process(&vec![1000i16; 48_000]);
        let frames = out.len() / 2;
        assert!((44_090..=44_100).contains(&frames), "{frames} frames");
        assert!(out.iter().all(|&s| s == 1000));
    }

    #[test]
    fn chunks_give_the_same_result_as_one_buffer() {
        let input: Vec<i16> = (0..9600).map(|i| ((i * 37) % 2000 - 1000) as i16).collect();
        let mut whole = Resampler::new(48_000, 2).unwrap();
        let a = whole.process(&input);
        let mut chunked = Resampler::new(48_000, 2).unwrap();
        let mut b = Vec::new();
        for c in input.chunks(2 * 113) {
            b.extend(chunked.process(c));
        }
        assert_eq!(a, b);
    }

    #[test]
    fn extra_channels_are_dropped() {
        let mut r = Resampler::new(44_100, 4).unwrap();
        // Same rate: frames pass through, first two channels kept.
        let out = r.process(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
        assert_eq!(out, vec![1, 2, 5, 6]);
    }
}
