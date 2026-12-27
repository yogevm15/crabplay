//! A screen or a window that ffmpeg captures, as raw frames for the live
//! encoder (`media::live`).
//!
//! Some of ffmpeg's captures (`gfxcapture`) give a frame only when the
//! picture changes. Encoding them in the same ffmpeg would hold the last
//! change back until the next one, and then make up for the whole pause in
//! between. So this ffmpeg only captures: a thread reads its frames as soon
//! as they come, and [`FfmpegCapture`] gives out the newest one, again and
//! again while it stays the same.

use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::process::ChildStdout;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::error::{Error, Result};
use crate::log::Level;
use crate::media::ffmpeg::Process;
use crate::media::input::{Stop, STOP_POLL};
use crate::media::live;
use crate::media::nut::NutReader;
use crate::media::packet::{Buffer, Kind, Packet, PacketSource, Pool};
use crate::opts::RawVideoSpec;

/// How often a still screen's frame is sent again (receivers and the
/// encoder want frames now and then).
pub const STILL: Duration = Duration::from_millis(100);

/// The pixel format of the frames.
pub const PIX_FMT: &str = "nv12";

#[derive(Default)]
struct State {
    /// The newest frame, with its capture time in microseconds.
    frame: Option<(u64, Arc<Buffer>)>,
    /// It was not given out yet.
    fresh: bool,
    /// ffmpeg ended, or wrote something unexpected.
    ended: Option<Result<()>>,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Frames of what ffmpeg captures: the module documentation. Ends when
/// stopped or when there is nothing left to capture (the window was
/// closed); fails when the capture breaks.
pub struct FfmpegCapture {
    process: Process,
    reader: Option<JoinHandle<()>>,
    shared: Arc<Shared>,
    interval: Duration,
    /// A keyframe is wanted: they come by frame count, so do not let a
    /// still screen delay it.
    hurry: Arc<AtomicBool>,
    stop: Stop,
    epoch: Instant,
    last_sent: Option<Instant>,
    last_pts: u64,
}

impl FfmpegCapture {
    /// Captures what the `input` arguments say, in frames as in `video`
    /// ([`PIX_FMT`]).
    pub fn start(
        ffmpeg: &Path,
        input: &[String],
        video: &RawVideoSpec,
        hurry: Arc<AtomicBool>,
        stop: Stop,
    ) -> Result<FfmpegCapture> {
        let frame_size = video.frame_size()?;
        let mut process = Process::spawn_logging(ffmpeg, &arguments(input, video), Level::Warn)?;
        let stdout = process
            .take_stdout()
            .ok_or_else(|| Error::process("ffmpeg stdout not piped"))?;
        let shared = Arc::<Shared>::default();
        let epoch = Instant::now();
        let reader = {
            let shared = shared.clone();
            std::thread::Builder::new()
                .name("capture".into())
                .spawn(move || {
                    let end = read_frames(stdout, frame_size, epoch, &shared);
                    shared.lock().ended = Some(end);
                    shared.changed.notify_all();
                })
                .map_err(|e| Error::io("spawn the capture thread", e))?
        };
        Ok(FfmpegCapture {
            process,
            reader: Some(reader),
            shared,
            interval: Duration::from_secs_f64(1.0 / video.fps.as_f64().max(1.0)),
            hurry,
            stop,
            epoch,
            last_sent: None,
            last_pts: 0,
        })
    }

    /// Why there are no more frames.
    fn ending(&mut self, end: Result<()>) -> io::Result<Option<Packet>> {
        // What ffmpeg says tells more than what is wrong with its output.
        let failed = self.process.failure().map_or(end, Err);
        match failed {
            Ok(()) => Ok(None),
            Err(e) => Err(io::Error::other(e.with_code("capture-failed"))),
        }
    }
}

/// ffmpeg's arguments: `input` to frames on stdout, each as soon as it is
/// there.
fn arguments(input: &[String], video: &RawVideoSpec) -> Vec<OsString> {
    let filter = live::fitted(video.size.width, video.size.height, &video.pix_fmt);
    let mut args: Vec<&str> = vec!["-hide_banner", "-nostdin", "-nostats"];
    args.extend(["-loglevel", "warning"]);
    // Do not wait for a second frame to find out what the input is like.
    args.extend(["-probesize", "32", "-analyzeduration", "0"]);
    args.extend(["-fpsprobesize", "0", "-thread_queue_size", "1"]);
    args.extend(input.iter().map(String::as_str));
    args.extend(["-map", "0:v:0", "-vf", &filter]);
    // The times as they are; by default they are rounded to the frame rate.
    args.extend(["-fps_mode", "passthrough", "-enc_time_base", "1/90000"]);
    // With threads, the encoder holds frames back.
    args.extend(["-c:v", "rawvideo", "-threads", "1"]);
    // The index would grow with every frame.
    args.extend(["-f", "nut", "-write_index", "0"]);
    args.extend(["-flush_packets", "1", "pipe:1"]);
    args.into_iter().map(OsString::from).collect()
}

fn read_frames(stdout: ChildStdout, size: usize, epoch: Instant, shared: &Shared) -> Result<()> {
    let mut nut = NutReader::new(stdout)?;
    let pool = Pool::default();
    let mut clock = Clock::default();
    while let Some((pts_us, len)) = nut.next()? {
        let at = clock.time(pts_us as i64, epoch.elapsed().as_micros() as i64);
        if len != size {
            return Err(Error::protocol(format!(
                "ffmpeg captured a frame of {len} bytes instead of {size}"
            )));
        }
        let mut frame = pool.get(size);
        nut.read_frame(&mut frame)?;
        let mut st = shared.lock();
        st.frame = Some((at, Arc::new(frame)));
        st.fresh = true;
        drop(st);
        shared.changed.notify_all();
    }
    Ok(())
}

/// Finds out when frames were captured. ffmpeg's timestamps say so from some
/// moment on: the frame that came through it fastest tells which one.
#[derive(Default)]
struct Clock {
    offset: Option<i64>,
}

impl Clock {
    /// No frame takes this long: the timestamps jumped (some are of the
    /// computer's clock, which may be set).
    const JUMP: i64 = 1_000_000;

    /// The time of the frame at `pts` that comes at `now`, both in
    /// microseconds.
    fn time(&mut self, pts: i64, now: i64) -> u64 {
        let latest = now - pts;
        let offset = match self.offset {
            Some(offset) if latest - offset < Self::JUMP => offset.min(latest),
            _ => latest,
        };
        self.offset = Some(offset);
        (pts + offset).max(0) as u64
    }
}

impl PacketSource for FfmpegCapture {
    fn epoch(&self) -> Option<Instant> {
        Some(self.epoch)
    }

    fn next_packet(&mut self) -> io::Result<Option<Packet>> {
        let shared = self.shared.clone();
        let mut st = shared.lock();
        loop {
            if self.stop.requested() {
                return Ok(None);
            }
            let now = Instant::now();
            let still = match self.hurry.load(Ordering::Relaxed) {
                true => self.interval,
                false => STILL.max(self.interval),
            };
            let due = self.last_sent.map_or(now, |t| t + still);
            let fresh = std::mem::take(&mut st.fresh);
            match &st.frame {
                Some((at, frame)) if fresh || (now >= due && st.ended.is_none()) => {
                    let at = match fresh {
                        true => *at,
                        false => (now - self.epoch).as_micros() as u64,
                    };
                    self.last_sent = Some(now);
                    self.last_pts = at.max(self.last_pts + 1);
                    return Ok(Some(Packet {
                        kind: Kind::Video,
                        pts_us: self.last_pts,
                        payload: frame.clone(),
                    }));
                }
                _ => {}
            }
            if let Some(end) = st.ended.take() {
                drop(st);
                return self.ending(end);
            }
            let wait = due
                .saturating_duration_since(now)
                .clamp(Duration::from_millis(1), STOP_POLL);
            st = shared
                .changed
                .wait_timeout(st, wait)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

impl Drop for FfmpegCapture {
    fn drop(&mut self) {
        self.process.kill();
        if let Some(t) = self.reader.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::media::ffmpeg::tests::real_ffmpeg;
    use crate::opts::Size;
    use crate::util::ratio::Ratio;

    /// A picture that changes only every `secs` seconds, like a window in
    /// `gfxcapture`; `None` without an ffmpeg.
    pub(crate) fn still(secs: u32) -> Option<(FfmpegCapture, RawVideoSpec, Arc<AtomicBool>)> {
        let picture = format!("testsrc2=s=160x90:r=1/{secs},settb=1/10000000,realtime=limit=60");
        capture(&["-f", "lavfi", "-i", &picture])
    }

    fn capture(input: &[&str]) -> Option<(FfmpegCapture, RawVideoSpec, Arc<AtomicBool>)> {
        let (bin, _) = real_ffmpeg()?;
        let video = RawVideoSpec {
            size: Size {
                width: 320,
                height: 240,
            },
            fps: Ratio::integer(30),
            pix_fmt: PIX_FMT.into(),
        };
        let input: Vec<String> = input.iter().map(|a| a.to_string()).collect();
        let hurry = Arc::<AtomicBool>::default();
        let source = FfmpegCapture::start(&bin, &input, &video, hurry.clone(), Stop::new());
        Some((source.unwrap(), video, hurry))
    }

    #[test]
    fn a_still_picture_comes_at_once_and_again() {
        const CHANGE: Duration = Duration::from_secs(5);
        let Some((mut source, video, _)) = still(CHANGE.as_secs() as u32) else {
            return;
        };
        let t0 = Instant::now();
        let mut next = || source.next_packet().unwrap().unwrap();
        let first = next();
        assert!(t0.elapsed() < CHANGE, "it waited for the change");
        assert_eq!(first.payload.len(), video.frame_size().unwrap());
        let mut last = first.pts_us;
        let mut repeats = 0;
        let changed = loop {
            let p = next();
            assert!(p.pts_us > last);
            last = p.pts_us;
            if p.payload[..] != first.payload[..] {
                break p;
            }
            repeats += 1;
            assert!(t0.elapsed() < 2 * CHANGE, "the change does not come");
        };
        // Once every 100 ms, and nothing to make up for the pause.
        assert!((10..=60).contains(&repeats), "{repeats}");
        let pause = Duration::from_micros(changed.pts_us - first.pts_us);
        let off = pause.abs_diff(CHANGE);
        assert!(off < Duration::from_secs(1), "{pause:?}");
        assert!(next().payload[..] == changed.payload[..]);
    }

    #[test]
    fn keyframes_are_not_kept_waiting() {
        let Some((mut source, _, hurry)) = still(60) else {
            return;
        };
        hurry.store(true, Ordering::Relaxed);
        source.next_packet().unwrap().unwrap();
        let t0 = Instant::now();
        for _ in 0..15 {
            source.next_packet().unwrap().unwrap();
        }
        assert!(t0.elapsed() < STILL * 15, "{:?}", t0.elapsed());
    }

    #[test]
    fn a_closed_window_is_an_end_and_a_broken_capture_an_error() {
        let picture = "testsrc2=s=160x90:r=30";
        let Some((mut source, ..)) = capture(&["-f", "lavfi", "-t", "0.2", "-i", picture]) else {
            return;
        };
        let mut frames = 0;
        while source.next_packet().unwrap().is_some() {
            frames += 1;
        }
        assert!(frames > 0);
        let (mut source, ..) = capture(&["-i", "/does/not/exist"]).unwrap();
        let e = Error::io("capture", source.next_packet().unwrap_err());
        assert_eq!(e.code(), Some("capture-failed"));
        assert!(e.to_string().contains("No such file"), "{e}");
    }

    #[test]
    fn frames_have_the_time_they_were_captured() {
        const S: i64 = 1_000_000;
        let mut clock = Clock::default();
        // What takes longer the first time does not count.
        assert_eq!(clock.time(0, 300_000), 300_000);
        assert_eq!(clock.time(S, S + 20_000), 1_020_000);
        // Late, but still captured then.
        assert_eq!(clock.time(2 * S, 2 * S + 90_000), 2_020_000);
        // The computer's clock was set back.
        assert_eq!(clock.time(S, 3 * S), 3_000_000);
        assert_eq!(clock.time(2 * S, 4 * S), 4_000_000);
    }
}
