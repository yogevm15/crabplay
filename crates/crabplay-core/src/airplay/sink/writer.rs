//! The video queue and the thread that writes it to the data connection.

use std::collections::VecDeque;
use std::io::Write;
use std::net::TcpStream;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use super::Shared;
use crate::airplay::mirror::{self, VideoCipher};
use crate::airplay::timing::Timeline;
use crate::error::{Error, Result};
use crate::types::VideoProgress;

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(1);
/// How long a write may make no progress. A stalled Wi-Fi link (roaming, a
/// scan) comes back within seconds.
const WRITE_TIMEOUT: Duration = Duration::from_secs(6);
/// How long a receiver with the legacy profile gets to stop its decoder for a
/// codec packet. If the next picture comes at once, UxPlay never starts it again.
const DECODER_STOPS: Duration = Duration::from_millis(20);
/// After a failed write: how long the writer waits for the reader to see
/// the receiver closing the connection (which makes it no failure).
const WRITE_FAILURE_GRACE: Duration = Duration::from_millis(250);
/// Frames are not dropped as late before they waited this long (a very
/// short playout lead would drop everything).
const MIN_WAIT_BEFORE_DROP: Duration = Duration::from_millis(100);
/// Packets queued before new frames are refused.
const MAX_QUEUED: usize = 128;
const MAX_QUEUED_BYTES: usize = 8 << 20;

pub(super) enum Item {
    Codec(Vec<u8>),
    Frame {
        queued: Instant,
        deadline: Instant,
        payload: Vec<u8>,
        ts: u64,
        idr: bool,
    },
}

impl Item {
    pub fn len(&self) -> usize {
        match self {
            Item::Codec(p) => p.len(),
            Item::Frame { payload, .. } => payload.len(),
        }
    }
}

#[derive(Default)]
pub(super) struct Queue {
    pub items: VecDeque<Item>,
    pub bytes: usize,
    /// When the frame being written was queued.
    writing: Option<Instant>,
    /// Nothing more is taken.
    pub closed: bool,
    /// After `closed`: queued packets are written until then, the rest
    /// is dropped (a slow receiver must not hold up a stop).
    pub drain_until: Option<Instant>,
    /// Frames written to the connection, and their bytes.
    sent: u64,
    bytes_sent: u64,
    /// Queued frames that were never written.
    dropped: u64,
}

impl Queue {
    /// Queues `items` together; false when there is no room for them.
    pub fn push(&mut self, items: Vec<Item>) -> bool {
        let bytes: usize = items.iter().map(Item::len).sum();
        if self.items.len() + items.len() > MAX_QUEUED || self.bytes + bytes > MAX_QUEUED_BYTES {
            return false;
        }
        self.bytes += bytes;
        self.items.extend(items);
        true
    }

    fn pop(&mut self) -> Option<Item> {
        let item = self.items.pop_front()?;
        self.bytes -= item.len();
        if let Item::Frame { queued, .. } = &item {
            self.writing = Some(*queued);
        }
        Some(item)
    }

    pub fn progress(&self, now: Instant) -> VideoProgress {
        let oldest = self.writing.or_else(|| {
            self.items.iter().find_map(|i| match i {
                Item::Frame { queued, .. } => Some(*queued),
                Item::Codec(_) => None,
            })
        });
        VideoProgress {
            backlog: oldest.map_or(Duration::ZERO, |t| now.saturating_duration_since(t)),
            sent: self.sent,
            bytes_sent: self.bytes_sent,
            dropped: self.dropped,
            shown: None,
        }
    }

    /// Drops the frames up to the next keyframe when the first one is too
    /// late to be shown: sending it would only make the others late, too.
    /// Without a keyframe in the queue all go, and `true` asks for one.
    /// Codec packets stay (the next keyframe needs them).
    pub fn drop_late(&mut self, now: Instant) -> bool {
        let late = self.items.iter().find_map(|i| match i {
            Item::Frame {
                queued, deadline, ..
            } => Some(now > *deadline && now.duration_since(*queued) > MIN_WAIT_BEFORE_DROP),
            Item::Codec(_) => None,
        });
        if late != Some(true) {
            return false;
        }
        let mut first = true;
        let mut resumed = false;
        let before = self.items.len();
        self.items.retain(|i| {
            let Item::Frame { idr, .. } = i else {
                return true;
            };
            let late = std::mem::take(&mut first);
            resumed |= *idr && !late;
            resumed
        });
        self.bytes = self.items.iter().map(Item::len).sum();
        let dropped = before - self.items.len();
        self.dropped += dropped as u64;
        debug!("airplay: dropped {dropped} late video frames");
        !resumed
    }

    /// The connection failed: nothing that is queued arrives.
    fn fail(&mut self) {
        let frames = |i: &&Item| matches!(i, Item::Frame { .. });
        self.dropped += self.items.iter().filter(frames).count() as u64;
        self.dropped += u64::from(self.writing.take().is_some());
        self.items.clear();
        self.bytes = 0;
        self.closed = true;
    }
}

enum Next {
    Item(Item),
    Heartbeat,
    Done,
}

/// Waits for something to write.
fn next(shared: &Shared, heartbeat: Option<Instant>) -> Next {
    let mut q = shared.queue();
    loop {
        if q.closed && q.drain_until.is_some_and(|t| Instant::now() >= t) {
            if !q.items.is_empty() {
                debug!(
                    "airplay: dropping {} queued video packets at stop",
                    q.items.len()
                );
            }
            q.items.clear();
            q.bytes = 0;
        }
        if !q.closed && q.drop_late(Instant::now()) {
            shared.need_key.store(true, Ordering::Release);
        }
        if let Some(item) = q.pop() {
            return Next::Item(item);
        }
        if q.closed {
            return Next::Done;
        }
        let now = Instant::now();
        q = match heartbeat {
            Some(at) if now >= at => return Next::Heartbeat,
            Some(at) => shared
                .cond
                .wait_timeout(q, at - now)
                .map(|(g, _)| g)
                .unwrap_or_else(|e| e.into_inner().0),
            None => shared.cond.wait(q).unwrap_or_else(|e| e.into_inner()),
        };
    }
}

pub(super) fn run(
    shared: &Shared,
    mut sock: TcpStream,
    mut cipher: VideoCipher,
    timeline: Timeline,
) {
    let _ = sock.set_write_timeout(Some(WRITE_TIMEOUT));
    // Heartbeats start with the first frame.
    let mut heartbeat = None;
    loop {
        let written = match next(shared, heartbeat) {
            Next::Done => return,
            Next::Heartbeat => {
                trace!("airplay: heartbeat");
                heartbeat = Some(Instant::now() + HEARTBEAT_INTERVAL);
                write(&mut sock, &mirror::heartbeat())
            }
            Next::Item(Item::Codec(p)) => {
                debug!("airplay: codec packet ({} bytes)", p.len());
                let written = write(&mut sock, &p);
                if matches!(cipher, VideoCipher::AesCtr(_)) {
                    std::thread::sleep(DECODER_STOPS);
                }
                written
            }
            Next::Item(Item::Frame {
                mut payload,
                ts,
                idr,
                ..
            }) => {
                cipher.pad(&mut payload);
                cipher
                    .frame_packet(payload, ts, idr, timeline.timeline_id())
                    .and_then(|p| {
                        write(&mut sock, &p)?;
                        heartbeat.get_or_insert_with(|| Instant::now() + HEARTBEAT_INTERVAL);
                        let mut q = shared.queue();
                        q.writing = None;
                        q.sent += 1;
                        q.bytes_sent += p.len() as u64;
                        if q.sent == 1 {
                            debug!("airplay: first video frame sent ({} bytes)", p.len());
                            shared.first_frame_sent.store(true, Ordering::Release);
                        }
                        Ok(())
                    })
            }
        };
        if let Err(e) = written {
            // The receiver closing the connection fails the write too;
            // that is the end of the session, not a loss, once the
            // reader sees it.
            let until = Instant::now() + WRITE_FAILURE_GRACE;
            while !shared.finished.load(Ordering::Acquire) && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(5));
            }
            shared.queue().fail();
            if !shared.finished.load(Ordering::Acquire) {
                shared.fail(e);
            }
            return;
        }
    }
}

fn write(sock: &mut TcpStream, bytes: &[u8]) -> Result<()> {
    sock.write_all(bytes)
        .map_err(|e| Error::io("airplay: video data write", e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_frames_make_room_for_the_next_keyframe() {
        let now = Instant::now();
        let ms = Duration::from_millis;
        let frame = |age: u64, lead: u64, idr| Item::Frame {
            queued: now - ms(age),
            deadline: now - ms(age) + ms(lead),
            payload: vec![0; 10],
            ts: age,
            idr,
        };
        let queue = |items: Vec<Item>| {
            let mut q = Queue::default();
            assert!(q.push(items));
            q
        };
        let ages = |q: &Queue| -> Vec<u64> {
            let age = |i: &Item| match i {
                Item::Frame { ts, .. } => *ts,
                Item::Codec(_) => 0,
            };
            q.items.iter().map(age).collect()
        };
        // In time: nothing happens.
        let mut q = queue(vec![frame(300, 750, false), frame(200, 750, true)]);
        assert!(!q.drop_late(now));
        assert_eq!(ages(&q), [300, 200]);
        assert_eq!(q.progress(now).backlog, ms(300));
        assert_eq!(q.progress(now).dropped, 0);
        // Late: on to the next keyframe, with the codec packet before it.
        let mut q = queue(vec![
            frame(800, 750, true),
            frame(780, 750, false),
            Item::Codec(vec![1; 5]),
            frame(500, 750, true),
            frame(480, 750, false),
        ]);
        assert!(!q.drop_late(now));
        assert_eq!(ages(&q), [0, 500, 480]);
        assert_eq!((q.bytes, q.progress(now).dropped), (25, 2));
        // The late one is no keyframe: the next keyframe stays.
        let mut q = queue(vec![
            frame(800, 750, false),
            frame(780, 750, false),
            frame(500, 750, true),
            frame(480, 750, false),
        ]);
        assert!(!q.drop_late(now));
        assert_eq!(ages(&q), [500, 480]);
        // No keyframe: everything goes, and one is needed.
        let mut q = queue(vec![Item::Codec(vec![1; 5]), frame(800, 750, false)]);
        assert!(q.drop_late(now));
        assert_eq!(ages(&q), [0]);
        assert_eq!(q.progress(now).backlog, Duration::ZERO);
        // A tiny lead does not drop what is hardly late.
        let mut q = queue(vec![frame(60, 5, false)]);
        assert!(!q.drop_late(now));
    }

    #[test]
    fn a_failed_connection_loses_what_is_queued() {
        let now = Instant::now();
        let frame = || Item::Frame {
            queued: now,
            deadline: now,
            payload: vec![0; 10],
            ts: 0,
            idr: false,
        };
        let mut q = Queue::default();
        q.push(vec![frame(), Item::Codec(vec![1]), frame(), frame()]);
        // One is being written.
        assert!(matches!(q.pop(), Some(Item::Frame { .. })));
        q.fail();
        assert_eq!((q.progress(now).dropped, q.bytes, q.closed), (3, 0, true));
    }
}
