//! The media: pictures and sound become one transport stream, which a thread
//! sends in RTP packets over UDP.
//!
//! A picture leaves in small bursts, because a keyframe sent at once overruns
//! the receiver's buffers. Sound goes in between, so it does not wait for
//! large pictures, nor they for it. The receiver does not say what it lost, but
//! a wireless network that is too slow holds the packets back here: pictures
//! that wait too long are dropped, up to the next keyframe, and so is sound
//! that is due before it leaves.
//!
//! Receivers expect sound all the time once it was announced. Whatever does
//! not come in time from the source is replaced by silence.
//!
//! Sources: Miracast Specification 2.3, Annex B.2 (RTP); RFC 2250 (MPEG-TS in
//! RTP), RFC 3550.

use std::collections::VecDeque;
use std::io::{self, ErrorKind as IoError};
use std::net::UdpSocket;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::crypto::ring::random_array;
use crate::error::{Error, Result};
use crate::media::aac;
use crate::media::h264::AvcConfig;
use crate::media::ts::{self, Muxer, Pcr, Sound};
use crate::types::{KeyframeNeed, VideoProgress, VIDEO_CLOCK_RATE};
use crate::util::time::rescale;

/// The sample rate of all sound.
pub const SOUND_RATE: u32 = 48_000;

/// Transport packets in an RTP packet: as many as fit into Ethernet's 1500
/// bytes.
const PAYLOAD: usize = 7 * ts::PACKET;
const RTP_HEADER: usize = 12;
/// RTP packets that leave together.
const BURST: usize = 8;
/// The same between two frames of sound that wait. LPCM has two packets in
/// each, so it stays whole as long as the network carries half as much again
/// as that.
const SMALL_BURST: usize = 1;
/// How fast a picture leaves, in bits per second: several times as fast as
/// pictures come, and slow enough for Wi-Fi.
const PACE: u64 = 40_000_000;
/// The kernel's send buffer. A larger one would hide how long packets wait.
const SEND_BUFFER: usize = 64 << 10;
/// How long a send may wait for room in it, and how often sound tries: it is
/// small, and a gap in it is worse than one in the picture.
const SEND_TIMEOUT: Duration = Duration::from_millis(20);
const SOUND_TRIES: u32 = 3;
/// Video in IP's type of service, which Wi-Fi sends before other traffic.
const VIDEO_TOS: u32 = 0xa0;

/// A picture that waited longer (and longer than the delay) is dropped.
const MAX_WAIT: Duration = Duration::from_millis(200);
/// One that began to leave gets this long, or a slow network would never
/// show anything.
const MAX_SENDING: Duration = Duration::from_secs(1);
/// Limits of the queues, far above what the times allow.
const MAX_PICTURES: usize = 64;
const MAX_SOUND: usize = 200;

/// How often to see whether tables and clock are due.
const TICK: Duration = Duration::from_millis(25);
/// Silence replaces sound that is due this soon.
const GUARD: u64 = ticks(Duration::from_millis(20));
/// Frames of sound that come too late in a row before a warning.
const LATE_FRAMES: u32 = 100;

/// When a receiver gets keyframes besides those that it needs: at first it
/// may still be starting its player and lose what comes.
const EXTRA_KEYFRAMES: [Duration; 2] = [Duration::from_millis(500), Duration::from_millis(1500)];
/// Between two keyframes that a receiver asks for.
const KEYFRAME_PAUSE: Duration = Duration::from_millis(300);
/// This many requests for keyframes within this time: the network loses
/// packets all the time.
const REQUESTS: usize = 3;
const REQUESTS_WITHIN: Duration = Duration::from_secs(3);
/// The congestion that this stands for.
const LOSS_BACKLOG: Duration = Duration::from_millis(150);

const fn ticks(d: Duration) -> u64 {
    d.as_micros() as u64 * VIDEO_CLOCK_RATE as u64 / 1_000_000
}

/// The clock of the stream, in 90 kHz ticks: those of the timestamps, and of
/// the time that the receiver sets its own clock by.
#[derive(Debug, Clone, Copy)]
pub struct Clock(Instant);

impl Clock {
    /// Sound may be a little older than the first picture.
    const START: u64 = VIDEO_CLOCK_RATE as u64;

    pub fn new() -> Clock {
        Clock(Instant::now())
    }

    pub fn at(self, t: Instant) -> u64 {
        match t.checked_duration_since(self.0) {
            Some(since) => Self::START + ticks(since),
            None => Self::START.saturating_sub(ticks(self.0 - t)),
        }
    }
}

/// Where the packets go: a UDP socket, or a slow network in tests.
pub trait Wire: Send {
    /// [`WouldBlock`](IoError::WouldBlock): it takes nothing for now.
    fn send(&self, packet: &[u8]) -> io::Result<()>;
}

impl Wire for UdpSocket {
    fn send(&self, packet: &[u8]) -> io::Result<()> {
        UdpSocket::send(self, packet).map(drop)
    }
}

/// Prepares the socket for the stream.
pub fn tune(socket: &UdpSocket) -> Result<()> {
    let options = socket2::SockRef::from(socket);
    let tuned = options.set_send_buffer_size(SEND_BUFFER);
    // Not every system or network lets a program choose this.
    if let Err(e) = tuned.and_then(|()| options.set_tos_v4(VIDEO_TOS)) {
        debug!("miracast: socket options: {e}");
    }
    socket
        .set_write_timeout(Some(SEND_TIMEOUT))
        .map_err(|e| Error::io("miracast: socket options", e))
}

#[derive(Debug)]
pub struct Picture {
    pub queued: Instant,
    pub keyframe: bool,
    pub pts: u64,
    /// An access unit with 4-byte NAL lengths.
    pub data: Vec<u8>,
}

/// An encoded frame of the sound.
#[derive(Debug)]
pub struct SoundFrame {
    pub pts: u64,
    pub data: Vec<u8>,
}

/// How a session ended that we did not stop.
#[derive(Debug)]
pub enum End {
    /// The receiver ended it.
    Finished,
    Failed(Error),
}

/// What the sink and its threads share.
#[derive(Default)]
pub struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
pub struct State {
    /// Since when the receiver wants the stream; `None` while it is paused.
    playing: Option<Instant>,
    /// We end the session.
    pub stopping: bool,
    pub end: Option<End>,
    pictures: VecDeque<Picture>,
    sound: VecDeque<SoundFrame>,
    /// When the picture that is being sent was queued.
    sending: Option<Instant>,
    /// Its successors cannot be decoded: they wait for a keyframe.
    need_keyframe: bool,
    last_keyframe: Option<Instant>,
    /// The latest requests for a keyframe, oldest first, and whether the last
    /// one is still open.
    requests: VecDeque<Instant>,
    requested: bool,
    sent: u64,
    bytes_sent: u64,
    dropped: u64,
    /// When the receiver last said something.
    pub heard: Option<Instant>,
}

impl Shared {
    pub fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Changes the state and wakes the threads.
    pub fn change(&self, f: impl FnOnce(&mut State)) {
        f(&mut self.lock());
        self.changed.notify_all();
    }
}

impl State {
    pub fn play(&mut self, now: Instant) {
        self.playing = Some(now);
        self.need_keyframe = true;
    }

    /// Nothing leaves until [`play`](Self::play).
    pub fn pause(&mut self) {
        self.playing = None;
        self.sound.clear();
        self.drop_pictures(false);
    }

    /// The receiver wants a keyframe.
    pub fn request_keyframe(&mut self, now: Instant) {
        self.requested = true;
        if self.requests.len() == REQUESTS {
            self.requests.pop_front();
        }
        self.requests.push_back(now);
    }

    pub fn keyframe_need(&self, now: Instant) -> KeyframeNeed {
        let Some(playing) = self.playing else {
            return KeyframeNeed::None;
        };
        if self.need_keyframe {
            return KeyframeNeed::Required;
        }
        let since = |t: Instant| now.saturating_duration_since(t);
        let extra = EXTRA_KEYFRAMES.iter().any(|after| {
            let due = playing + *after;
            now >= due && self.last_keyframe.is_some_and(|last| last < due)
        });
        let rested = self
            .last_keyframe
            .is_none_or(|last| since(last) >= KEYFRAME_PAUSE);
        match extra || self.requested && rested {
            true => KeyframeNeed::Wanted,
            false => KeyframeNeed::None,
        }
    }

    /// Queues a picture; false when it is of no use to the receiver.
    pub fn push_picture(&mut self, picture: Picture) -> bool {
        if self.playing.is_none() || self.need_keyframe && !picture.keyframe {
            return false;
        }
        if self.pictures.len() >= MAX_PICTURES {
            self.need_keyframe = true;
            return false;
        }
        if picture.keyframe {
            self.need_keyframe = false;
            self.requested = false;
            self.last_keyframe = Some(picture.queued);
        }
        self.pictures.push_back(picture);
        true
    }

    /// Queues sound; false when there is no room.
    pub fn push_sound(&mut self, frame: SoundFrame) -> bool {
        let room = self.playing.is_some() && self.sound.len() < MAX_SOUND;
        if room {
            self.sound.push_back(frame);
        }
        room
    }

    /// The next picture, unless it waited longer than `wait`: then the next
    /// keyframe, if there is one.
    fn next_picture(&mut self, now: Instant, wait: Duration) -> Option<Picture> {
        let late = |p: &Picture| now.saturating_duration_since(p.queued) > wait;
        if self.pictures.front().is_some_and(late) {
            // This one is lost, also if it is a keyframe.
            self.pictures.pop_front();
            self.dropped += 1;
            self.drop_pictures(true);
        }
        let picture = self.pictures.pop_front()?;
        self.sending = Some(picture.queued);
        Some(picture)
    }

    /// Drops what is queued, up to a keyframe with `resume`.
    fn drop_pictures(&mut self, resume: bool) {
        let keyframe = self.pictures.iter().position(|p| p.keyframe);
        let count = keyframe.filter(|_| resume).unwrap_or(self.pictures.len());
        self.pictures.drain(..count);
        self.dropped += count as u64;
        self.need_keyframe |= self.pictures.is_empty();
    }

    /// The picture that was being sent is out, with this many bytes, or was
    /// given up.
    fn finish_picture(&mut self, bytes: Option<usize>) {
        self.sending = None;
        match bytes {
            Some(bytes) => {
                self.sent += 1;
                self.bytes_sent += bytes as u64;
            }
            None => {
                self.dropped += 1;
                self.drop_pictures(true);
            }
        }
    }

    pub fn progress(&self, now: Instant) -> VideoProgress {
        let since = |t: Instant| now.saturating_duration_since(t);
        let oldest = self
            .sending
            .or_else(|| self.pictures.front().map(|p| p.queued));
        let mut backlog = oldest.map_or(Duration::ZERO, since);
        // Not while its player starts.
        let first = self.requests.front().filter(|t| {
            let settled = |playing: Instant| **t >= playing + REQUESTS_WITHIN;
            self.requests.len() == REQUESTS && self.playing.is_some_and(settled)
        });
        if first.is_some_and(|t| since(*t) < REQUESTS_WITHIN) {
            backlog = backlog.max(LOSS_BACKLOG);
        }
        VideoProgress {
            backlog,
            sent: self.sent,
            bytes_sent: self.bytes_sent,
            dropped: self.dropped,
            shown: self.heard,
        }
    }
}

/// The sound as the receiver hears it: one frame after the other.
struct SoundLine {
    /// The length of a frame in ticks.
    frame: u64,
    silence: Vec<u8>,
    /// When the frame after the last one is due.
    next: u64,
    /// Frames in a row that came too late.
    late: u32,
}

impl SoundLine {
    fn new(sound: Sound, next: u64) -> Result<SoundLine> {
        let (samples, silence) = match sound {
            Sound::Lpcm => (LPCM_FRAME, vec![0; LPCM_FRAME * 4]),
            Sound::Aac => {
                let mut encoder = aac::Encoder::new(SOUND_RATE)?;
                let quiet = [0; 2 * aac::FRAME];
                encoder.encode(aac::FRAME as u64, &quiet)?;
                let (_, silence) = encoder
                    .encode(2 * aac::FRAME as u64, &quiet)?
                    .ok_or_else(|| Error::process("the AAC encoder made nothing"))?;
                (aac::FRAME, silence)
            }
        };
        Ok(SoundLine {
            frame: rescale(samples as u64, SOUND_RATE, VIDEO_CLOCK_RATE),
            silence,
            next,
            late: 0,
        })
    }

    /// What to send at `now` for `frame`: maybe silence first. Nothing if
    /// silence has taken its place already, or if the network held it back
    /// until it was due.
    fn take(&mut self, frame: SoundFrame, now: u64) -> Vec<SoundFrame> {
        if frame.pts + self.frame / 2 < self.next {
            self.late += 1;
            if self.late == LATE_FRAMES {
                let ms = (self.next - frame.pts) / 90;
                warn!("miracast: no sound: it comes {ms} ms too late; a longer delay helps");
            }
            return Vec::new();
        }
        self.late = 0;
        if frame.pts < now {
            self.next = frame.pts + self.frame;
            return Vec::new();
        }
        let mut out = self.fill(now, frame.pts.saturating_sub(self.frame / 2));
        self.next = frame.pts + self.frame;
        out.push(frame);
        out
    }

    /// Silence for the frames that are due between `now` and `until`.
    fn fill(&mut self, now: u64, until: u64) -> Vec<SoundFrame> {
        self.next = self.next.max(now);
        let mut out = Vec::new();
        while self.next < until {
            out.push(SoundFrame {
                pts: self.next,
                data: self.silence.clone(),
            });
            self.next += self.frame;
        }
        out
    }
}

/// Samples per channel in a frame of LPCM: 10 ms.
pub const LPCM_FRAME: usize = 480;

/// The thread that sends the stream.
pub struct Sender {
    wire: Box<dyn Wire>,
    clock: Clock,
    muxer: Muxer,
    sound: Option<SoundLine>,
    /// How long a picture may wait.
    wait: Duration,
    /// The picture that is being sent, what is out of it, and when it was
    /// queued.
    picture: Vec<u8>,
    out: usize,
    queued: Instant,
    last_pts: u64,
    /// When the next burst may leave.
    next_burst: Instant,
    /// Sound went last: a burst comes first now, however much sound waits.
    sounded: bool,
    next_tick: Instant,
    sequence: u16,
    ssrc: [u8; 4],
}

enum Next {
    Sound(SoundFrame),
    /// The first packets of a picture, so many at most.
    Picture(Picture, usize),
    /// More of them.
    Burst(usize),
    Tick,
    Stop,
}

impl Sender {
    /// `lead`: how much later than taken pictures are shown.
    pub fn new(
        wire: Box<dyn Wire>,
        clock: Clock,
        config: AvcConfig,
        sound: Option<Sound>,
        lead: Duration,
    ) -> Result<Sender> {
        let now = Instant::now();
        let line = |sound| SoundLine::new(sound, clock.at(now) + GUARD);
        Ok(Sender {
            wire,
            clock,
            muxer: Muxer::new(config, sound, Pcr::Alone),
            sound: sound.map(line).transpose()?,
            wait: lead.max(MAX_WAIT),
            picture: Vec::new(),
            out: 0,
            queued: now,
            last_pts: 0,
            next_burst: now,
            sounded: false,
            next_tick: now,
            sequence: u16::from_le_bytes(random_array()?),
            ssrc: random_array()?,
        })
    }

    /// Sends what comes until the session ends.
    pub fn run(mut self, shared: &Shared) {
        loop {
            let done = match self.next(shared) {
                Next::Sound(frame) => {
                    let now = self.clock.at(Instant::now());
                    let frames = self.sound.as_mut().map(|line| line.take(frame, now));
                    self.send_sound(frames.unwrap_or_default());
                    Ok(())
                }
                Next::Picture(picture, packets) => self.begin(picture, packets, shared),
                Next::Burst(packets) => {
                    self.burst(packets, shared);
                    Ok(())
                }
                Next::Tick => {
                    self.tick();
                    Ok(())
                }
                Next::Stop => return,
            };
            if let Err(e) = done {
                shared.change(|st| st.end = Some(End::Failed(e)));
            }
        }
    }

    /// Waits for something to do.
    fn next(&mut self, shared: &Shared) -> Next {
        let mut st = shared.lock();
        loop {
            if st.stopping || st.end.is_some() {
                return Next::Stop;
            }
            let now = Instant::now();
            // A pause does not cut a picture.
            if st.playing.is_none() && self.picture.is_empty() {
                st = shared.changed.wait(st).unwrap_or_else(|e| e.into_inner());
                continue;
            }
            // The time in the first packet must not come after a later one.
            let begun = self.picture.is_empty() || self.out > 0;
            let burst_is_due = now >= self.next_burst;
            let sounded = std::mem::take(&mut self.sounded);
            if begun && !(sounded && burst_is_due) {
                if let Some(frame) = st.sound.pop_front() {
                    self.sounded = true;
                    return Next::Sound(frame);
                }
                if now >= self.next_tick {
                    return Next::Tick;
                }
            }
            let packets = match st.sound.is_empty() {
                true => BURST,
                false => SMALL_BURST,
            };
            let mut until = self.next_tick;
            if !burst_is_due {
                until = until.min(self.next_burst);
            } else if !self.picture.is_empty() {
                return Next::Burst(packets);
            } else if let Some(picture) = st.next_picture(now, self.wait) {
                return Next::Picture(picture, packets);
            } else if sounded {
                continue;
            }
            let wait = until.saturating_duration_since(now);
            st = shared
                .changed
                .wait_timeout(st, wait)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    fn begin(&mut self, picture: Picture, packets: usize, shared: &Shared) -> Result<()> {
        let now = self.clock.at(Instant::now());
        // Receivers go by the order of the timestamps, too.
        self.last_pts = picture.pts.max(self.last_pts + 1);
        self.queued = picture.queued;
        self.out = 0;
        self.picture.clear();
        self.muxer
            .video(&picture.data, self.last_pts, now, &mut self.picture)?;
        self.burst(packets, shared);
        Ok(())
    }

    /// Sends some `packets` of the picture.
    fn burst(&mut self, packets: usize, shared: &Shared) {
        let picture = std::mem::take(&mut self.picture);
        let mut bits = 0;
        for packet in picture[self.out..].chunks(PAYLOAD).take(packets) {
            if !self.send(packet) {
                break;
            }
            self.out += packet.len();
            bits += 8 * (RTP_HEADER + packet.len()) as u64;
        }
        let now = Instant::now();
        // It may catch up on one burst that left late.
        let took = Duration::from_micros(bits * 1_000_000 / PACE);
        self.next_burst = match bits {
            0 => now + Duration::from_millis(1),
            _ => (self.next_burst + took).max(now),
        };
        if self.out == picture.len() {
            shared.lock().finish_picture(Some(picture.len()));
        } else if now.saturating_duration_since(self.queued) > MAX_SENDING {
            debug!("miracast: the network is too slow; skipping to the next keyframe");
            shared.lock().finish_picture(None);
        } else {
            self.picture = picture;
        }
    }

    /// The tables, the clock and silence, as far as they are due.
    fn tick(&mut self) {
        let now = Instant::now();
        let time = self.clock.at(now);
        let mut packets = Vec::new();
        self.muxer.tick(time, &mut packets);
        for packet in packets.chunks(PAYLOAD) {
            self.send(packet);
        }
        self.next_tick = now + TICK;
        if let Some(line) = &mut self.sound {
            let silence = line.fill(time, time + GUARD);
            let next = line.next.saturating_sub(time + GUARD);
            let next = Duration::from_micros(next * 1000 / 90);
            self.next_tick = self.next_tick.min(now + next);
            self.send_sound(silence);
        }
    }

    fn send_sound(&mut self, frames: Vec<SoundFrame>) {
        for frame in frames {
            let now = self.clock.at(Instant::now());
            let mut packets = Vec::new();
            self.muxer.audio(&frame.data, frame.pts, now, &mut packets);
            for packet in packets.chunks(PAYLOAD) {
                let _sent = (0..SOUND_TRIES).any(|_| self.send(packet));
            }
        }
    }

    /// Sends one RTP packet; false when the network takes none.
    fn send(&mut self, payload: &[u8]) -> bool {
        // Version 2; the payload type for MPEG-TS. The timestamp is the time
        // of sending.
        let mut packet = Vec::with_capacity(RTP_HEADER + PAYLOAD);
        packet.extend([0x80, 33]);
        packet.extend(self.sequence.to_be_bytes());
        packet.extend((self.clock.at(Instant::now()) as u32).to_be_bytes());
        packet.extend(self.ssrc);
        packet.extend_from_slice(payload);
        match self.wire.send(&packet) {
            Err(e) if matches!(e.kind(), IoError::WouldBlock | IoError::TimedOut) => return false,
            // Lost, like others on their way. Whether the receiver is still
            // there shows on the control connection.
            Err(e) => trace!("miracast: send: {e}"),
            Ok(()) => {}
        }
        self.sequence = self.sequence.wrapping_add(1);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    fn picture(queued: Instant, keyframe: bool) -> Picture {
        Picture {
            queued,
            keyframe,
            pts: 0,
            data: Vec::new(),
        }
    }

    /// Playing since `start`, with a picture every 100 ms.
    fn playing(start: Instant, keyframes: &[bool]) -> State {
        let mut st = State::default();
        st.play(start);
        for (i, keyframe) in (0..).zip(keyframes) {
            assert!(st.push_picture(picture(start + 100 * i * MS, *keyframe)));
        }
        st
    }

    #[test]
    fn pictures_do_not_wait_for_long() {
        let start = Instant::now();
        let wait = 200 * MS;
        // In time.
        let mut st = playing(start, &[true, false, false]);
        assert_eq!(st.progress(start + 150 * MS).backlog, 150 * MS);
        let next = st.next_picture(start + 200 * MS, wait).unwrap();
        assert_eq!(next.queued, start);
        st.finish_picture(Some(10));
        let now = st.progress(start + 200 * MS);
        assert_eq!((now.sent, now.bytes_sent, now.dropped), (1, 10, 0));
        assert_eq!(now.backlog, 100 * MS);

        // Late: on to the next keyframe.
        let mut st = playing(start, &[true, false, false, true, false]);
        let next = st.next_picture(start + 400 * MS, wait).unwrap();
        assert_eq!(next.queued, start + 300 * MS);
        assert_eq!(st.progress(start).dropped, 3);

        // There is none: ask for one, and take nothing else until then.
        let mut st = playing(start, &[true, false]);
        assert!(st.next_picture(start + 300 * MS, wait).is_none());
        assert_eq!(st.keyframe_need(start), KeyframeNeed::Required);
        assert!(!st.push_picture(picture(start + 300 * MS, false)));
        assert!(st.push_picture(picture(start + 400 * MS, true)));
        assert_eq!(st.progress(start).dropped, 2);

        // The network took only a part of one: the others are no use.
        let mut st = playing(start, &[true, false]);
        st.next_picture(start, wait).unwrap();
        st.finish_picture(None);
        assert_eq!(st.keyframe_need(start), KeyframeNeed::Required);
        assert_eq!(st.progress(start).dropped, 2);
    }

    #[test]
    fn keyframes_on_request() {
        let start = Instant::now();
        let mut st = playing(start, &[]);
        let mut wanted_at = |requests: &[u32]| {
            let mut out = Vec::new();
            for ms in (0..4000).step_by(20) {
                let now = start + ms * MS;
                if requests.contains(&ms) {
                    st.request_keyframe(now);
                }
                let wanted = st.keyframe_need(now) != KeyframeNeed::None;
                out.extend(wanted.then_some(ms));
                assert!(st.push_picture(picture(now, wanted)));
                st.next_picture(now, MS).unwrap();
            }
            out
        };
        // The first one, two extra ones, and those asked for, but not at once
        // when there was one just now.
        assert_eq!(
            wanted_at(&[2000, 2100, 3000]),
            [0, 500, 1500, 2000, 2300, 3000]
        );
    }

    /// A network that loses packets carries less than we send.
    #[test]
    fn many_requests_are_congestion() {
        let start = Instant::now();
        let congested = |requests: [u32; 3], at: u32| {
            let mut st = playing(start, &[]);
            for ms in requests {
                st.request_keyframe(start + ms * MS);
            }
            st.progress(start + at * MS).backlog > Duration::ZERO
        };
        assert!(congested([4000, 5000, 6000], 6500));
        assert!(!congested([4000, 5000, 6000], 7500));
        // Now and then, or while its player starts.
        assert!(!congested([4000, 6000, 8000], 8000));
        assert!(!congested([100, 200, 300], 500));
    }

    #[test]
    fn silence_fills_what_is_missing() {
        let sound = |pts| SoundFrame { pts, data: vec![1] };
        let mut line = SoundLine::new(Sound::Lpcm, 9000).unwrap();
        let mut take = |pts| -> Vec<(u64, bool)> {
            let frames = line.take(sound(pts), 0);
            let silent = |f: SoundFrame| (f.pts, f.data.len() == 1920);
            frames.into_iter().map(silent).collect()
        };
        // Up to the first sound; then its own times, uneven as they are.
        let begin = [(9000, true), (9900, true), (10_810, false)];
        assert_eq!(take(10_810), begin);
        assert_eq!(take(11_700), [(11_700, false)]);
        assert_eq!(take(12_605), [(12_605, false)]);
        assert_eq!(take(14_400), [(13_505, true), (14_400, false)]);

        // It stays away: silence takes its place, also when it comes late.
        let filled: Vec<u64> = line.fill(0, 17_000).iter().map(|f| f.pts).collect();
        assert_eq!(filled, [15_300, 16_200]);
        assert!(line.take(sound(16_300), 0).is_empty());
        assert_eq!(line.take(sound(17_000), 0).len(), 1);
        // Not an hour of it after a pause.
        let hour = 3600 * 90_000;
        assert_eq!(line.fill(hour, hour + GUARD).len(), 2);

        // Neither sound nor silence for what the network held back.
        let late = hour + GUARD + 9000;
        assert!(line.take(sound(late - 900), late).is_empty());
        let next: Vec<u64> = line.take(sound(late), late).iter().map(|f| f.pts).collect();
        assert_eq!(next, [late]);

        let aac = SoundLine::new(Sound::Aac, 0).unwrap();
        assert_eq!((aac.frame, &aac.silence[..2]), (1920, &[0xff, 0xf1][..]));
    }
}
