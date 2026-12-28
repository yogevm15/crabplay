//! Mirroring time bases: 32.32 fixed-point seconds, the PTP
//! mapping anchored on the receiver's response headers, the NTP-mode
//! monotonic clock, and the NTP timing responder.
//!
//! PTP needs no PTP stack: the receiver's
//! `X-Apple-RequestReceivedTimestamp` (+ `X-Apple-ProcessingTime`) is on
//! the same base as its PTP timeline, so a response read at local time
//! `t0` anchors `R(t) = R0 + (t − t0)`. The `/feedback` responses keep it
//! right while the two clocks drift apart ([`PtpClock::reanchor`]).
//!
//! Test vectors: tests/vectors/airplay-mirror/audio.txt (sync packet inputs),
//! appletv-session.txt.

use std::collections::VecDeque;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::error::{Error, Result};
use crate::net::http::Headers;

/// Seconds between 1900 (NTP) and 1970.
pub const NTP_EPOCH_OFFSET: u64 = 2_208_988_800;
/// The same offset in 32.32.
pub const NTP_EPOCH_OFFSET_FP: u64 = NTP_EPOCH_OFFSET << 32;

/// A duration as unsigned 32.32 seconds (fraction floored).
pub fn fp_from_duration(d: Duration) -> u64 {
    (d.as_secs() << 32) | (((d.subsec_nanos() as u64) << 32) / 1_000_000_000)
}

/// Milliseconds as 32.32 seconds.
pub fn fp_from_ms(ms: u64) -> u64 {
    fp_from_duration(Duration::from_millis(ms))
}

/// 32.32 seconds as nanoseconds (fraction floored).
pub fn fp_to_ns(fp: u64) -> u64 {
    (fp >> 32) * 1_000_000_000 + (((fp & 0xffff_ffff) * 1_000_000_000) >> 32)
}

/// `X-Apple-RequestReceivedTimestamp + X-Apple-ProcessingTime` (ms) as
/// 32.32 seconds; `None` if either header is missing or unparsable.
pub fn anchor_from_headers(headers: &Headers) -> Option<u64> {
    let ms = |name: &str| headers.get(name)?.trim().parse::<u64>().ok();
    let received = ms("X-Apple-RequestReceivedTimestamp")?;
    let processing = ms("X-Apple-ProcessingTime")?;
    Some(fp_from_ms(received.checked_add(processing)?))
}

/// How many responses back the best clock offset is looked for (a minute,
/// at one `/feedback` every 2 s).
const OFFSET_WINDOW: usize = 30;
/// How far one response may move the mapping back, 0.5 ms: 250 ppm at one
/// every 2 s, more than two clocks drift apart, and too little to hear.
const MAX_STEP_BACK: i64 = (1 << 32) / 2000;

#[derive(Debug)]
struct Mapping {
    /// The receiver said `remote` at `local`.
    local: Instant,
    remote: u64,
    /// What to add to the projection from there (32.32).
    offset: i64,
    /// The offsets the latest responses gave.
    samples: VecDeque<i64>,
    /// The timeline changed: the next response starts a new mapping.
    restart: bool,
    /// Counts the new mappings.
    generation: u32,
}

impl Mapping {
    /// The receiver's time at `t` by the first response alone.
    fn project(&self, t: Instant) -> u64 {
        if t >= self.local {
            self.remote.wrapping_add(fp_from_duration(t - self.local))
        } else {
            self.remote.saturating_sub(fp_from_duration(self.local - t))
        }
    }
}

/// The receiver's PTP timeline seen through response headers.
#[derive(Debug)]
pub struct PtpClock {
    mapping: Mutex<Mapping>,
    timeline: AtomicU64,
}

impl PtpClock {
    /// `remote` (32.32) was the receiver's time at local `local`.
    pub fn new(local: Instant, remote: u64, timeline: u64) -> PtpClock {
        PtpClock {
            mapping: Mutex::new(Mapping {
                local,
                remote,
                offset: 0,
                samples: VecDeque::from([0]),
                restart: false,
                generation: 0,
            }),
            timeline: AtomicU64::new(timeline),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Mapping> {
        self.mapping.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `R(t)` in 32.32 seconds.
    pub fn at(&self, t: Instant) -> u64 {
        let m = self.lock();
        m.project(t).wrapping_add_signed(m.offset)
    }

    /// A later response, read at `t1`, said `r1`. The network delays
    /// responses, so each sample is a little too low and the highest recent
    /// one is the best. The mapping goes up to it at once (being behind
    /// costs playout time) and down to it slowly: a receiver clock slower
    /// than ours would else add its drift to the delay for as long as the
    /// session runs.
    pub fn reanchor(&self, t1: Instant, r1: u64) {
        let mut m = self.lock();
        if std::mem::take(&mut m.restart) {
            debug!("ptp: new mapping for the new timeline");
            m.local = t1;
            m.remote = r1;
            m.offset = 0;
            m.samples = VecDeque::from([0]);
            m.generation = m.generation.wrapping_add(1);
            return;
        }
        let sample = r1.wrapping_sub(m.project(t1)) as i64;
        if m.samples.len() == OFFSET_WINDOW {
            m.samples.pop_front();
        }
        m.samples.push_back(sample);
        let best = m.samples.iter().copied().max().unwrap_or(sample);
        trace!(
            "ptp: receiver {} ms ahead of the mapping",
            ((sample - m.offset) as i128 * 1000) >> 32
        );
        m.offset = best.max(m.offset - MAX_STEP_BACK);
    }

    /// The timeline id (`ClockID` as u64).
    pub fn timeline(&self) -> u64 {
        self.timeline.load(Ordering::Relaxed)
    }

    /// The receiver follows another clock now. It may read anything, so
    /// what we know of the old one no longer counts.
    pub fn set_timeline(&self, id: u64) {
        if self.timeline.swap(id, Ordering::Relaxed) != id {
            self.lock().restart = true;
        }
    }
}

/// The NTP-mode sender clock `C`: monotonic, origin at the first
/// use in this process.
pub fn ntp_clock(t: Instant) -> u64 {
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    let origin = *ORIGIN.get_or_init(Instant::now);
    fp_from_duration(t.saturating_duration_since(origin))
}

/// Which clock a session runs on.
#[derive(Debug, Clone)]
pub enum Timeline {
    Ptp(Arc<PtpClock>),
    Ntp,
}

impl Timeline {
    /// The session timeline at `t` (32.32): `R(t)` or `C(t)` (no epoch).
    pub fn at(&self, t: Instant) -> u64 {
        match self {
            Timeline::Ptp(c) => c.at(t),
            Timeline::Ntp => ntp_clock(t),
        }
    }

    /// Changes when [`at`](Self::at) jumps to a new mapping: timestamps
    /// made before say nothing about those made after.
    pub fn generation(&self) -> u32 {
        match self {
            Timeline::Ptp(c) => c.lock().generation,
            Timeline::Ntp => 0,
        }
    }

    /// The video header's timeline field: the clock id, 0 for NTP.
    pub fn timeline_id(&self) -> u64 {
        match self {
            Timeline::Ptp(c) => c.timeline(),
            Timeline::Ntp => 0,
        }
    }
}

// ---------------------------------------------------------------------------
// NTP timing

pub const NTP_PACKET_LEN: usize = 32;
const NTP_REQUEST: u8 = 0xd2;
const NTP_REPLY: u8 = 0xd3;

/// The reply to a receiver's timing request, or `None` for anything that
/// is not a request. `recv` and `xmit` are `C + epoch`.
pub fn ntp_reply(req: &[u8], recv: u64, xmit: u64) -> Option<[u8; NTP_PACKET_LEN]> {
    if req.len() < NTP_PACKET_LEN || req[0] != 0x80 || req[1] != NTP_REQUEST {
        return None;
    }
    let mut out = [0u8; NTP_PACKET_LEN];
    out.copy_from_slice(&req[..NTP_PACKET_LEN]);
    out[1] = NTP_REPLY;
    out.copy_within(24..32, 8);
    out[16..24].copy_from_slice(&recv.to_be_bytes());
    out[24..32].copy_from_slice(&xmit.to_be_bytes());
    Some(out)
}

/// A sender-initiated timing request (AirServer-style receivers).
pub fn ntp_request(seq: u16, xmit: u64) -> [u8; NTP_PACKET_LEN] {
    let mut out = [0u8; NTP_PACKET_LEN];
    out[0] = 0x80;
    out[1] = NTP_REQUEST;
    out[2..4].copy_from_slice(&seq.to_be_bytes());
    out[24..32].copy_from_slice(&xmit.to_be_bytes());
    out
}

/// `C(now) + epoch`, what NTP packets carry.
fn ntp_now() -> u64 {
    ntp_clock(Instant::now()).wrapping_add(NTP_EPOCH_OFFSET_FP)
}

/// How long a receiver has to ask for the time before it is asked.
const ASKS_ITSELF: Duration = Duration::from_millis(150);

/// Answers timing requests on the timing socket until stopped.
pub struct NtpResponder {
    stop: Arc<AtomicBool>,
    /// The receiver has asked for the time, or answered.
    heard: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl NtpResponder {
    /// Serves `sock` (already bound and advertised); only answers `peer_ip`.
    pub fn start(sock: UdpSocket, peer_ip: std::net::IpAddr) -> Result<NtpResponder> {
        sock.set_read_timeout(Some(Duration::from_millis(100)))
            .map_err(|e| Error::io("airplay: timing socket", e))?;
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let heard = Arc::new(AtomicBool::new(false));
        let hears = heard.clone();
        let thread = std::thread::Builder::new()
            .name("airplay-ntp".into())
            .spawn(move || {
                let mut buf = [0u8; 128];
                while !flag.load(Ordering::Acquire) {
                    let (n, from) = match sock.recv_from(&mut buf) {
                        Ok(v) => v,
                        Err(_) => continue,
                    };
                    let recv = ntp_now();
                    if from.ip() != peer_ip {
                        continue;
                    }
                    if let Some(reply) = ntp_reply(&buf[..n], recv, ntp_now()) {
                        trace!("ntp: timing request from {from}");
                        let _ = sock.send_to(&reply, from);
                    }
                    hears.store(true, Ordering::Release);
                }
            })
            .map_err(|e| Error::io("airplay: spawn NTP responder", e))?;
        Ok(NtpResponder {
            stop,
            heard,
            thread: Some(thread),
        })
    }

    /// Whether something comes from the receiver within `time`.
    fn hears_within(&self, time: Duration) -> bool {
        let until = Instant::now() + time;
        while !self.heard.load(Ordering::Acquire) {
            if Instant::now() >= until {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    }

    /// Sends up to three timing requests to `to`, 100 ms apart, if the receiver
    /// does not ask by itself. Some take a request for the answer to their own:
    /// then they do not know the time and drop the first pictures.
    pub fn initiate(&self, sock: &UdpSocket, to: SocketAddr) {
        let mut wait = ASKS_ITSELF;
        for seq in 1..=3u16 {
            if self.hears_within(wait) {
                return;
            }
            let _ = sock.send_to(&ntp_request(seq, ntp_now()), to);
            wait = Duration::from_millis(100);
        }
        self.hears_within(wait);
    }
}

impl Drop for NtpResponder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_point() {
        // A real one: 1201707321 + 127 ms.
        assert_eq!(fp_from_ms(1_201_707_448), 0x0012_562b_72b0_20c4);
        assert_eq!(fp_to_ns(0x0012_562b_72b0_20c4), 1_201_707_447_999_999);
        assert_eq!(fp_to_ns(0x0012_562c_72b0_20c4), 1_201_708_447_999_999);
        assert_eq!(fp_from_duration(Duration::from_millis(1500)), 0x1_8000_0000);
        let mut h = Headers::new();
        h.add("X-Apple-RequestReceivedTimestamp", "1201707321");
        assert_eq!(anchor_from_headers(&h), None);
        h.add("X-Apple-ProcessingTime", "127");
        assert_eq!(anchor_from_headers(&h), Some(0x0012_562b_72b0_20c4));
        h.set("X-Apple-ProcessingTime", "x");
        assert_eq!(anchor_from_headers(&h), None);
    }

    const SEC: Duration = Duration::from_secs(1);

    /// `a - b` in milliseconds.
    fn diff_ms(a: u64, b: u64) -> f64 {
        a.wrapping_sub(b) as i64 as f64 * 1000.0 / 4_294_967_296.0
    }

    #[test]
    fn ptp_mapping_follows_the_best_sample() {
        let t0 = Instant::now();
        let r0 = fp_from_ms(1_201_707_448);
        let c = PtpClock::new(t0, r0, 7);
        let at = |s: u32| r0 + fp_from_duration(SEC * s);
        assert_eq!(c.at(t0 + SEC), at(1));
        // A delayed response says nothing new.
        c.reanchor(t0 + SEC * 2, at(2) - fp_from_ms(300));
        assert_eq!(c.at(t0 + SEC * 2), at(2));
        // A faster one than ever before: the mapping was behind.
        c.reanchor(t0 + SEC * 4, at(4) + fp_from_ms(40));
        assert_eq!(c.at(t0 + SEC * 4), at(4) + fp_from_ms(40));
        // Later instants stay later.
        assert!(c.at(t0) < c.at(t0 + SEC));
        assert_eq!(c.timeline(), 7);
        assert_eq!(Timeline::Ptp(Arc::new(c)).timeline_id(), 7);
        assert_eq!(Timeline::Ntp.timeline_id(), 0);
    }

    /// Three hours with clocks 100 ppm apart, either way: the mapping stays
    /// close, although most responses arrive late.
    #[test]
    fn ptp_mapping_follows_a_drifting_clock() {
        for ppm in [-100.0, 100.0] {
            let t0 = Instant::now();
            let r0 = fp_from_ms(1_201_707_448);
            let receiver =
                |s: f64| r0 + fp_from_duration(Duration::from_secs_f64(s + s * ppm / 1e6));
            let c = PtpClock::new(t0, r0, 7);
            for n in 1..5400u32 {
                let (t, s) = (t0 + SEC * (2 * n), f64::from(2 * n));
                let before = c.at(t);
                let delay = Duration::from_millis(u64::from(n * 7 % 10) * 10);
                c.reanchor(t, receiver(s) - fp_from_duration(delay));
                let error = diff_ms(c.at(t), receiver(s));
                assert!((-3.0..8.0).contains(&error), "{ppm} ppm, {s} s: {error} ms");
                let step = diff_ms(c.at(t), before);
                assert!(step >= -0.51, "{ppm} ppm, {s} s: {step} ms back at once");
            }
        }
    }

    /// A new clock id brings its own time, also when that is far behind.
    #[test]
    fn a_new_timeline_starts_over() {
        let t0 = Instant::now();
        let c = Arc::new(PtpClock::new(t0, fp_from_ms(9_000_000), 7));
        let timeline = Timeline::Ptp(c.clone());
        c.set_timeline(7);
        c.reanchor(t0 + SEC, fp_from_ms(8_000_000));
        assert_eq!((timeline.generation(), timeline.timeline_id()), (0, 7));
        assert!(timeline.at(t0 + SEC) > fp_from_ms(9_000_000));
        c.set_timeline(9);
        c.reanchor(t0 + SEC, fp_from_ms(5_000));
        assert_eq!((timeline.generation(), timeline.timeline_id()), (1, 9));
        assert_eq!(timeline.at(t0 + SEC * 2), fp_from_ms(6_000));
    }

    #[test]
    fn ntp_responder_packets() {
        let mut req = [0u8; 32];
        req[0] = 0x80;
        req[1] = 0xd2;
        req[2..4].copy_from_slice(&7u16.to_be_bytes());
        req[24..32].copy_from_slice(&0x83aa_0000_1234_5678u64.to_be_bytes());
        let r = ntp_reply(&req, 0x1111, 0x2222).unwrap();
        assert_eq!(&r[..8], &[0x80, 0xd3, 0, 7, 0, 0, 0, 0]);
        assert_eq!(&r[8..16], &0x83aa_0000_1234_5678u64.to_be_bytes());
        assert_eq!(&r[16..24], &0x1111u64.to_be_bytes());
        assert_eq!(&r[24..32], &0x2222u64.to_be_bytes());
        // Replies, short packets and other types are ignored.
        assert!(ntp_reply(&r, 1, 2).is_none());
        assert!(ntp_reply(&req[..31], 1, 2).is_none());
        let q = ntp_request(2, 0xabcd);
        assert_eq!(&q[..4], &[0x80, 0xd2, 0, 2]);
        assert_eq!(&q[24..], &0xabcdu64.to_be_bytes());
    }

    #[test]
    fn ntp_responder_answers_over_udp() {
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = sock.local_addr().unwrap();
        let _r = NtpResponder::start(sock, addr.ip()).unwrap();
        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        client.send_to(&ntp_request(5, 42), addr).unwrap();
        let mut buf = [0u8; 64];
        let (n, _) = client.recv_from(&mut buf).unwrap();
        assert_eq!(n, 32);
        assert_eq!(buf[1], 0xd3);
        assert_eq!(&buf[8..16], &42u64.to_be_bytes());
        let recv = u64::from_be_bytes(buf[16..24].try_into().unwrap());
        assert!(recv >> 32 >= NTP_EPOCH_OFFSET);
    }

    /// How many requests a receiver gets that asks by itself or not, and how
    /// long that takes. It answers or not.
    fn initiate(asks: bool, answers: bool) -> (usize, Duration) {
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = sock.local_addr().unwrap();
        let responder = NtpResponder::start(sock.try_clone().unwrap(), addr.ip()).unwrap();
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let to = receiver.local_addr().unwrap();
        if asks {
            receiver.send_to(&ntp_request(1, 42), addr).unwrap();
        }
        let thread = std::thread::spawn(move || {
            let wait = Some(Duration::from_millis(600));
            receiver.set_read_timeout(wait).unwrap();
            let (mut buf, mut requests) = ([0; 64], 0);
            while let Ok((n, from)) = receiver.recv_from(&mut buf) {
                if let Some(reply) = ntp_reply(&buf[..n], 1, 2) {
                    requests += 1;
                    if answers {
                        receiver.send_to(&reply, from).unwrap();
                    }
                }
            }
            requests
        });
        let begun = Instant::now();
        responder.initiate(&sock, to);
        let time = begun.elapsed();
        (thread.join().unwrap(), time)
    }

    #[test]
    fn a_receiver_that_asks_by_itself_is_not_asked() {
        let (requests, time) = initiate(true, true);
        assert_eq!(requests, 0);
        assert!(time < ASKS_ITSELF, "{time:?}");
        let (requests, time) = initiate(false, true);
        assert_eq!(requests, 1);
        assert!(time < ASKS_ITSELF * 2, "{time:?}");
        let (requests, time) = initiate(false, false);
        assert_eq!(requests, 3);
        assert!(time < ASKS_ITSELF * 4, "{time:?}");
    }
}
