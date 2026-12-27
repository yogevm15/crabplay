//! The picture of a screen or a window that ffmpeg captures, as raw frames
//! for the live encoder (`media::live`).
//!
//! Some of ffmpeg's captures (`gfxcapture`) give a frame only when the
//! picture changes. Encoding them in the same ffmpeg would hold the last
//! change back until the next one, and then make up for the whole pause in
//! between. So this ffmpeg only captures: a thread reads its frames as soon
//! as they come and puts them into a [`Desktop`], which has only the newest.
//! The sound has a process of its own (`media::monitor`): ffmpeg would make
//! the picture wait for it.

use std::ffi::OsString;
use std::path::Path;
use std::process::ChildStdout;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::error::{Error, Result};
use crate::log::Level;
use crate::media::desktop::Desktop;
use crate::media::ffmpeg::Process;
use crate::media::live;
use crate::media::nut::NutReader;
use crate::media::packet::Pool;
use crate::opts::RawVideoSpec;

/// The pixel format of the frames.
pub const PIX_FMT: &str = "nv12";

/// ffmpeg while it captures: the module documentation. Killed on drop.
pub struct FfmpegCapture {
    process: Arc<Mutex<Process>>,
    reader: Option<JoinHandle<()>>,
}

fn lock(process: &Mutex<Process>) -> MutexGuard<'_, Process> {
    process.lock().unwrap_or_else(|e| e.into_inner())
}

impl FfmpegCapture {
    /// Captures what the `input` arguments say into `desktop`, in frames as
    /// in `video` ([`PIX_FMT`]). It ends when there is nothing left to
    /// capture (the window was closed).
    pub fn start(
        desktop: &Arc<Desktop>,
        ffmpeg: &Path,
        input: &[String],
        video: &RawVideoSpec,
    ) -> Result<FfmpegCapture> {
        let frame_size = video.frame_size()?;
        let mut process = Process::spawn_logging(ffmpeg, &arguments(input, video), Level::Warn)?;
        let stdout = process
            .take_stdout()
            .ok_or_else(|| Error::process("ffmpeg stdout not piped"))?;
        let process = Arc::new(Mutex::new(process));
        let reader = {
            let (desktop, process) = (desktop.clone(), process.clone());
            std::thread::Builder::new()
                .name("capture".into())
                .spawn(move || {
                    let end = read_frames(stdout, frame_size, &desktop);
                    // What ffmpeg says tells more than what is wrong with
                    // its output.
                    let end = lock(&process).failure().map_or(end, Err);
                    desktop.end(end.map_err(|e| e.with_code("capture-failed")));
                })
                .map_err(|e| Error::io("spawn the capture thread", e))?
        };
        Ok(FfmpegCapture {
            process,
            reader: Some(reader),
        })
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

fn read_frames(stdout: ChildStdout, size: usize, desktop: &Desktop) -> Result<()> {
    let mut nut = NutReader::new(stdout)?;
    let pool = Pool::default();
    let (start, mut clock) = (Instant::now(), Clock::default());
    while let Some((pts_us, len)) = nut.next()? {
        let at = clock.time(pts_us as i64, start.elapsed().as_micros() as i64);
        if len != size {
            return Err(Error::protocol(format!(
                "ffmpeg captured a frame of {len} bytes instead of {size}"
            )));
        }
        let mut frame = pool.get(size);
        nut.read_frame(&mut frame)?;
        desktop.push_frame(start + Duration::from_micros(at), frame);
    }
    Ok(())
}

/// Finds out when frames were captured. ffmpeg's timestamps say so from some
/// moment on: the frame that came through it fastest tells which one. Only the
/// newest frames count: some timestamps are of the computer's clock, which may
/// be set back a little, and the picture would be late from then on.
#[derive(Default)]
struct Clock {
    offset: Option<i64>,
    /// How many frames came since the offset was looked at, and the least that
    /// one of them says.
    newest: (u32, i64),
}

impl Clock {
    /// No frame takes this long: the clock was set by more than a little.
    const JUMP: i64 = 1_000_000;
    /// Some of so many frames are fast, however busy the computer is.
    const FRAMES: u32 = 300;

    /// The time of the frame at `pts` that comes at `now`, both in
    /// microseconds.
    fn time(&mut self, pts: i64, now: i64) -> u64 {
        let latest = now - pts;
        let known = self.offset.filter(|offset| latest - offset < Self::JUMP);
        let (frames, least) = match known {
            Some(_) if self.newest.0 > 0 => self.newest,
            _ => (0, latest),
        };
        self.newest = (frames + 1, least.min(latest));
        let mut offset = known.map_or(latest, |offset| offset.min(latest));
        if self.newest.0 == Self::FRAMES {
            offset = self.newest.1;
            self.newest.0 = 0;
        }
        self.offset = Some(offset);
        (pts + offset).max(0) as u64
    }
}

impl Drop for FfmpegCapture {
    fn drop(&mut self) {
        lock(&self.process).kill();
        if let Some(t) = self.reader.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::media::desktop::DesktopSource;
    use crate::media::ffmpeg::tests::real_ffmpeg;
    use crate::media::input::Stop;
    use crate::media::pacer::FramePacer;
    use crate::media::packet::PacketSource;
    use crate::opts::Size;
    use crate::util::ratio::Ratio;
    use std::sync::atomic::{AtomicBool, Ordering};

    type Source = DesktopSource<FfmpegCapture>;

    /// A picture that changes only every `secs` seconds, like a window in
    /// `gfxcapture`; `None` without an ffmpeg.
    pub(crate) fn still(secs: u32) -> Option<(Source, RawVideoSpec, Arc<AtomicBool>)> {
        let picture = format!("testsrc2=s=160x90:r=1/{secs},settb=1/10000000,realtime=limit=60");
        capture(&["-f", "lavfi", "-i", &picture])
    }

    fn capture(input: &[&str]) -> Option<(Source, RawVideoSpec, Arc<AtomicBool>)> {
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
        let desktop = Arc::<Desktop>::default();
        let capture = FfmpegCapture::start(&desktop, &bin, &input, &video).unwrap();
        let pacer = FramePacer::cutting(video.fps, video.fps);
        let (fps, stop) = (video.fps, Stop::new());
        let source = DesktopSource::new(desktop, capture, fps, pacer, hurry.clone(), stop);
        Some((source, video, hurry))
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
        assert!(
            t0.elapsed() < Duration::from_millis(100) * 15,
            "{:?}",
            t0.elapsed()
        );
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

    /// Hours of a screen that is shared while the time is synchronised.
    #[test]
    fn a_clock_that_is_set_back_a_little_makes_nothing_late() {
        let mut clock = Clock::default();
        let mut late = 0;
        for n in 0..3000i64 {
            let captured = n * 33_333;
            let set = if n < 500 { 0 } else { -600_000 };
            // Nine of ten frames take longer.
            let takes = if n % 10 == 0 { 5_000 } else { 80_000 };
            let time = clock.time(captured + set, captured + takes);
            let off = time as i64 - (captured + 5_000);
            assert!(off <= 0 || n == 0, "{n}: {off}");
            late += u32::from(off < 0);
        }
        assert!(late <= 2 * Clock::FRAMES, "{late} frames are late");
    }
}
