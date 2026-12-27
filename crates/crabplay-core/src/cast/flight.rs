//! One stream on its way to the receiver: frames that wait to be sent, and
//! those that were sent, until the receiver says that they arrived.
//!
//! UDP loses packets, and a receiver goes on to a frame only when it has all
//! of the one before. So every packet is kept to be sent again. If frames
//! still do not get through in time, new ones wait, and are left out up to
//! the next key frame once they are late: the receiver skips to that, too.
//!
//! Sources: openscreen (BSD-3-Clause) `cast/streaming/impl/sender_impl.cc`,
//! `receiver_impl.cc`.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use super::rtcp::{self, Said};
use super::rtp::Packetizer;
use crate::types::{KeyframeNeed, TrackKind, VideoProgress};

/// The most frames on their way: their numbers are cut to 8 bits, and
/// receivers keep no more.
const MAX_IN_FLIGHT: usize = 120;
/// How long frames may be on their way before new ones wait, at least.
const MIN_WINDOW: Duration = Duration::from_millis(82);
/// How often receivers say which packets they miss.
const ASKED_AGAIN: Duration = Duration::from_millis(30);
/// A packet that was sent less than this ago may still arrive, however fast
/// the network answers.
const MIN_RESEND: Duration = Duration::from_millis(20);
/// Frames are not given up as late before they waited this long: with a very
/// short delay, all would be.
const MIN_WAIT_BEFORE_DROP: Duration = Duration::from_millis(100);
/// How long a frame that was given up counts as congestion, for those who
/// only look now and then.
const REMEMBER_DROP: Duration = Duration::from_millis(500);
/// Frames of a file come early. Some receivers play sound late for good that
/// came much earlier than it is played.
const AHEAD: Duration = Duration::from_millis(60);
/// Frames that wait, and their bytes, before new ones are refused.
const MAX_WAITING: usize = 256;
const MAX_WAITING_BYTES: usize = 8 << 20;
/// The shortest time between two key frames that the receiver asks for.
const MIN_KEYFRAME_INTERVAL: Duration = Duration::from_millis(500);
/// A receiver that says nothing for so long is out of reach: they talk twice a
/// second, whatever they get.
const OUTAGE: Duration = Duration::from_secs(1);
/// How often the receiver is told the time, and until it says that it knows.
const REPORT: Duration = Duration::from_millis(500);
const FIRST_REPORTS: Duration = Duration::from_millis(50);

/// A frame to send.
pub struct Frame {
    pub data: Vec<u8>,
    /// It does not need the frames before it.
    pub keyframe: bool,
    pub timestamp: u32,
    pub captured: Instant,
}

struct Waiting {
    frame: Frame,
    since: Instant,
}

/// A frame on its way.
struct Sent {
    keyframe: bool,
    captured: Instant,
    /// When it began to wait, and to be sent.
    since: Instant,
    began: Instant,
    /// None once it arrived.
    packets: Vec<Packet>,
}

struct Packet {
    data: Vec<u8>,
    /// When it was sent last.
    sent: Option<Instant>,
    /// It has to be sent, for the first time or again.
    due: bool,
}

pub struct Track {
    packetizer: Packetizer,
    /// From capture to playout.
    delay: Duration,
    waiting: VecDeque<Waiting>,
    waiting_bytes: usize,
    /// By their numbers, the first of which is `arrived`.
    flight: VecDeque<Sent>,
    /// How many frames the receiver has, or has given up.
    arrived: u32,
    /// How many it knows of.
    known: u32,
    /// The receiver's time when it last said something.
    said_at: u64,
    reported: Option<Instant>,
    /// Packets sent, and the bytes in them.
    packets: u32,
    bytes: u32,
    /// A frame is missing that the next ones build on.
    broken: bool,
    /// The receiver wants a key frame.
    asked: bool,
    keyframe_at: Option<Instant>,
    progress: VideoProgress,
    /// Frames that the receiver got too late, or never.
    late: u64,
    /// When it last said something, and how many were late since.
    heard: Option<Instant>,
    late_since: u64,
    /// When frames were last given up, and how long the first had waited.
    dropped: Option<(Instant, Duration)>,
}

impl Track {
    pub fn new(packetizer: Packetizer, delay: Duration) -> Track {
        Track {
            packetizer,
            delay,
            waiting: VecDeque::new(),
            waiting_bytes: 0,
            flight: VecDeque::new(),
            arrived: 0,
            known: 0,
            said_at: 0,
            reported: None,
            packets: 0,
            bytes: 0,
            broken: true,
            asked: false,
            keyframe_at: None,
            progress: VideoProgress::default(),
            late: 0,
            heard: None,
            late_since: 0,
            dropped: None,
        }
    }

    /// Ticks per second in its timestamps.
    pub fn rate(&self) -> u32 {
        self.packetizer.stream().rate()
    }

    /// Queues `frame`; false when it is left out.
    pub fn push(&mut self, frame: Frame, now: Instant) -> bool {
        if frame.keyframe {
            self.broken = false;
            self.asked = false;
            self.keyframe_at = Some(now);
        } else if self.broken {
            return false;
        }
        let bytes = self.waiting_bytes + frame.data.len();
        if self.waiting.len() >= MAX_WAITING || bytes > MAX_WAITING_BYTES {
            self.broken = true;
            return false;
        }
        self.waiting_bytes = bytes;
        // An early frame waits by choice.
        let since = frame.captured.checked_sub(AHEAD).unwrap_or(now).max(now);
        self.waiting.push_back(Waiting { frame, since });
        true
    }

    pub fn keyframe_need(&self) -> KeyframeNeed {
        match (self.broken, self.asked) {
            (true, _) => KeyframeNeed::Required,
            (_, true) => KeyframeNeed::Wanted,
            _ => KeyframeNeed::None,
        }
    }

    /// Whether it is too late to show what was captured then.
    fn is_late(&self, captured: Instant, since: Instant, now: Instant) -> bool {
        now > captured + self.delay && now.duration_since(since) > MIN_WAIT_BEFORE_DROP
    }

    /// Gives up the waiting frames up to the next key frame if the first one
    /// is late: sending it would only make the others late, too.
    pub fn drop_late(&mut self, now: Instant) {
        let Some(first) = self.waiting.front() else {
            return;
        };
        if !self.is_late(first.frame.captured, first.since, now) {
            return;
        }
        self.dropped = Some((now, now.duration_since(first.since)));
        let mut later = self.waiting.iter().skip(1);
        let count = later.position(|w| w.frame.keyframe).map(|i| i + 1);
        self.broken |= count.is_none();
        let count = count.unwrap_or(self.waiting.len());
        self.waiting.drain(..count);
        self.waiting_bytes = self.waiting.iter().map(|w| w.frame.data.len()).sum();
        self.progress.dropped += count as u64;
        self.late_since += count as u64;
        debug!(
            "cast: gave up {count} {:?} frames",
            self.packetizer.stream().kind
        );
    }

    /// Whether the next waiting frame may go now. `rtt`: how long a packet
    /// and its answer take.
    fn may_begin(&self, now: Instant, rtt: Duration) -> bool {
        let Some(next) = self.waiting.front().map(|w| &w.frame) else {
            return false;
        };
        if next.captured > now + AHEAD || self.flight.len() >= MAX_IN_FLIGHT {
            return false;
        }
        let Some(oldest) = self.flight.front() else {
            return true;
        };
        let longest = self.delay.max(MIN_WINDOW);
        let window = match self.packetizer.stream().kind {
            // On a network that takes long to answer, it takes longer until
            // a lost packet is there. Otherwise it is slow, and more frames
            // would only wait in its queues.
            TrackKind::Video => (rtt * 2 + ASKED_AGAIN).clamp(MIN_WINDOW, longest),
            // It needs no room that the picture could use.
            TrackKind::Audio => longest,
        };
        now.duration_since(oldest.began) <= window
            // The receiver goes on with this one when the others are late.
            || (next.keyframe && self.is_late(oldest.captured, oldest.since, now))
    }

    fn begin(&mut self, now: Instant) {
        let Some(Waiting { frame, since }) = self.waiting.pop_front() else {
            return;
        };
        self.waiting_bytes -= frame.data.len();
        let id = self.sent();
        let (keyframe, captured) = (frame.keyframe, frame.captured);
        let packets = self
            .packetizer
            .packets(id, keyframe, frame.timestamp, frame.data);
        let packets = packets.into_iter().map(|data| Packet {
            data,
            sent: None,
            due: true,
        });
        self.flight.push_back(Sent {
            keyframe,
            captured,
            since,
            began: now,
            packets: packets.collect(),
        });
    }

    /// How many frames were sent, which is the number of the next one.
    fn sent(&self) -> u32 {
        self.arrived + self.flight.len() as u32
    }

    /// The packet to send now, if there is one.
    pub fn next_packet(&mut self, now: Instant, rtt: Duration) -> Option<Vec<u8>> {
        if let Some(packet) = self.due_packet(now) {
            return Some(packet);
        }
        if self.may_begin(now, rtt) {
            self.begin(now);
            return self.due_packet(now);
        }
        self.reminder(now, rtt)
    }

    fn due_packet(&mut self, now: Instant) -> Option<Vec<u8>> {
        // The oldest first, as the others wait for it. Once it is late, the
        // last key frame helps more.
        let first = self.flight.front()?;
        let start = match self.is_late(first.captured, first.since, now) {
            true => self.flight.iter().rposition(|f| f.keyframe).unwrap_or(0),
            false => 0,
        };
        let mut order = (start..self.flight.len()).chain(0..start);
        let (frame, number) = order.find_map(|i| {
            let due = self.flight[i].packets.iter().position(|p| p.due);
            Some((i, due?))
        })?;
        let packets = &mut self.flight[frame].packets;
        if number + 1 == packets.len() && packets[number].sent.is_none() {
            self.progress.sent += 1;
        }
        Some(self.send(frame, number, now))
    }

    fn send(&mut self, frame: usize, number: usize, now: Instant) -> Vec<u8> {
        let packet = &mut self.flight[frame].packets[number];
        packet.due = false;
        packet.sent = Some(now);
        let len = packet.data.len();
        self.packets = self.packets.wrapping_add(1);
        self.bytes = self.bytes.wrapping_add(len as u32);
        self.progress.bytes_sent += len as u64;
        packet.data.clone()
    }

    /// If the receiver has not mentioned the last frame for a while, the
    /// packet that makes it notice that something is missing: with a still
    /// picture, nothing else would.
    fn reminder(&mut self, now: Instant, rtt: Duration) -> Option<Vec<u8>> {
        let last = self.flight.len().checked_sub(1)?;
        let number = self.flight[last].packets.len().checked_sub(1)?;
        let sent = self.flight[last].packets[number].sent?;
        let patience = (self.delay / 20).max(rtt * 2).max(MIN_RESEND);
        let due = self.known < self.sent() && now.duration_since(sent) > patience;
        due.then(|| self.send(last, number, now))
    }

    /// Tells the receiver, if it is time to, that `timestamp` is now.
    pub fn report(&mut self, now: Instant, timestamp: u32, answered: bool) -> Option<Vec<u8>> {
        let interval = if answered { REPORT } else { FIRST_REPORTS };
        let due = |t: Instant| now.duration_since(t) >= interval;
        if !self.reported.is_none_or(due) {
            return None;
        }
        self.reported = Some(now);
        let ssrc = self.packetizer.stream().ssrc;
        Some(rtcp::sender_report(
            ssrc,
            now,
            timestamp,
            self.packets,
            self.bytes,
        ))
    }

    /// Takes in `packet` from the receiver. Returns what it says about this
    /// stream, unless that is out of date.
    pub fn receive(&mut self, packet: &[u8], now: Instant, rtt: Duration) -> Option<Said> {
        let said = rtcp::parse(packet, self.packetizer.stream().ssrc)?;
        if said.at.is_some_and(|at| at < self.said_at) {
            return None;
        }
        self.said_at = said.at.unwrap_or(self.said_at);
        // What an outage made late would have been so with any delay.
        let late = std::mem::take(&mut self.late_since);
        if self.heard.is_some_and(|t| now.duration_since(t) < OUTAGE) {
            self.late += late;
        }
        self.heard = Some(now);
        if let Some(feedback) = &said.feedback {
            self.take_in(feedback, now, rtt);
        }
        if said.picture_lost {
            self.ask(now);
        }
        Some(said)
    }

    fn take_in(&mut self, feedback: &rtcp::Feedback, now: Instant, rtt: Duration) {
        let sent = self.sent();
        // It is one of the last 256 frames, or the one before the first.
        let since = (sent as u8)
            .wrapping_sub(1)
            .wrapping_sub(feedback.checkpoint);
        let Some(arrived) = sent.checked_sub(since.into()) else {
            return;
        };
        if arrived < self.arrived {
            return;
        }
        for i in 0..arrived - self.arrived {
            self.arrive(i as usize, now, rtt);
        }
        self.flight.drain(..(arrived - self.arrived) as usize);
        self.arrived = arrived;
        self.known = self.known.max(arrived);
        for after in &feedback.complete {
            let i = *after as usize - 1;
            if i < self.flight.len() {
                self.arrive(i, now, rtt);
                self.known = self.known.max(arrived + *after);
            }
        }
        for lost in &feedback.lost {
            let i = lost.frame.wrapping_sub(arrived as u8);
            let Some(frame) = self.flight.get_mut(usize::from(i)) else {
                continue;
            };
            self.known = self.known.max(arrived + u32::from(i) + 1);
            for (number, packet) in frame.packets.iter_mut().enumerate() {
                let old = |t| now.duration_since(t) > rtt.max(MIN_RESEND);
                packet.due |= lost.has(number) && packet.sent.is_some_and(old);
            }
        }
    }

    /// The receiver has a frame, or skipped it.
    fn arrive(&mut self, i: usize, now: Instant, rtt: Duration) {
        let frame = &mut self.flight[i];
        if !frame.packets.is_empty() {
            frame.packets = Vec::new();
            self.late_since += u64::from(now > frame.captured + self.delay + rtt / 2);
        }
    }

    /// The receiver needs a key frame. It repeats that until it has one.
    fn ask(&mut self, now: Instant) {
        let on_its_way =
            self.waiting.iter().any(|w| w.frame.keyframe) || self.flight.iter().any(|f| f.keyframe);
        let interval = MIN_KEYFRAME_INTERVAL.max(self.delay * 6);
        let long_ago = |t| now.duration_since(t) > interval;
        if !on_its_way && self.keyframe_at.is_none_or(long_ago) {
            debug!("cast: the receiver asks for a key frame");
            self.asked = true;
        }
    }

    /// How far it is. A frame that only waits for the receiver's answer does
    /// not count as waiting for the network.
    pub fn progress(&self, now: Instant, rtt: Duration) -> VideoProgress {
        let flying = self.flight.iter().find(|f| !f.packets.is_empty());
        let since = flying.map(|f| f.since);
        let since = since.or_else(|| Some(self.waiting.front()?.since));
        let waits = since.map_or(Duration::ZERO, |t| now.saturating_duration_since(t));
        let waited = self.dropped.filter(|(at, _)| now - *at < REMEMBER_DROP);
        let waited = waited.map_or(Duration::ZERO, |(_, waited)| waited);
        VideoProgress {
            backlog: waits.saturating_sub(rtt).max(waited),
            ..self.progress
        }
    }

    /// How many frames the receiver has, or has given up, and how many of
    /// all it could not show in time, though it was there.
    pub fn result(&self) -> (u64, u64) {
        (self.arrived.into(), self.late)
    }
}

#[cfg(test)]
mod tests {
    use super::super::offer::Stream;
    use super::super::rtp::ALL;
    use super::*;
    use crate::codec::fuzz::Rng;

    const RTT: Duration = Duration::from_millis(5);

    const fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    struct Test {
        track: Track,
        start: Instant,
        ssrc: u32,
        /// Tells the packets of the receiver apart.
        said: u64,
    }

    impl Test {
        fn new(kind: TrackKind) -> Test {
            let stream = Stream::new(kind).unwrap();
            Test {
                ssrc: stream.ssrc,
                track: Track::new(Packetizer::new(stream, false, 0), ms(120)),
                start: Instant::now(),
                said: 0,
            }
        }

        fn at(&self, at: u64) -> Instant {
            self.start + ms(at)
        }

        /// A frame of three packets that is captured and pushed at `at`.
        fn push(&mut self, at: u64, keyframe: bool) -> bool {
            let frame = Frame {
                data: vec![0; 4000],
                keyframe,
                timestamp: at as u32,
                captured: self.at(at),
            };
            self.track.push(frame, self.at(at))
        }

        /// The packets that go out at `at`: of which frame, and which one.
        fn sent(&mut self, at: u64) -> Vec<(u8, u8)> {
            let now = self.at(at);
            self.track.drop_late(now);
            std::iter::from_fn(|| self.track.next_packet(now, RTT))
                .map(|p| (p[13], p[15]))
                .collect()
        }

        fn hears(&mut self, at: u64, checkpoint: u8, lost: &[(u8, u16, u8)], complete: &[u32]) {
            self.said += 1;
            let time = self.at(at) + Duration::from_micros(self.said);
            let packet =
                rtcp::tests::write(self.ssrc, time, None, checkpoint, lost, complete, false);
            assert!(self.track.receive(&packet, self.at(at), RTT).is_some());
        }
    }

    const WHOLE: [u8; 3] = [0, 1, 2];

    fn frame(id: u8) -> [(u8, u8); 3] {
        WHOLE.map(|packet| (id, packet))
    }

    #[test]
    fn missing_packets_are_sent_again() {
        let mut t = Test::new(TrackKind::Video);
        assert!(!t.push(0, false), "nothing to build on");
        assert_eq!(t.track.keyframe_need(), KeyframeNeed::Required);
        assert!(t.push(0, true));
        assert_eq!(t.track.keyframe_need(), KeyframeNeed::None);
        assert_eq!(t.sent(0), frame(0));
        assert!(t.push(33, false));
        assert_eq!(t.sent(33), frame(1));

        // They may still be on their way.
        t.hears(40, 255, &[(0, 1, 1)], &[2]);
        assert_eq!(t.sent(40), [(0, 1), (0, 2)]);
        t.hears(50, 255, &[(0, 1, 0)], &[2]);
        assert_eq!(t.sent(50), []);
        t.hears(70, 255, &[(0, ALL, 0), (7, 3, 0)], &[]);
        assert_eq!(t.sent(70), frame(0));
        assert_eq!(t.track.progress(t.at(70), RTT).backlog, ms(65));

        t.hears(80, 1, &[], &[]);
        let progress = t.track.progress(t.at(80), RTT);
        assert_eq!((progress.sent, progress.dropped), (2, 0));
        assert_eq!(progress.backlog, Duration::ZERO);
        assert!(progress.bytes_sent > 11 * 1000);
        assert_eq!(t.track.result(), (2, 0));
        // What is older says nothing.
        let old = rtcp::tests::write(t.ssrc, t.start, None, 0, &[], &[], true);
        assert!(t.track.receive(&old, t.at(90), RTT).is_none());
        assert_eq!(t.track.keyframe_need(), KeyframeNeed::None);
    }

    #[test]
    fn the_last_packet_reminds_of_a_lost_frame() {
        let mut t = Test::new(TrackKind::Video);
        t.push(0, true);
        assert_eq!(t.sent(0), frame(0));
        assert_eq!(t.sent(15), []);
        assert_eq!(t.sent(21), [(0, 2)]);
        assert_eq!(t.sent(30), []);
        // Now it knows, whatever is missing.
        t.hears(35, 255, &[(0, 0, 0)], &[]);
        assert_eq!(t.sent(35), [(0, 0)]);
        assert_eq!(t.sent(60), []);
    }

    #[test]
    fn a_network_that_carries_nothing_gets_no_more() {
        let mut t = Test::new(TrackKind::Video);
        let mut sent = Vec::new();
        for i in 0..30 {
            // A key frame every half second.
            t.push(i * 33, i % 15 == 0);
            sent.extend(t.sent(i * 33));
        }
        // The first ones, and then only what the receiver can skip to.
        let mut ids: Vec<u8> = sent.iter().map(|(id, _)| *id).collect();
        ids.dedup();
        assert_eq!(ids, [0, 1, 2, 3]);
        let progress = t.track.progress(t.at(990), RTT);
        assert!(progress.dropped >= 10, "{progress:?}");
        assert!(progress.backlog > ms(500), "{progress:?}");
        assert_eq!(t.track.keyframe_need(), KeyframeNeed::Required);
        assert!(!t.push(990, false));

        // It is back, and knows only of the first frame. The last one comes
        // first.
        t.hears(1000, 255, &[(0, ALL, 0), (3, ALL, 0)], &[]);
        assert_eq!(t.sent(1000)[..4], [(3, 0), (3, 1), (3, 2), (0, 0)]);
        t.hears(1010, 3, &[], &[]);
        t.push(1020, true);
        assert_eq!(t.sent(1020), frame(4));
        assert_eq!(t.track.result().0, 4);
    }

    /// Nothing would have been in time then, whatever the delay.
    #[test]
    fn an_outage_does_not_count_as_late() {
        let mut t = Test::new(TrackKind::Video);
        let mut late = |from: u64, talks: bool| {
            for at in (from..from + 5000).step_by(33) {
                t.push(at, t.track.keyframe_need() != KeyframeNeed::None);
                t.sent(at);
                if talks {
                    let last = t.track.sent().wrapping_sub(1) as u8;
                    t.hears(at + 1, last.wrapping_sub(1), &[(last, ALL, 0)], &[]);
                }
            }
            t.track.result().1
        };
        assert_eq!(late(0, false), 0);
        let slow = late(5000, true);
        assert!(slow > 20, "{slow}");
        assert_eq!(late(10_000, false), slow);
    }

    #[test]
    fn frames_that_waited_too_long_are_left_out() {
        let mut t = Test::new(TrackKind::Video);
        t.push(0, true);
        t.sent(0);
        for (at, keyframe) in [(100, false), (110, false), (120, true), (130, false)] {
            assert!(t.push(at, keyframe));
            assert_eq!(t.sent(at).iter().filter(|p| p.0 > 0).count(), 0);
        }
        t.hears(225, 0, &[], &[]);
        // The first of them is late by now. The key frame is in time.
        assert_eq!(t.sent(225), [frame(1), frame(2)].concat());
        assert_eq!(t.track.progress(t.at(225), RTT).dropped, 2);
        // Those who look later still see it.
        assert!(t.track.progress(t.at(400), RTT).backlog >= ms(120));
        t.hears(230, 2, &[], &[]);
        assert_eq!(t.track.progress(t.at(800), RTT).backlog, Duration::ZERO);
    }

    #[test]
    fn a_receiver_may_need_a_key_frame() {
        let mut t = Test::new(TrackKind::Video);
        let lost = |t: &mut Test, at: u64| {
            t.track.ask(t.at(at));
            t.track.keyframe_need()
        };
        t.push(0, true);
        assert_eq!(lost(&mut t, 1), KeyframeNeed::None, "it waits to be sent");
        t.sent(1);
        assert_eq!(lost(&mut t, 2), KeyframeNeed::None, "it is on its way");
        t.hears(10, 0, &[], &[]);
        assert_eq!(lost(&mut t, 700), KeyframeNeed::None, "too soon");
        assert_eq!(lost(&mut t, 721), KeyframeNeed::Wanted);
        assert!(t.push(730, false));
        assert!(t.push(740, true));
        assert_eq!(t.track.keyframe_need(), KeyframeNeed::None);
    }

    /// As those of a file do.
    #[test]
    fn frames_that_come_early_wait() {
        let mut t = Test::new(TrackKind::Audio);
        let frame = |captured| Frame {
            data: vec![0; 10],
            keyframe: true,
            timestamp: 0,
            captured,
        };
        assert!(t.track.push(frame(t.at(500)), t.start));
        assert_eq!(t.sent(430), []);
        assert_eq!(t.track.progress(t.at(430), RTT).backlog, Duration::ZERO);
        assert_eq!(t.sent(440), [(0, 0)]);
    }

    /// The numbers in the packets are only the last bits.
    #[test]
    fn numbers_wrap_around() {
        let mut t = Test::new(TrackKind::Audio);
        for i in 0..70_000u64 {
            let at = i * 10;
            t.push(at, true);
            assert_eq!(t.sent(at), frame(i as u8));
            if i % 3 == 0 {
                t.hears(at + 1, i as u8, &[], &[]);
            }
        }
        t.hears(700_001, 69_999u32 as u8, &[], &[]);
        assert_eq!(t.track.result(), (70_000, 0));
    }

    #[test]
    fn whatever_the_receiver_says_does_no_harm() {
        let mut rng = Rng::new(5);
        let mut t = Test::new(TrackKind::Video);
        for i in 0..20_000 {
            t.push(i, i % 7 == 0);
            t.sent(i);
            let lost = [(i as u8, 1, 3), (i as u8 / 2, ALL, 0)];
            let time = t.at(i);
            let packet = rtcp::tests::write(t.ssrc, time, None, i as u8, &lost, &[2, 9], true);
            let mut packet = rng.mutate(&packet);
            // It would only be out of date from then on.
            t.track.said_at = 0;
            t.track.receive(&packet, time, RTT);
            packet.truncate(10);
            t.track.receive(&packet, time, RTT);
            assert!(t.track.flight.len() <= MAX_IN_FLIGHT);
            assert!(t.track.waiting.len() <= MAX_WAITING);
        }
    }
}
