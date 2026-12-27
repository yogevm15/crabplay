//! The sound of a session, on its way to a receiver: one frame of the codec
//! after the other without a gap, on the same clock as the picture. Where no
//! sound comes, there is silence: some receivers play nothing at all without
//! sound, and capture stops when nothing plays.

use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::error::{Error, Result};
use crate::media::pcm::Pcm;
use crate::types::{AudioInfo, EncodedFrame, SinkStatus};
use crate::util::time::{rescale, ticks_to_duration};

/// The sample rate of what comes out.
pub const RATE: u32 = 48_000;

/// Sound that waits to be encoded: more than a second of it.
const QUEUE: usize = 192;
/// How often to look whether there is sound.
const TICK: Duration = Duration::from_millis(10);
/// After how much late sound in a row there is a warning, in samples.
const LATE: u64 = 2 * RATE as u64;

/// The clock of picture and sound: what their timestamps count from.
#[derive(Debug, Clone, Copy)]
pub struct Timeline {
    /// When the first picture was captured. Nothing before it is sent.
    pub first: Instant,
}

impl Timeline {
    /// The first picture has this time and not 0, so that whatever happens
    /// a little before it has one, too.
    const FIRST: Duration = Duration::from_secs(1);

    pub fn ticks(self, t: Instant, rate: u32) -> u64 {
        let since = (t + Self::FIRST).saturating_duration_since(self.first);
        rescale(since.as_nanos() as u64, 1_000_000_000, rate)
    }

    /// When the timestamp `ticks`, which is not before the first, is.
    pub fn instant(self, ticks: u64, rate: u32) -> Instant {
        self.first + ticks_to_duration(ticks, rate).saturating_sub(Self::FIRST)
    }
}

/// Takes a frame of stereo PCM at [`RATE`], and its timestamp.
pub type Output = Box<dyn FnMut(u64, &[i16]) -> Result<()> + Send>;

/// Where the session puts its sound.
pub struct Input {
    /// The session's sample rate.
    pub rate: u32,
    /// The thread ends when this is dropped.
    frames: SyncSender<(Instant, EncodedFrame)>,
}

impl Input {
    /// Queues sound that was captured then.
    pub fn push(&self, captured: Instant, frame: &EncodedFrame) -> SinkStatus {
        match self.frames.try_send((captured, frame.clone())) {
            Ok(()) => SinkStatus::Accepted,
            Err(_) => SinkStatus::Dropped,
        }
    }
}

/// Starts a thread that gives the sound of a session to `output`, in frames
/// of `frame` samples. What has not come `patience` after its time becomes
/// silence.
pub fn start(
    audio: &AudioInfo,
    timeline: Timeline,
    frame: usize,
    patience: Duration,
    output: Output,
) -> Result<(Input, JoinHandle<()>)> {
    let sound = Sound {
        rate: audio.sample_rate,
        pcm: Pcm::new(audio, RATE, frame as u32),
        line: Line {
            output,
            timeline,
            silence: vec![0; 2 * frame],
            next: timeline.ticks(timeline.first, RATE),
            patience: patience.as_millis() as u64 * u64::from(RATE) / 1000,
            late: 0,
        },
    };
    let (sender, frames) = sync_channel(QUEUE);
    let thread = std::thread::Builder::new()
        .name("cast-sound".into())
        .spawn(move || {
            if let Err(e) = sound.run(&frames) {
                warn!("cast: no more sound: {e}");
            }
        })
        .map_err(|e| Error::io("spawn cast-sound", e))?;
    let input = Input {
        rate: audio.sample_rate,
        frames: sender,
    };
    Ok((input, thread))
}

struct Sound {
    rate: u32,
    pcm: Pcm,
    line: Line,
}

impl Sound {
    fn run(mut self, frames: &Receiver<(Instant, EncodedFrame)>) -> Result<()> {
        loop {
            match frames.recv_timeout(TICK) {
                Ok((captured, frame)) => self.push(captured, &frame)?,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            }
            self.line.fill(Instant::now())?;
        }
    }

    fn push(&mut self, captured: Instant, frame: &EncodedFrame) -> Result<()> {
        let start = ticks_to_duration(frame.pts, self.rate);
        let mut result = Ok(());
        self.pcm.push(frame.pts, &frame.data, |pts, pcm| {
            // The frame may have begun in the PCM before this.
            let captured = captured + ticks_to_duration(pts, RATE) - start;
            if result.is_ok() {
                result = self.line.push(captured, pcm);
            }
        });
        result
    }
}

/// One frame after the other.
struct Line {
    output: Output,
    timeline: Timeline,
    /// A frame of it.
    silence: Vec<i16>,
    /// The timestamp of the next frame.
    next: u64,
    /// In samples.
    patience: u64,
    /// How much sound in a row came too late, in samples.
    late: u64,
}

impl Line {
    fn frame(&self) -> u64 {
        self.silence.len() as u64 / 2
    }

    /// Sends a frame of sound at the time it was captured, to within its own
    /// length: smaller steps would be heard.
    fn push(&mut self, captured: Instant, pcm: &[i16]) -> Result<()> {
        let at = self.timeline.ticks(captured, RATE);
        if at + self.frame() <= self.next {
            // Something was sent for that time, or there was no picture yet.
            let warn = self.late < LATE && self.late + self.frame() >= LATE;
            self.late += self.frame();
            if warn {
                warn!(
                    "cast: no sound: it is captured {} ms too late; \
                     a higher latency setting helps",
                    (self.next - at) * 1000 / u64::from(RATE)
                );
            }
            return Ok(());
        }
        self.late = 0;
        self.silence_until(at)?;
        (self.output)(self.next, pcm)?;
        self.next += self.frame();
        Ok(())
    }

    /// Sends silence for the time in which no sound came.
    fn fill(&mut self, now: Instant) -> Result<()> {
        let now = self.timeline.ticks(now, RATE);
        self.silence_until(now.saturating_sub(self.patience))
    }

    fn silence_until(&mut self, at: u64) -> Result<()> {
        // After a longer break (the computer slept) nobody waits for it.
        self.next = self.next.max(at.saturating_sub(RATE.into()));
        while self.next + self.frame() <= at {
            (self.output)(self.next, &self.silence)?;
            self.next += self.frame();
        }
        Ok(())
    }
}
