//! What a renderer does with a live stream: it fills its memory, plays, and
//! waits for more when it has nothing left.

use std::time::{Duration, Instant};

use crate::media::aac;
use crate::media::ts::PACKET;
use crate::session::contract::Arrival;
use crate::util::time::ticks_to_duration;

/// How much a renderer wants to have before it plays.
#[derive(Debug, Clone, Copy, Default)]
pub struct Memory {
    pub start: Duration,
    /// After it had nothing left.
    pub again: Duration,
    /// What it has to have besides, a few seconds after it began: its output
    /// takes that much.
    pub output: Duration,
    /// Its clock stands still while nothing comes, whether it plays or not.
    pub stands: bool,
}

/// When it begins to look at its [output](Memory::output).
const OUTPUT_FULL: Duration = Duration::from_secs(3);

/// What is known of a PES packet that has begun.
struct Unit {
    pts: u64,
    /// `None`: it ends where the next one begins.
    missing: Option<usize>,
    bytes: usize,
    at: Instant,
}

pub struct Viewer {
    memory: Memory,
    /// When something came last, and what its clock showed then.
    got: Instant,
    shown: Duration,
    /// Received, but not a whole packet yet.
    rest: Vec<u8>,
    picture: Option<Unit>,
    /// The timestamps of the first and of the newest picture.
    pictures: Option<(u64, u64)>,
    /// When it showed the first picture, had it never waited.
    clock: Option<Instant>,
    /// Where it waits otherwise, and for how much.
    waits: (Duration, Duration),
    /// Pictures that arrived while it waited.
    early: Vec<(Instant, u64, usize)>,
    arrived: Vec<Arrival>,
    sound: Duration,
}

fn ticks(ticks: u64) -> Duration {
    ticks_to_duration(ticks, 90_000)
}

impl Viewer {
    pub fn new(memory: Memory) -> Viewer {
        Viewer {
            memory,
            got: Instant::now(),
            shown: Duration::ZERO,
            rest: Vec::new(),
            picture: None,
            pictures: None,
            clock: None,
            waits: (Duration::ZERO, memory.start),
            early: Vec::new(),
            arrived: Vec::new(),
            sound: Duration::ZERO,
        }
    }

    /// The pictures since the last call that it has a time for.
    pub fn take_pictures(&mut self) -> Vec<Arrival> {
        std::mem::take(&mut self.arrived)
    }

    /// How much sound there was since the last call.
    pub fn take_sound(&mut self) -> Duration {
        std::mem::take(&mut self.sound)
    }

    pub fn plays(&mut self) -> bool {
        self.position();
        self.clock.is_some()
    }

    /// What its clock shows.
    pub fn clock(&mut self) -> Duration {
        let position = self.position();
        let quiet = self.got.elapsed() > Duration::from_millis(200);
        if !(self.memory.stands && quiet) {
            self.shown = position;
        }
        self.shown
    }

    /// Where it is.
    pub fn position(&mut self) -> Duration {
        let now = Instant::now();
        let (first, newest) = self.pictures.unwrap_or_default();
        let has = ticks(newest - first);
        if let Some(clock) = self.clock {
            let position = now.saturating_duration_since(clock);
            let output = match position > OUTPUT_FULL {
                true => self.memory.output,
                false => Duration::ZERO,
            };
            if position + output <= has || position < Duration::from_millis(50) {
                return position;
            }
            self.clock = None;
            self.waits = (position.min(has), self.memory.again);
        }
        let (position, wanted) = self.waits;
        if self.pictures.is_some() && has >= position + wanted {
            let clock = now - position;
            self.clock = Some(clock);
            let shown = |(at, pts, bytes)| Arrival {
                at,
                due: clock + ticks(pts - first),
                bytes,
            };
            self.arrived.extend(self.early.drain(..).map(shown));
        }
        position
    }

    /// Takes the next bytes of the stream.
    pub fn read(&mut self, data: &[u8]) {
        self.rest.extend_from_slice(data);
        let rest = std::mem::take(&mut self.rest);
        let (packets, rest) = rest.split_at(rest.len() / PACKET * PACKET);
        self.rest = rest.to_vec();
        for packet in packets.chunks(PACKET) {
            assert_eq!(packet[0], 0x47, "not a transport stream");
            let pid = u16::from_be_bytes([packet[1], packet[2]]) & 0x1fff;
            let begins = packet[1] & 0x40 != 0;
            let payload = match packet[3] >> 4 {
                1 => &packet[4..],
                3 => &packet[5 + usize::from(packet[4])..],
                _ => continue,
            };
            match pid {
                0x1011 => self.read_picture(payload, begins),
                // A frame of sound each. Silence takes only a few bytes.
                0x1100 if begins && payload.len() > 100 => {
                    self.sound += Duration::from_secs(aac::FRAME as u64) / 48_000;
                }
                _ => {}
            }
        }
    }

    fn read_picture(&mut self, mut payload: &[u8], begins: bool) {
        if begins {
            self.finish_picture();
            let p = payload;
            let pts = [p[9] >> 1 & 7, p[10], p[11] >> 1, p[12], p[13] >> 1];
            let pts = u64::from(pts[0]) << 30
                | u64::from(pts[1]) << 22
                | u64::from(pts[2]) << 15
                | u64::from(pts[3]) << 7
                | u64::from(pts[4]);
            let length = usize::from(u16::from_be_bytes([p[4], p[5]]));
            self.picture = Some(Unit {
                pts,
                missing: (length > 0).then_some(length + 6),
                bytes: 0,
                at: Instant::now(),
            });
            payload = p;
        }
        let Some(unit) = &mut self.picture else {
            return;
        };
        unit.bytes += payload.len();
        unit.at = Instant::now();
        if unit.missing.is_some_and(|length| unit.bytes >= length) {
            self.finish_picture();
        }
    }

    fn finish_picture(&mut self) {
        let Some(Unit { pts, at, bytes, .. }) = self.picture.take() else {
            return;
        };
        self.got = at;
        // It may have run dry before this one.
        self.position();
        let first = self.pictures.map_or(pts, |(first, _)| first);
        self.pictures = Some((first, pts));
        match self.clock {
            Some(clock) => self.arrived.push(Arrival {
                at,
                due: clock + ticks(pts - first),
                bytes,
            }),
            None => {
                self.early.push((at, pts, bytes));
                self.position();
            }
        }
    }
}
