//! What a program's own frames, the screen capture and the test pattern
//! hand to an input: [`Packet`]s from a [`PacketSource`].

use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

/// What a packet carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// One raw frame, rows packed.
    Video,
    /// Interleaved PCM.
    Audio,
    /// An H.264 access unit.
    H264 { annex_b: bool },
    /// An `avcC` record, or Annex B parameter sets.
    H264Config { annex_b: bool },
}

/// One piece of a program's media.
#[derive(Debug, Clone)]
pub struct Packet {
    pub kind: Kind,
    /// When it was captured, in microseconds on the source's clock.
    pub pts_us: u64,
    pub payload: Arc<Buffer>,
}

impl Packet {
    pub fn new(kind: Kind, pts_us: u64, payload: impl Into<Buffer>) -> Packet {
        Packet {
            kind,
            pts_us,
            payload: Arc::new(payload.into()),
        }
    }
}

/// Where packets come from. `Ok(None)` is the end.
pub trait PacketSource: Send {
    /// Blocks for the next packet; a source that can block for long polls
    /// its stop request.
    fn next_packet(&mut self) -> io::Result<Option<Packet>>;

    /// Whether the source can be held back until the session wants frames
    /// (a generator). What the others deliver before that is dropped.
    #[cfg_attr(not(feature = "h264"), allow(dead_code))]
    fn waits(&self) -> bool {
        false
    }

    /// The instant of `pts_us == 0`, when the source stamps packets with
    /// the time they were captured.
    #[cfg_attr(not(feature = "ffmpeg"), allow(dead_code))]
    fn epoch(&self) -> Option<Instant> {
        None
    }
}

impl PacketSource for Box<dyn PacketSource> {
    fn next_packet(&mut self) -> io::Result<Option<Packet>> {
        (**self).next_packet()
    }
    fn waits(&self) -> bool {
        (**self).waits()
    }
    fn epoch(&self) -> Option<Instant> {
        (**self).epoch()
    }
}

/// A source for one input after the other. For whoever had it before, it ends.
pub struct Reused {
    source: Arc<Mutex<Box<dyn PacketSource>>>,
    /// How many had it, and which of them this is.
    count: Arc<AtomicUsize>,
    number: usize,
}

impl Reused {
    pub fn new(source: Box<dyn PacketSource>) -> Reused {
        Reused {
            source: Arc::new(Mutex::new(source)),
            count: Arc::default(),
            number: 0,
        }
    }

    pub fn next(&self) -> Reused {
        Reused {
            source: self.source.clone(),
            count: self.count.clone(),
            number: self.count.fetch_add(1, Ordering::AcqRel) + 1,
        }
    }

    fn lock(&self) -> MutexGuard<'_, Box<dyn PacketSource>> {
        self.source.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl PacketSource for Reused {
    fn next_packet(&mut self) -> io::Result<Option<Packet>> {
        if self.count.load(Ordering::Acquire) != self.number {
            return Ok(None);
        }
        self.lock().next_packet()
    }
    fn waits(&self) -> bool {
        self.lock().waits()
    }
    fn epoch(&self) -> Option<Instant> {
        self.lock().epoch()
    }
}

/// A source with nothing in it, for inputs that read elsewhere.
pub struct Nothing;

impl PacketSource for Nothing {
    fn next_packet(&mut self) -> io::Result<Option<Packet>> {
        Ok(None)
    }
}

/// Bytes that return to their [`Pool`] when dropped: raw frames are
/// megabytes, 60 times a second.
#[derive(Debug, Default)]
pub struct Buffer {
    data: Vec<u8>,
    pool: Option<Pool>,
}

impl From<Vec<u8>> for Buffer {
    fn from(data: Vec<u8>) -> Buffer {
        Buffer { data, pool: None }
    }
}

impl std::ops::Deref for Buffer {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.data
    }
}

impl std::ops::DerefMut for Buffer {
    fn deref_mut(&mut self) -> &mut [u8] {
        &mut self.data
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.take() {
            let mut free = pool.0.lock().unwrap_or_else(|e| e.into_inner());
            if free.len() < Pool::KEEP {
                free.push(std::mem::take(&mut self.data));
            }
        }
    }
}

/// Frame buffers for reuse.
#[derive(Debug, Clone, Default)]
pub struct Pool(Arc<Mutex<Vec<Vec<u8>>>>);

impl Pool {
    const KEEP: usize = 4;

    /// A buffer of `len` bytes; what it holds is unspecified.
    pub fn get(&self, len: usize) -> Buffer {
        let mut data = self
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop()
            .unwrap_or_default();
        data.resize(len, 0);
        Buffer {
            data,
            pool: Some(self.clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffers_are_reused() {
        let pool = Pool::default();
        let mut a = pool.get(1000);
        a.fill(7);
        let at = a.as_ptr();
        drop(a);
        let b = pool.get(1000);
        assert_eq!(b.as_ptr(), at);
        assert_eq!(b.len(), 1000);
        // One in use: another is made, and only so many are kept.
        let more: Vec<Buffer> = (0..10).map(|_| pool.get(10)).collect();
        drop((b, more));
        assert_eq!(pool.0.lock().unwrap().len(), Pool::KEEP);
    }
}
