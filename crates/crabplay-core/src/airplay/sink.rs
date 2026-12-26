//! `MirrorSink`: the AirPlay screen-mirroring [`Sink`] (PLAN §3, §7.4).
//!
//! [`connect_mirror`] pair-verifies, runs FairPlay and the session setup
//! up to the audio SETUP ([`Session::establish`]), so the canvas and
//! audio format are known before ffmpeg starts. [`Sink::start`] runs the
//! video SETUP, connects the data channel and starts:
//!
//! - `airplay-video`: writes codec packets, encrypted frames and the 1 s
//!   heartbeat to the data connection (one writer, whole packets);
//! - `airplay-feedback`: `POST /feedback` every 2 s (re-anchors PTP);
//! - `airplay-data`: watches the data connection for the receiver ending
//!   the session;
//! - `airplay-audio`: sends the audio and sync packets;
//! - `airplay-rtcp`: answers retransmit requests on the audio control
//!   socket.
//!
//! [`Sink::push`] timestamps video and audio and queues both for their
//! threads; it never waits for the network.
//!
//! Timing: the session's [`MediaClock`](crate::media::clock::MediaClock)
//! (handed over by the fanout with [`Sink::set_clock`], shared with the
//! other receivers) maps pts to capture instants; without one, a private
//! clock is anchored on the first frame and re-anchored when frames are far
//! off. The session timeline (PTP via response headers, or NTP) maps those
//! to receiver time.
//!
//! Sources: docs/airplay-mirroring.md §4.8, §4.11, §4.13, §6, §7.4,
//! §8.2–§8.8; PLAN §3, §5.3.

use std::io::Read;
use std::net::{IpAddr, SocketAddr, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::sync_channel;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::airplay::audio::{AudioCipher, Packetizer, Redundancy, SAMPLE_RATE};
use crate::airplay::keys;
use crate::airplay::legacy_pair::{self, Connected};
use crate::airplay::mirror::{avcc_record, codec_header, frame_payload, VideoCipher};
use crate::airplay::pair::{self, SecureClient};
use crate::airplay::policy::{self, bit};
use crate::airplay::session::{
    lock_control, ControlStream, MirrorOptions, NoMemory, PtpMemory, ReceiverKey, Session,
    SetupError, DEFAULT_TIMEOUT, STOP_TEARDOWN_TIMEOUT,
};
use crate::airplay::timing::{anchor_from_headers, fp_from_duration, Timeline};
use crate::error::{Error, Result};
use crate::media::clock::{SessionClock, SinkClock, Tolerance};
use crate::media::h264::{self, AvcConfig};
use crate::types::{
    AudioCodec, AudioFormat, AudioInfo, Capabilities, EncodedFrame, KeyframeNeed, Sink, SinkStatus,
    TrackKind, VideoCodec, VideoInfo, VideoProgress, VIDEO_CLOCK_RATE,
};
use crate::util::ratio::Ratio;
use crate::util::thread::join_until;

mod audio;
mod writer;

use audio::{lock_pk, AudioState};
use writer::{Item, Queue};

const FEEDBACK_INTERVAL: Duration = Duration::from_secs(2);
/// How long `stop` lets the writer send what is still queued.
const STOP_DRAIN: Duration = Duration::from_millis(500);
/// After TEARDOWN: how long `stop` waits for the sink's threads.
const STOP_JOIN: Duration = Duration::from_secs(1);
/// The kernel's send buffer for the video connection. Left to itself it
/// grows to megabytes, seconds of video that nobody sees waiting there and
/// that arrive too late; this much is plenty for a local network, and the
/// rest waits in our queue, where late frames can be dropped.
const SEND_BUFFER: usize = 128 << 10;
/// Highest frame rate offered to a receiver whatever its maxFPS says.
const MAX_FPS: u32 = 240;
/// Bitrate ceiling the reference uses (§6.6).
const MAX_BITRATE_KBPS: u32 = 12_000;

/// Connects to an AirPlay receiver for mirroring: pair-verify (stored
/// credentials, else transient), FairPlay, session setup. Falls back from
/// PTP to NTP on a fresh connection when PTP fails (§2.5), and remembers
/// that in the credential store so the next session uses NTP at once.
pub fn connect_mirror(
    target: &pair::Target,
    opts: &MirrorOptions,
    storage: &crate::storage::Storage,
) -> Result<Box<dyn Sink>> {
    let store = std::cell::RefCell::new(crate::airplay::credentials::Store::open(storage)?);
    let name = target.label();
    let first = legacy_pair::connect(target, &mut store.borrow_mut())?;
    match first {
        Connected::Hap(control) => {
            let mut first = Some(*control);
            let sink = connect_full(
                name,
                opts,
                &RECONNECT,
                &mut StoreMemory(&store),
                |timeout| {
                    let control = match (first.take(), timeout) {
                        (Some(c), _) => c,
                        (None, Some(t)) => pair::connect_within(target, &store.borrow(), t)?,
                        (None, None) => pair::connect(target, &store.borrow())?,
                    };
                    let secret = control.shared.secret().to_vec();
                    let client: SecureClient = control.client;
                    Ok((client, control.addr, secret, true))
                },
            )?;
            Ok(Box::new(sink))
        }
        Connected::Legacy {
            client,
            addr,
            secret,
        } => {
            info!("airplay: {name}: legacy profile (FairPlay keys; checked with UxPlay 1.73)");
            let mut first = Some((client, addr, secret));
            let sink = connect_with(name, opts, |_| match first.take() {
                Some((client, addr, secret)) => Ok((client, addr, secret, false)),
                // The legacy profile never uses PTP, so there is no retry.
                None => Err(Error::protocol("airplay: legacy session cannot be retried")),
            })?;
            Ok(Box::new(sink))
        }
    }
}

/// [`PtpMemory`] in the credential store (saved at once).
struct StoreMemory<'a>(&'a std::cell::RefCell<crate::airplay::credentials::Store>);

impl PtpMemory for StoreMemory<'_> {
    fn ptp_failed(&self, key: &ReceiverKey) -> bool {
        self.0.borrow().ptp_failed(key)
    }
    fn remember_ptp_failed(&mut self, key: &ReceiverKey, name: &str) {
        let mut store = self.0.borrow_mut();
        store.remember_ptp_failed(key, name);
        if let Err(e) = store.save() {
            debug!("airplay: could not remember the PTP failure: {e}");
        }
    }
}

/// A fresh authenticated control connection: client, peer, shared
/// secret, HAP profile.
pub type Fresh<S> = (crate::net::rtsp::RtspClient<S>, SocketAddr, Vec<u8>, bool);

/// How [`connect_full`] reconnects after a PTP failure (§2.5).
#[derive(Debug, Clone, Copy)]
pub struct Reconnect {
    /// The pause before each attempt.
    pub pauses: &'static [Duration],
    /// What an attempt has to authenticate in.
    pub timeout: Duration,
}

/// Up to three attempts, 5 s each, over about 22 s: a receiver may ignore
/// a new connection while it is still busy with the abandoned session
/// (the Samsung Frame, §10), and one that answers at all answers pairing
/// in well under a second.
pub const RECONNECT: Reconnect = Reconnect {
    pauses: &[
        Duration::from_millis(500),
        Duration::from_secs(2),
        Duration::from_secs(5),
    ],
    timeout: Duration::from_secs(5),
};

/// [`connect_full`] without memory and with [`RECONNECT`].
pub fn connect_with<S: ControlStream>(
    name: String,
    opts: &MirrorOptions,
    connect: impl FnMut(Option<Duration>) -> Result<Fresh<S>>,
) -> Result<MirrorSink<S>> {
    connect_full(name, opts, &RECONNECT, &mut NoMemory, connect)
}

/// [`connect_mirror`] over any connector: establishes the session, and
/// when PTP fails tears it down and retries with NTP on a new connection
/// (§2.5). `connect(None)` gives the first connection, `connect(Some(t))`
/// a new one that has to authenticate within `t`.
pub fn connect_full<S: ControlStream>(
    name: String,
    opts: &MirrorOptions,
    reconnect: &Reconnect,
    memory: &mut dyn PtpMemory,
    mut connect: impl FnMut(Option<Duration>) -> Result<Fresh<S>>,
) -> Result<MirrorSink<S>> {
    let mut opts = opts.clone();
    let mut fresh = connect(None)?;
    loop {
        let (client, peer, secret, hap) = fresh;
        match Session::establish(client, peer, secret, hap, &opts, memory) {
            Ok(s) => return Ok(MirrorSink::new(name, s, &opts)),
            Err(SetupError::PtpFailed(e)) if opts.ptp => {
                // Not a warning: NTP works, and the receiver gets it at
                // once from now on.
                info!("airplay: {name}: no PTP timing ({e}); using NTP");
                opts.ptp = false;
                fresh = reconnect_after_ptp(&name, reconnect, &mut connect)?;
            }
            Err(e) => return Err(e.into_error()),
        }
    }
}

/// The new connection after a PTP failure, within `r`'s attempts.
fn reconnect_after_ptp<S: ControlStream>(
    name: &str,
    r: &Reconnect,
    connect: &mut impl FnMut(Option<Duration>) -> Result<Fresh<S>>,
) -> Result<Fresh<S>> {
    let mut last = None;
    for (i, pause) in r.pauses.iter().enumerate() {
        std::thread::sleep(*pause);
        match connect(Some(r.timeout)) {
            Ok(f) => return Ok(f),
            // Refused credentials do not get better by waiting.
            Err(e) if e.kind() == crate::error::ErrorKind::Auth => return Err(e),
            Err(e) => {
                debug!("airplay: {name}: reconnect {} failed: {e}", i + 1);
                last = Some(e);
            }
        }
    }
    let why = last.map_or_else(String::new, |e| format!(" ({e})"));
    Err(Error::timeout(format!(
        "airplay: {name} did not take a new connection after its PTP setup failed{why}; \
         the next attempt uses NTP from the start: try again in a minute"
    )))
}

/// State shared between the sink and its threads.
struct Shared {
    queue: Mutex<Queue>,
    cond: Condvar,
    /// The receiver ended the session.
    finished: AtomicBool,
    /// A fatal error in a thread.
    failed: Mutex<Option<Error>>,
    /// Stopping: threads exit, errors are expected.
    stopping: AtomicBool,
    /// The first video frame went out (audio may start).
    first_frame_sent: AtomicBool,
    /// A frame was dropped; skip to the next keyframe.
    need_key: AtomicBool,
    /// When the receiver last answered `POST /feedback` (or the stream
    /// started).
    last_answer: Mutex<Instant>,
}

impl Shared {
    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn fail(&self, e: Error) {
        if self.stopping.load(Ordering::Acquire) {
            debug!("airplay: after stop: {e}");
            return;
        }
        // `push` returns it; the session logs it (and may reconnect).
        debug!("airplay: {e}");
        let mut f = self.failed.lock().unwrap_or_else(|e| e.into_inner());
        f.get_or_insert(e);
    }

    fn take_failure(&self) -> Option<Error> {
        self.failed.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    fn answered(&self) {
        *self.last_answer.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
    }

    fn silent_for(&self) -> Duration {
        self.last_answer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .elapsed()
    }
}

// ---------------------------------------------------------------------------
// The push side of the video

struct VideoState {
    length_size: usize,
    sps: Vec<u8>,
    pps: Vec<u8>,
    width: u32,
    height: u32,
    need_codec: bool,
    last_ts: Option<u64>,
    /// The timeline's, when `last_ts` was made.
    generation: u32,
    lead: u64,
}

impl VideoState {
    fn new(video: &VideoInfo, lead_ms: u32) -> Result<VideoState> {
        if video.codec != VideoCodec::H264 {
            return Err(Error::unsupported(
                "airplay: only H.264 mirroring is implemented",
            ));
        }
        let cfg = AvcConfig::parse(&video.avcc)?;
        let sps = cfg
            .sps
            .first()
            .cloned()
            .ok_or_else(|| Error::malformed("airplay: avcC without SPS"))?;
        let pps = cfg
            .pps
            .first()
            .cloned()
            .ok_or_else(|| Error::malformed("airplay: avcC without PPS"))?;
        let mut v = VideoState {
            length_size: cfg.length_size as usize,
            sps: Vec::new(),
            pps,
            width: video.width,
            height: video.height,
            need_codec: true,
            last_ts: None,
            generation: 0,
            lead: fp_from_duration(Duration::from_millis(lead_ms as u64)),
        };
        v.set_sps(sps);
        Ok(v)
    }

    fn set_sps(&mut self, sps: Vec<u8>) {
        if let Ok(s) = h264::parse_sps(&sps) {
            if s.width > 0 && s.height > 0 {
                self.width = s.width;
                self.height = s.height;
            }
        }
        self.sps = sps;
    }

    /// The timestamp of a frame captured at `capture`. They only ever
    /// increase, unless the receiver changed to another clock.
    fn timestamp(&mut self, timeline: &Timeline, capture: Instant) -> u64 {
        let generation = timeline.generation();
        if std::mem::replace(&mut self.generation, generation) != generation {
            self.last_ts = None;
        }
        let t = timeline.at(capture).wrapping_add(self.lead);
        let ts = match self.last_ts {
            Some(prev) if t <= prev => prev + 1,
            _ => t,
        };
        self.last_ts = Some(ts);
        ts
    }
}

// ---------------------------------------------------------------------------
// The sink

struct Media {
    clock: SinkClock,
    video: VideoState,
    audio: Option<AudioState>,
    data_sock: TcpStream,
    writer: Option<JoinHandle<()>>,
    /// The other threads.
    threads: Vec<JoinHandle<()>>,
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) -> Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name(name.into())
        .spawn(f)
        .map_err(|e| Error::io(format!("airplay: spawn {name}"), e))
}

pub struct MirrorSink<S: ControlStream> {
    name: String,
    caps: Capabilities,
    session: Session<S>,
    shared: Arc<Shared>,
    media: Option<Media>,
    /// The session's media clock (from the fanout), if any.
    clock: Option<SessionClock>,
    /// [`MirrorOptions::feedback_timeout`].
    feedback_timeout: Duration,
    stopped: bool,
}

impl<S: ControlStream> MirrorSink<S> {
    pub fn new(name: String, session: Session<S>, opts: &MirrorOptions) -> MirrorSink<S> {
        let c = session.canvas;
        // The receiver's maxFPS (a 120 Hz TV may say 120); 60 if unknown.
        let fps = c.max_fps.unwrap_or(60).clamp(1, MAX_FPS);
        let audio_formats = if opts.audio && session.audio.ports.is_some() {
            vec![AudioFormat {
                codec: AudioCodec::Alac,
                sample_rate: SAMPLE_RATE,
                channels: 2,
            }]
        } else {
            Vec::new()
        };
        // An explicit resolution may go up to the decoder's maximum (a
        // stream larger than the canvas was accepted, §2.6; whether it is
        // shown at full resolution is not verified).
        let (max_width, max_height) = if opts.decoder_max {
            (c.max_width.max(c.width), c.max_height.max(c.height))
        } else {
            (c.width, c.height)
        };
        let caps = Capabilities {
            max_width,
            max_height,
            max_fps: Ratio::integer(fps),
            video_codecs: vec![VideoCodec::H264],
            audio_formats,
            max_bitrate_kbps: Some(MAX_BITRATE_KBPS),
            min_latency_ms: Some(session.leads.video_ms),
        };
        info!(
            "airplay: {name}: session ready ({}, {}x{}@{fps}{}, audio {:?})",
            match session.timeline {
                Timeline::Ptp(_) => "PTP",
                Timeline::Ntp => "NTP",
            },
            c.width,
            c.height,
            if (max_width, max_height) != (c.width, c.height) {
                format!(", up to its decoder's {max_width}x{max_height}")
            } else {
                String::new()
            },
            caps.audio_formats.first().map(|f| f.codec)
        );
        MirrorSink {
            name,
            caps,
            session,
            shared: Arc::new(Shared {
                queue: Mutex::new(Queue::default()),
                cond: Condvar::new(),
                finished: AtomicBool::new(false),
                failed: Mutex::new(None),
                stopping: AtomicBool::new(false),
                first_frame_sent: AtomicBool::new(false),
                need_key: AtomicBool::new(false),
                last_answer: Mutex::new(Instant::now()),
            }),
            feedback_timeout: opts.feedback_timeout,
            media: None,
            clock: None,
            stopped: false,
        }
    }

    /// Starts the threads for the sound, if the receiver gave ports for it.
    fn start_audio(
        &self,
        audio: Option<&AudioInfo>,
        threads: &mut Vec<JoinHandle<()>>,
    ) -> Result<Option<AudioState>> {
        let (Some(info), Some(ports)) = (audio, self.session.audio.ports) else {
            return Ok(None);
        };
        if info.codec != AudioCodec::PcmS16le
            || info.sample_rate != SAMPLE_RATE
            || !(1..=2).contains(&info.channels)
        {
            return Err(Error::unsupported(format!(
                "airplay: audio must be 44.1 kHz mono or stereo s16le PCM (got {:?} at {} Hz, {} channels)",
                info.codec, info.sample_rate, info.channels
            )));
        }
        let ip = self.session.peer.ip();
        let cipher = match (&self.session.audio.key, &self.session.fairplay) {
            (Some(k), _) => AudioCipher::chacha(k),
            (None, Some(fp)) => AudioCipher::aes_cbc(&fp.master, &fp.eiv),
            (None, None) => AudioCipher::Clear,
        };
        let redundancy = if policy::has(self.session.info.features, bit::RFC2198) {
            Redundancy::Rfc2198
        } else {
            Redundancy::Resend
        };
        debug!("airplay: {cipher:?}, redundancy {redundancy:?}");
        let clone = |s: &UdpSocket| {
            s.set_write_timeout(Some(audio::SEND_TIMEOUT))
                .and_then(|()| s.try_clone())
                .map_err(|e| Error::io("airplay: clone UDP", e))
        };
        let socks = &self.session.audio.sockets;
        let (data, control, nacks) = (
            clone(&socks.data)?,
            clone(&socks.control)?,
            clone(&socks.control)?,
        );
        data.connect(SocketAddr::new(ip, ports.rtp))
            .map_err(|e| Error::io("airplay: audio connect", e))?;
        let rtcp = SocketAddr::new(ip, ports.rtcp);
        let packetizer = Arc::new(Mutex::new(Packetizer::new(cipher, redundancy)));
        let (tx, rx) = sync_channel(audio::QUEUE);
        threads.push(spawn("airplay-audio", move || {
            audio::send_loop(rx, &data, &control, rtcp)
        })?);
        let (shared, pk) = (self.shared.clone(), packetizer.clone());
        threads.push(spawn("airplay-rtcp", move || {
            rtcp_loop(&shared, &nacks, &pk, ip)
        })?);
        Ok(Some(AudioState::new(
            info.channels,
            self.session.leads,
            packetizer,
            tx,
        )))
    }

    fn start_inner(&mut self, video: &VideoInfo, audio: Option<&AudioInfo>) -> Result<()> {
        let vstate = VideoState::new(video, self.session.leads.video_ms)?;
        let data = self.session.start_video()?;
        if let Err(e) = socket2::SockRef::from(&data).set_send_buffer_size(SEND_BUFFER) {
            debug!("airplay: send buffer size: {e}");
        }
        let cipher = if self.session.hap {
            VideoCipher::chacha(&keys::video_key(
                &self.session.secret.0,
                self.session.video_id,
            )?)
        } else {
            // §5.2: K with FairPlay; without it the random `shk` we sent
            // (audio then goes in the clear). Untested on hardware.
            let shk = match (&self.session.fairplay, self.session.video_shk) {
                (Some(fp), _) => fp.master,
                (None, Some(shk)) => {
                    warn!("airplay: legacy profile without FairPlay (untested on any receiver)");
                    shk
                }
                (None, None) => return Err(Error::protocol("airplay: no video key")),
            };
            let (k, iv) = keys::legacy_video_key_iv(&shk, self.session.video_id);
            VideoCipher::aes_ctr(&k, &iv)
        };
        // Register resources before starting workers so stop() also
        // cleans up when cloning a socket or spawning a worker fails.
        let mut media = Media {
            clock: self
                .clock
                .clone()
                .map_or_else(|| SinkClock::private(Tolerance::DEFAULT), SinkClock::shared),
            video: vstate,
            audio: None,
            data_sock: data,
            writer: None,
            threads: Vec::new(),
        };
        let started = self.start_threads(&mut media, cipher, audio);
        debug!(
            "airplay: {}: streaming {}x{} video{}",
            self.name,
            media.video.width,
            media.video.height,
            if media.audio.is_some() {
                " and ALAC audio"
            } else {
                ""
            }
        );
        self.media = Some(media);
        started
    }

    fn start_threads(
        &self,
        media: &mut Media,
        cipher: VideoCipher,
        audio: Option<&AudioInfo>,
    ) -> Result<()> {
        let clone = |s: &TcpStream| {
            s.try_clone()
                .map_err(|e| Error::io("airplay: clone socket", e))
        };
        self.shared.answered();

        {
            let shared = self.shared.clone();
            let sock = clone(&media.data_sock)?;
            let timeline = self.session.timeline.clone();
            media.writer = Some(spawn("airplay-video", move || {
                writer::run(&shared, sock, cipher, timeline)
            })?);
        }
        // Data connection reader: the receiver closing it (EOF, or a
        // reset when our frames were still unread) means it ended
        // mirroring (§4.14); a receiver that is gone (another address,
        // off the network) cannot close anything. Other errors (the
        // kernel giving up on retransmissions) mean it is lost.
        {
            let shared = self.shared.clone();
            let mut sock = clone(&media.data_sock)?;
            media.threads.push(spawn("airplay-data", move || {
                let mut buf = [0u8; 1024];
                let error = loop {
                    if shared.stopping.load(Ordering::Acquire) {
                        return;
                    }
                    match sock.read(&mut buf) {
                        Ok(0) => break None,
                        Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => break None,
                        Ok(n) => trace!("airplay: {n} bytes on the video data connection"),
                        Err(e)
                            if matches!(
                                e.kind(),
                                std::io::ErrorKind::WouldBlock
                                    | std::io::ErrorKind::TimedOut
                                    | std::io::ErrorKind::Interrupted
                            ) => {}
                        Err(e) => break Some(e),
                    }
                };
                if shared.stopping.load(Ordering::Acquire) {
                    return;
                }
                match error {
                    None => {
                        info!("airplay: receiver closed the video connection");
                        shared.finished.store(true, Ordering::Release);
                    }
                    Some(e) => shared.fail(Error::io("airplay: video data connection", e)),
                }
            })?);
        }
        // Feedback (§4.13), first one immediately.
        {
            let shared = self.shared.clone();
            let control = self.session.control.clone();
            let timeline = self.session.timeline.clone();
            media.threads.push(spawn("airplay-feedback", move || {
                feedback_loop(&shared, &control, &timeline)
            })?);
        }
        media.audio = self.start_audio(audio, &mut media.threads)?;
        Ok(())
    }

    fn queue_video(shared: &Shared, items: Vec<Item>, keyframe: bool) -> SinkStatus {
        let mut q = shared.queue();
        if q.closed {
            return SinkStatus::Dropped;
        }
        if !q.push(items) {
            if !shared.need_key.swap(true, Ordering::AcqRel) {
                debug!("airplay: video queue full; skipping to the next keyframe");
            }
            return SinkStatus::Dropped;
        }
        if keyframe {
            shared.need_key.store(false, Ordering::Release);
        }
        drop(q);
        shared.cond.notify_all();
        SinkStatus::Accepted
    }

    fn push_video(&mut self, frame: &EncodedFrame) -> Result<SinkStatus> {
        let Some(m) = self.media.as_mut() else {
            return Err(Error::protocol("airplay: push before start"));
        };
        let now = Instant::now();
        let p = frame_payload(&frame.data, m.video.length_size)?;
        if p.idr {
            if let Some(sps) = p.sps.as_ref().filter(|s| **s != m.video.sps) {
                debug!("airplay: SPS changed");
                m.video.set_sps(sps.clone());
                m.video.need_codec = true;
            }
            if let Some(pps) = p.pps.as_ref().filter(|s| **s != m.video.pps) {
                debug!("airplay: PPS changed");
                m.video.pps = pps.clone();
                m.video.need_codec = true;
            }
        } else if m.video.need_codec || self.shared.need_key.load(Ordering::Acquire) {
            return Ok(SinkStatus::Dropped);
        }
        if p.data.is_empty() {
            return Ok(SinkStatus::Dropped);
        }
        let capture = m.clock.instant(frame.pts, VIDEO_CLOCK_RATE, now);
        let ts = m.video.timestamp(&self.session.timeline, capture);
        let mut items = Vec::with_capacity(2);
        if p.idr && m.video.need_codec {
            let rec = avcc_record(&m.video.sps, &m.video.pps)?;
            let mut pkt = codec_header(rec.len(), ts, m.video.width, m.video.height)?.to_vec();
            pkt.extend_from_slice(&rec);
            items.push(Item::Codec(pkt));
        }
        items.push(Item::Frame {
            queued: now,
            deadline: capture + Duration::from_millis(self.session.leads.video_ms as u64),
            payload: p.data,
            ts,
            idr: p.idr,
        });
        let status = Self::queue_video(&self.shared, items, p.idr);
        if status == SinkStatus::Accepted && p.idr {
            m.video.need_codec = false;
            if self
                .session
                .signals
                .keyframe_requested
                .swap(false, Ordering::AcqRel)
            {
                debug!("airplay: keyframe request served");
            }
        }
        Ok(status)
    }

    fn push_audio(&mut self, frame: &EncodedFrame) -> Result<SinkStatus> {
        let Some(m) = self.media.as_mut() else {
            return Err(Error::protocol("airplay: push before start"));
        };
        let Some(a) = m.audio.as_mut() else {
            return Ok(SinkStatus::Dropped);
        };
        if !self.shared.first_frame_sent.load(Ordering::Acquire) {
            return Ok(SinkStatus::AudioPreroll);
        }
        a.push(frame, &m.clock, &self.session.timeline)
    }
}

fn feedback_loop<S: ControlStream>(
    shared: &Shared,
    control: &Mutex<crate::airplay::session::Control<S>>,
    timeline: &Timeline,
) {
    let mut next = Instant::now();
    loop {
        {
            let mut q = shared.queue();
            loop {
                if shared.stopping.load(Ordering::Acquire) || q.closed {
                    return;
                }
                let now = Instant::now();
                if now >= next {
                    break;
                }
                q = shared
                    .cond
                    .wait_timeout(q, next - now)
                    .map(|(g, _)| g)
                    .unwrap_or_else(|e| e.into_inner().0);
            }
        }
        let mut c = lock_control(control);
        match c.request("POST", "/feedback", &[], None, DEFAULT_TIMEOUT) {
            Ok(r) => {
                let t1 = Instant::now();
                drop(c);
                shared.answered();
                if !r.is_success() {
                    debug!("airplay: /feedback answered {}", r.status);
                }
                if let (Timeline::Ptp(clock), Some(r1)) =
                    (timeline, anchor_from_headers(&r.headers))
                {
                    clock.reanchor(t1, r1);
                }
            }
            Err(e) => {
                drop(c);
                shared.fail(e);
                return;
            }
        }
        // After a slow answer the next request does not hurry.
        next = (next + FEEDBACK_INTERVAL).max(Instant::now());
    }
}

fn rtcp_loop(shared: &Shared, sock: &UdpSocket, pk: &Mutex<Packetizer>, peer: IpAddr) {
    let _ = sock.set_read_timeout(Some(Duration::from_millis(100)));
    let mut buf = [0u8; 2048];
    while !shared.stopping.load(Ordering::Acquire) {
        let (n, from) = match sock.recv_from(&mut buf) {
            Ok(v) => v,
            Err(_) => continue,
        };
        if from.ip() != peer {
            continue;
        }
        let replies = lock_pk(pk).retransmit(&buf[..n]);
        if replies.is_empty() {
            trace!("airplay: {n} bytes on the audio control socket");
            continue;
        }
        debug!("airplay: retransmitting {} audio packets", replies.len());
        for r in replies {
            let _ = sock.send_to(&r, from);
        }
    }
}

impl<S: ControlStream> Sink for MirrorSink<S> {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &Capabilities {
        &self.caps
    }

    fn set_clock(&mut self, clock: SessionClock) {
        self.clock = Some(clock);
    }

    fn start(&mut self, video: &VideoInfo, audio: Option<&AudioInfo>) -> Result<()> {
        if self.media.is_some() {
            return Err(Error::protocol("airplay: sink already started"));
        }
        self.start_inner(video, audio)
    }

    fn push(&mut self, frame: &EncodedFrame) -> Result<SinkStatus> {
        // The receiver ending the session wins over the errors closing
        // its connections causes.
        if self.shared.finished.load(Ordering::Acquire) {
            return Ok(SinkStatus::Finished);
        }
        if let Some(e) = self.shared.take_failure() {
            return Err(e);
        }
        if self.media.is_some() {
            let silent = self.shared.silent_for();
            if silent >= self.feedback_timeout {
                return Err(Error::timeout(format!(
                    "airplay: no answer to /feedback for {:.0} s",
                    silent.as_secs_f64()
                )));
            }
        }
        match frame.track {
            TrackKind::Video => self.push_video(frame),
            TrackKind::Audio => self.push_audio(frame),
        }
    }

    fn keyframe_need(&self) -> KeyframeNeed {
        if self.media.is_none() || self.shared.need_key.load(Ordering::Acquire) {
            KeyframeNeed::Required
        } else if self
            .session
            .signals
            .keyframe_requested
            .load(Ordering::Acquire)
        {
            KeyframeNeed::Wanted
        } else {
            KeyframeNeed::None
        }
    }

    fn video_progress(&self) -> VideoProgress {
        self.shared.queue().progress(Instant::now())
    }

    fn stop(&mut self) -> Result<()> {
        if self.stopped {
            return Ok(());
        }
        self.stopped = true;
        // Let the writer finish what is queued, then stop everything.
        let drain_until = Instant::now() + STOP_DRAIN;
        {
            let mut q = self.shared.queue();
            q.closed = true;
            q.drain_until = Some(drain_until);
        }
        self.shared.cond.notify_all();
        let mut media = self.media.take();
        let writer = media.as_mut().and_then(|m| m.writer.take());
        let drained = writer.is_none_or(|w| join_until(w, drain_until));
        self.shared.stopping.store(true, Ordering::Release);
        self.shared.cond.notify_all();
        if let (false, Some(m)) = (drained, &media) {
            // The writer is in the middle of a frame on a slow link; this
            // ends the write.
            let _ = m.data_sock.shutdown(std::net::Shutdown::Both);
        }
        // The audio thread ends when nothing can come any more.
        drop(media.as_mut().and_then(|m| m.audio.take()));
        let r = self.session.teardown(STOP_TEARDOWN_TIMEOUT);
        if let Some(m) = media {
            let _ = m.data_sock.shutdown(std::net::Shutdown::Both);
            // A `/feedback` blocked on a receiver that stopped answering is
            // woken by the shutdown above on Linux and macOS, not on Windows
            // (`util::thread`): leave it to its own timeout.
            let deadline = Instant::now() + STOP_JOIN;
            for t in m.threads {
                join_until(t, deadline);
            }
        }
        debug!("airplay: {}: stopped", self.name);
        r
    }
}

impl<S: ControlStream> Drop for MirrorSink<S> {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[cfg(test)]
mod tests;
