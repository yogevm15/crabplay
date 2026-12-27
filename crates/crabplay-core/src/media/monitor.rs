//! What the computer plays: the monitor of its default output, through
//! ffmpeg's PulseAudio input (PipeWire has a PulseAudio server, too).
//!
//! An ffmpeg of its own records it, whatever captures the picture: in one
//! ffmpeg, each would wait for the other. When that ends (the sound server
//! was restarted), it is started again; the picture goes on meanwhile.

use std::ffi::OsString;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::error::{Error, Result};
use crate::log::Level;
use crate::media::desktop::{Desktop, Sound};
use crate::media::ffmpeg::{self, Process};
use crate::opts::RawAudioSpec;

/// The PCM format (what AirPlay takes; ffmpeg converts).
pub const FORMAT: RawAudioSpec = RawAudioSpec {
    sample_rate: 44_100,
    channels: 2,
};
/// Sound is read in pieces of 10 ms.
const INTERVAL: Duration = Duration::from_millis(10);
const SAMPLES: u32 = FORMAT.sample_rate / 100;
const CHUNK: usize = SAMPLES as usize * FORMAT.channels as usize * 2;
/// The sound server can take two seconds to deliver the first piece.
const START_TIMEOUT: Duration = Duration::from_secs(5);
/// The pause before the monitor is started again.
const RETRY: Duration = Duration::from_secs(1);

/// Capture times for sound read in pieces.
///
/// The sound card's clock runs a little faster or slower than ours, and
/// pieces get lost while the computer is busy, so counting samples alone
/// drifts away from the picture; the time a piece was read is late by
/// however long the reader had to wait for the CPU. So: samples are
/// counted, and compared with the *least* delayed read of a while.
struct SoundClock {
    start: Instant,
    samples: u64,
    drift: DelayWindow,
    jump: DelayWindow,
}

/// The smallest delay within a stretch of time.
struct DelayWindow {
    length: Duration,
    /// Seconds off that are corrected; each correction is audible.
    limit: f64,
    /// When it began, and the smallest delay (seconds) since.
    current: Option<(Instant, f64)>,
}

impl DelayWindow {
    fn new(length: Duration, limit: f64) -> DelayWindow {
        DelayWindow {
            length,
            limit,
            current: None,
        }
    }

    /// What to correct by, at the end of the window.
    fn note(&mut self, now: Instant, delay: f64) -> Option<f64> {
        let (since, least) = self.current.get_or_insert((now, delay));
        *least = least.min(delay);
        if now - *since < self.length {
            return None;
        }
        let least = *least;
        self.current = None;
        (least.abs() > self.limit).then_some(least)
    }
}

impl SoundClock {
    fn new(now: Instant) -> SoundClock {
        SoundClock {
            start: now - INTERVAL,
            samples: 0,
            drift: DelayWindow::new(Duration::from_secs(2), 0.06),
            // After a gap (the output was switched) everything is late, and
            // not heard until this is noticed.
            jump: DelayWindow::new(Duration::from_millis(250), 0.1),
        }
    }

    fn counted(&self) -> Instant {
        self.start + Duration::from_secs_f64(self.samples as f64 / f64::from(FORMAT.sample_rate))
    }

    /// The capture time of the next `samples`, read at `now`.
    fn stamp(&mut self, samples: u32, now: Instant) -> Instant {
        let counted = self.counted();
        let read = now - INTERVAL;
        let delay = if read >= counted {
            (read - counted).as_secs_f64()
        } else {
            -(counted - read).as_secs_f64()
        };
        let jump = self.jump.note(now, delay);
        if let Some(off) = self.drift.note(now, delay).or(jump) {
            debug!("screen: sound is {:.0} ms off; corrected", off * 1000.0);
            if off < 0.0 {
                self.start -= Duration::from_secs_f64(-off);
            } else {
                self.start += Duration::from_secs_f64(off);
            }
            (self.drift.current, self.jump.current) = (None, None);
        }
        let at = self.counted();
        self.samples += u64::from(samples);
        at
    }
}

/// The default output's monitor through ffmpeg's PulseAudio input.
pub struct MonitorAudio {
    stop: Arc<AtomicBool>,
    /// ffmpeg ended (it is started again).
    ended: Arc<AtomicBool>,
    process: Arc<Mutex<Option<Process>>>,
    thread: Option<JoinHandle<()>>,
}

fn monitor_args() -> Vec<OsString> {
    let (rate, channels) = (FORMAT.sample_rate.to_string(), FORMAT.channels.to_string());
    // 10 ms at the 48 kHz stereo the servers run at.
    let fragment = (48_000 / 100 * 4).to_string();
    [
        "-hide_banner",
        "-nostdin",
        "-loglevel",
        "error",
        "-f",
        "pulse",
        "-fragment_size",
        &fragment,
        "-i",
        "@DEFAULT_MONITOR@",
        "-f",
        "s16le",
        "-ar",
        &rate,
        "-ac",
        &channels,
        "-flush_packets",
        "1",
        "pipe:1",
    ]
    .map(OsString::from)
    .into()
}

impl MonitorAudio {
    /// Reads the monitor on a thread of its own until dropped.
    fn run(
        desktop: &Desktop,
        bin: &Path,
        slot: &Mutex<Option<Process>>,
        stop: &AtomicBool,
        ended: &AtomicBool,
        first: Process,
    ) {
        let mut next = Some(first);
        while !stop.load(Ordering::Acquire) {
            let process = match next.take() {
                Some(p) => Ok(p),
                None => Process::spawn_logging(bin, &monitor_args(), Level::Debug),
            };
            match process {
                Ok(mut p) => {
                    let out = p.take_stdout();
                    *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(p);
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    if let Some(out) = out {
                        Self::read(desktop, out);
                    }
                    if !stop.load(Ordering::Acquire) && !ended.swap(true, Ordering::AcqRel) {
                        warn!("screen: the sound capture ended; trying to start it again");
                    }
                }
                Err(e) => debug!("screen: sound: {e}"),
            }
            let until = Instant::now() + RETRY;
            while Instant::now() < until && !stop.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    fn read(desktop: &Desktop, mut out: impl Read) {
        let mut clock = None;
        loop {
            let mut pcm = vec![0u8; CHUNK];
            if out.read_exact(&mut pcm).is_err() {
                return;
            }
            let now = Instant::now();
            let clock = clock.get_or_insert_with(|| SoundClock::new(now));
            let at = clock.stamp(SAMPLES, now);
            desktop.push_sound(Sound { at, pcm });
        }
    }

    /// Puts the sound into `desktop` until dropped. Fails if there is none
    /// to begin with.
    pub fn start(desktop: &Arc<Desktop>, ffmpeg_path: Option<&Path>) -> Result<MonitorAudio> {
        let bin = ffmpeg::locate(ffmpeg_path)?;
        let first = Process::spawn_logging(&bin, &monitor_args(), Level::Warn)?;
        let mut audio = MonitorAudio {
            stop: Arc::default(),
            ended: Arc::default(),
            process: Arc::default(),
            thread: None,
        };
        let (shared, slot, stop, ended) = (
            desktop.clone(),
            audio.process.clone(),
            audio.stop.clone(),
            audio.ended.clone(),
        );
        audio.thread = Some(
            std::thread::Builder::new()
                .name("crabplay-monitor-audio".into())
                .spawn(move || MonitorAudio::run(&shared, &bin, &slot, &stop, &ended, first))
                .map_err(|e| Error::io("screen: spawn the sound reader", e))?,
        );
        let until = Instant::now() + START_TIMEOUT;
        let mut captured = desktop.lock();
        while captured.sound.is_empty() {
            if Instant::now() >= until || audio.ended.load(Ordering::Acquire) {
                drop(captured);
                return Err(Error::process("screen: ffmpeg produced no monitor audio"));
            }
            captured = desktop.wait(captured, Duration::from_millis(100));
        }
        drop(captured);
        Ok(audio)
    }
}

impl Drop for MonitorAudio {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(p) = &mut *self.process.lock().unwrap_or_else(|e| e.into_inner()) {
            p.kill();
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sound_follows_the_clock() {
        let piece = INTERVAL;
        let t0 = Instant::now();
        let ahead = |a: Instant, b: Instant| {
            a.saturating_duration_since(b).as_secs_f64()
                - b.saturating_duration_since(a).as_secs_f64()
        };
        // Late reads now and then do not move it.
        let mut c = SoundClock::new(t0);
        for n in 0..1000u32 {
            let jitter = Duration::from_millis(if n % 7 == 0 { 90 } else { 0 });
            let at = c.stamp(SAMPLES, t0 + piece * n + jitter);
            assert!(ahead(at, t0 + piece * n - piece).abs() < 0.001, "{n}");
        }
        // Nothing for a second (the output was switched): the sound after it
        // is on time again soon.
        let mut c = SoundClock::new(t0);
        let mut late = 0;
        for n in 0..1000u32 {
            let gap = Duration::from_secs(u64::from(n >= 300));
            let now = t0 + piece * n + gap;
            late += u32::from(ahead(c.stamp(SAMPLES, now), now) < -0.1);
        }
        assert!(late <= 55, "{late} pieces are late");
        // A sound card 1 % slow or fast, for ten minutes.
        for speed in [0.99, 1.01] {
            let mut c = SoundClock::new(t0);
            for n in 0..60_000u32 {
                let now = t0 + (piece * n).mul_f64(speed);
                let at = c.stamp(SAMPLES, now);
                assert!(
                    ahead(at, now).abs() < 0.12,
                    "{speed} {n}: {}",
                    ahead(at, now)
                );
            }
        }
    }

    /// A sound server that goes away after 20 ms, each time.
    #[cfg(unix)]
    #[test]
    fn the_monitor_is_started_again() {
        use std::os::unix::fs::PermissionsExt;
        let name = format!("crabplay-monitor-{}", std::process::id());
        let ffmpeg = std::env::temp_dir().join(name);
        let script = format!("#!/bin/sh\nhead -c {} /dev/zero\n", 2 * CHUNK);
        std::fs::write(&ffmpeg, script).unwrap();
        std::fs::set_permissions(&ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();
        let desktop = Arc::<Desktop>::default();
        let monitor = MonitorAudio::start(&desktop, Some(&ffmpeg)).unwrap();
        let start = Instant::now();
        while desktop.lock().sound.len() < 6 {
            assert!(start.elapsed() < Duration::from_secs(20), "it stays silent");
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(monitor);
        std::fs::remove_file(ffmpeg).unwrap();
        let sound = &desktop.lock().sound;
        let pause = sound[2].at.duration_since(sound[1].at);
        assert!(pause > RETRY / 2, "{pause:?}");
    }

    #[test]
    fn without_a_sound_server_there_is_an_error_at_once() {
        // The tests do not know ffmpeg's arguments and end at once.
        let nothing = std::env::current_exe().unwrap();
        let start = Instant::now();
        assert!(MonitorAudio::start(&Arc::default(), Some(&nothing)).is_err());
        assert!(start.elapsed() < START_TIMEOUT, "{:?}", start.elapsed());
    }
}
