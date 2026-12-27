//! What both sides say about a stream: we, which time its timestamps mean;
//! the receiver, which frames arrived and which packets it misses.
//!
//! Sources: openscreen (BSD-3-Clause) `cast/streaming/impl/
//! compound_rtcp_parser.cc`, `sender_report_builder.cc`, `rtp_defines.h`;
//! RFC 3550 §6.4, RFC 3611 §4.4, RFC 4585 §6.3.1.

use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::rtp::ALL;
use crate::util::bytes::{Reader, Writer};

const SENDER_REPORT: u8 = 200;
const RECEIVER_REPORT: u8 = 201;
const ABOUT_THE_PAYLOAD: u8 = 206;
const EXTENDED_REPORT: u8 = 207;
/// The kinds of [`ABOUT_THE_PAYLOAD`].
const PICTURE_LOST: u8 = 1;
const FEEDBACK: u8 = 15;
/// The block of [`EXTENDED_REPORT`] with the receiver's clock.
const RECEIVER_TIME: u8 = 4;

/// Seconds from 1900 to 1970.
const NTP_EPOCH: u64 = 2_208_988_800;

/// `t` as NTP writes it: seconds since 1900 with 32 bits after the point.
/// Setting this computer's clock does not change it.
pub fn ntp(t: Instant) -> u64 {
    static ORIGIN: OnceLock<(Instant, Duration)> = OnceLock::new();
    let (origin, wall) = *ORIGIN.get_or_init(|| {
        let wall = SystemTime::now().duration_since(UNIX_EPOCH);
        (Instant::now(), wall.unwrap_or_default())
    });
    let at = wall + t.saturating_duration_since(origin);
    let fraction = (u64::from(at.subsec_nanos()) << 32) / 1_000_000_000;
    (at.as_secs() + NTP_EPOCH) << 32 | fraction
}

/// Tells the receiver of the stream `ssrc` that `timestamp` is `now`.
/// `packets` and `bytes`: sent so far.
pub fn sender_report(ssrc: u32, now: Instant, timestamp: u32, packets: u32, bytes: u32) -> Vec<u8> {
    let mut w = Writer::with_capacity(28);
    w.u8(0x80).u8(SENDER_REPORT).u16_be(6);
    w.u32_be(ssrc).u64_be(ntp(now)).u32_be(timestamp);
    w.u32_be(packets).u32_be(bytes);
    w.into_vec()
}

/// What a packet of the receiver says about one stream.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Said {
    /// When it was sent, by the receiver's clock.
    pub at: Option<u64>,
    /// Our report that it got last, by the middle of that one's NTP time, and
    /// how long before, in 1/65536 s.
    pub report: Option<(u32, u32)>,
    pub feedback: Option<Feedback>,
    /// It cannot go on without a key frame.
    pub picture_lost: bool,
}

/// Which frames arrived. Their numbers are cut to 8 bits.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Feedback {
    /// This one and all before it are complete, or no longer needed.
    pub checkpoint: u8,
    /// The packets that are missing.
    pub lost: Vec<Lost>,
    /// Frames after the checkpoint that are complete, by how many they are
    /// after it.
    pub complete: Vec<u32>,
}

/// Packets of a frame that are missing: `packet` ([`ALL`]: the whole frame),
/// and for each bit in `more` one of those after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lost {
    pub frame: u8,
    packet: u16,
    more: u8,
}

impl Lost {
    pub fn has(&self, packet: usize) -> bool {
        let after = packet.checked_sub(usize::from(self.packet) + 1);
        self.packet == ALL
            || packet == usize::from(self.packet)
            || after.is_some_and(|bit| bit < 8 && self.more >> bit & 1 == 1)
    }
}

/// What `packet` says about the stream `ssrc`; `None` if it is not about that
/// one, or malformed.
pub fn parse(packet: &[u8], ssrc: u32) -> Option<Said> {
    let mut r = Reader::new(packet, "RTCP");
    let mut said = Said::default();
    let mut ours = false;
    while !r.is_at_end() {
        let first = r.u8().ok()?;
        let kind = r.u8().ok()?;
        let len = usize::from(r.u16_be().ok()?) * 4;
        let mut body = r.sub(len).ok()?;
        let count = first & 0x1f;
        // Who sends it, the receiver, does not matter: it is the one that
        // the socket is connected to.
        body.skip(4).ok()?;
        match (kind, count) {
            (RECEIVER_REPORT, _) => {
                for _ in 0..count {
                    let about = body.u32_be().ok()?;
                    // Losses in total, and jitter.
                    body.skip(12).ok()?;
                    let report = (body.u32_be().ok()?, body.u32_be().ok()?);
                    if about == ssrc {
                        said.report = Some(report);
                        ours = true;
                    }
                }
            }
            (EXTENDED_REPORT, _) => {
                while !body.is_at_end() {
                    let block = body.u8().ok()?;
                    body.skip(1).ok()?;
                    let len = usize::from(body.u16_be().ok()?) * 4;
                    let mut block_body = body.sub(len).ok()?;
                    if block == RECEIVER_TIME {
                        said.at = Some(block_body.u64_be().ok()?);
                    }
                }
            }
            (ABOUT_THE_PAYLOAD, PICTURE_LOST) if body.u32_be().ok()? == ssrc => {
                said.picture_lost = true;
                ours = true;
            }
            (ABOUT_THE_PAYLOAD, FEEDBACK) if body.u32_be().ok()? == ssrc => {
                said.feedback = Some(feedback(&mut body)?);
                ours = true;
            }
            _ => {}
        }
    }
    ours.then_some(said)
}

fn feedback(r: &mut Reader<'_>) -> Option<Feedback> {
    if r.bytes(4).ok()? != b"CAST" {
        return None;
    }
    let mut feedback = Feedback {
        checkpoint: r.u8().ok()?,
        ..Feedback::default()
    };
    let losses = r.u8().ok()?;
    // The delay it plays with.
    r.skip(2).ok()?;
    for _ in 0..losses {
        feedback.lost.push(Lost {
            frame: r.u8().ok()?,
            packet: r.u16_be().ok()?,
            more: r.u8().ok()?,
        });
    }
    if r.remaining() >= 6 && r.bytes(4).ok()? == b"CST2" {
        // Counts these messages.
        r.skip(1).ok()?;
        let len = r.u8().ok()?.into();
        let bits = r.bytes(len).ok()?;
        for (i, byte) in (0..).zip(bits) {
            let set = (0..8).filter(|bit| byte >> bit & 1 == 1);
            // The one right after the checkpoint is not complete.
            feedback.complete.extend(set.map(|bit| 2 + i * 8 + bit));
        }
    }
    Some(feedback)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::codec::fuzz::Rng;

    /// One part of a packet from a receiver.
    fn part(count: u8, kind: u8, body: &[u8]) -> Vec<u8> {
        assert!(body.len().is_multiple_of(4));
        let mut w = Writer::new();
        w.u8(0x80 | count).u8(kind).u16_be((body.len() / 4) as u16);
        w.bytes(body);
        w.into_vec()
    }

    /// Everything a receiver can say, as openscreen's writes it. `lost`: a
    /// frame, a packet, and bits for those after it.
    pub fn write(
        ssrc: u32,
        at: Instant,
        report: Option<(u32, u32)>,
        checkpoint: u8,
        lost: &[(u8, u16, u8)],
        complete: &[u32],
        picture_lost: bool,
    ) -> Vec<u8> {
        let own = (ssrc + 1).to_be_bytes();
        let about = ssrc.to_be_bytes();
        let mut body = Writer::new();
        body.bytes(&own);
        if let Some((report, since)) = report {
            body.bytes(&about).zeros(12).u32_be(report).u32_be(since);
        }
        let count = u8::from(report.is_some());
        let mut packet = part(count, RECEIVER_REPORT, body.as_slice());

        let mut body = Writer::new();
        body.bytes(&own).u8(RECEIVER_TIME).u8(0).u16_be(2);
        body.u64_be(ntp(at));
        packet.extend(part(0, EXTENDED_REPORT, body.as_slice()));

        if picture_lost {
            let body = [own, about].concat();
            packet.extend(part(PICTURE_LOST, ABOUT_THE_PAYLOAD, &body));
        }

        let mut body = Writer::new();
        body.bytes(&own).bytes(&about).bytes(b"CAST");
        body.u8(checkpoint).u8(lost.len() as u8).u16_be(120);
        for &(frame, packet, more) in lost {
            body.u8(frame).u16_be(packet).u8(more);
        }
        if let Some(last) = complete.iter().max() {
            let len = (last - 2) / 8 + 1;
            // Two bytes of header before them, and whole words.
            let len = (len as usize + 2).next_multiple_of(4) - 2;
            let mut bits = vec![0u8; len];
            for frame in complete {
                bits[(frame - 2) as usize / 8] |= 1 << ((frame - 2) % 8);
            }
            body.bytes(b"CST2").u8(7).u8(len as u8).bytes(&bits);
        }
        packet.extend(part(FEEDBACK, ABOUT_THE_PAYLOAD, body.as_slice()));
        packet
    }

    #[test]
    fn a_receiver_says_what_arrived() {
        let at = Instant::now();
        let lost = [(9, 3, 0b1000_0001), (10, ALL, 0)];
        let packet = write(77, at, Some((5, 6)), 8, &lost, &[2, 3, 25], true);
        let said = parse(&packet, 77).unwrap();
        assert_eq!(said.at, Some(ntp(at)));
        assert_eq!(said.report, Some((5, 6)));
        assert!(said.picture_lost);
        let feedback = said.feedback.unwrap();
        assert_eq!(feedback.checkpoint, 8);
        assert_eq!(feedback.complete, [2, 3, 25]);
        let missing = |lost: &Lost| (0..20).filter(|&p| lost.has(p)).collect::<Vec<_>>();
        assert_eq!(missing(&feedback.lost[0]), [3, 4, 11]);
        assert_eq!(missing(&feedback.lost[1]).len(), 20);
        // Not about another stream.
        assert_eq!(parse(&packet, 78), None);
    }

    /// Other kinds of parts, such as logs, come along.
    #[test]
    fn unknown_parts_are_skipped() {
        let mut packet = part(2, 204, &[0; 24]);
        packet.extend(part(3, ABOUT_THE_PAYLOAD, &[0; 8]));
        packet.extend(write(77, Instant::now(), None, 255, &[], &[], false));
        let said = parse(&packet, 77).unwrap();
        assert_eq!((said.report, said.picture_lost), (None, false));
        assert_eq!(said.feedback.unwrap().checkpoint, 255);
    }

    #[test]
    fn a_report_tells_the_time() {
        let now = Instant::now();
        let report = sender_report(0x0102_0304, now, 5, 6, 7);
        assert_eq!(report[..8], [0x80, 200, 0, 6, 1, 2, 3, 4]);
        assert_eq!(report[8..16], ntp(now).to_be_bytes());
        assert_eq!(report[16..], [0, 0, 0, 5, 0, 0, 0, 6, 0, 0, 0, 7]);
        // The seconds of this century, and half of one.
        let later = ntp(now + Duration::from_millis(1500));
        assert_eq!((later - ntp(now) + 4) >> 3, 3 << 28);
        assert!(ntp(now) >> 32 > NTP_EPOCH + 1_700_000_000);
    }

    #[test]
    fn garbage_does_no_harm() {
        let mut rng = Rng::new(3);
        let lost = [(9, 3, 1), (10, ALL, 0)];
        let seed = write(77, Instant::now(), Some((5, 6)), 8, &lost, &[2, 30], true);
        for _ in 0..50_000 {
            let _ = parse(&rng.mutate(&seed), 77);
        }
    }
}
