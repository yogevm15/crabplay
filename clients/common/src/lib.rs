//! What the desktop clients share: a [`Job`] runs on a worker thread and
//! reports to the UI as [`Msg`]s. The [`RateMeter`] is the command line's too.

mod failure;
mod stats;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use crabplay_core::events::ReceiverState;
use crabplay_core::{Event, Options, ScreenSource, Session, Stopper};

pub use failure::{Failure, Reason};
pub use stats::{RateMeter, Rates};

/// Logs to stderr: warnings, or what `$CRABPLAY_LOG` says (`error` to
/// `trace`).
pub fn log_to_stderr() {
    use crabplay_core::log::{set_logger, Level};
    let level = match std::env::var("CRABPLAY_LOG").as_deref() {
        Ok("error") => Level::Error,
        Ok("info") => Level::Info,
        Ok("debug") => Level::Debug,
        Ok("trace") => Level::Trace,
        _ => Level::Warn,
    };
    let _ = set_logger(level, |r| {
        eprintln!("{} {}: {}", r.level.label(), r.module, r.message)
    });
}

/// How long the user has to type the PIN.
const PIN_WAIT: Duration = Duration::from_secs(300);

/// What to send.
#[derive(Debug, Clone)]
pub enum Job {
    Video(PathBuf),
    Audio(PathBuf),
    Screen(ScreenSource),
}

impl Job {
    /// What the UI says while it runs.
    pub fn title(&self) -> String {
        match self {
            Job::Video(p) | Job::Audio(p) => {
                let name = p.file_name().unwrap_or(p.as_os_str());
                format!("Playing {}", name.to_string_lossy())
            }
            Job::Screen(_) => "Sharing the screen".to_owned(),
        }
    }
}

/// From a running job to the UI.
#[derive(Debug)]
pub enum Msg {
    /// The receiver of this name shows a PIN. Answer on the sender; dropping
    /// it gives up. Comes again, with a new PIN, when the answer was wrong.
    Pin(String, mpsc::Sender<String>),
    /// The receiver plays it now (again, after [`Msg::Reconnecting`]).
    Playing,
    /// The connection was lost and is being restored.
    Reconnecting,
    /// About every second while it plays.
    Rates(Rates),
    /// The screen is shared, but there is no sound to go with it.
    NoSound,
    /// The job is over, with what went wrong or that the receiver ended it.
    /// Always the last message.
    Ended(Option<Failure>),
}

/// Starts `job` with `options` (which name the receiver) on a thread of its
/// own and returns at once. The stopper works from the start; the job has
/// ended when [`Msg::Ended`] comes.
pub fn start(
    job: Job,
    mut options: Options,
    sound: bool,
    send: impl Fn(Msg) + Clone + Send + 'static,
) -> Stopper {
    let screen = matches!(job, Job::Screen(_));
    // An audio file without its sound would be nothing.
    if !sound && !matches!(job, Job::Audio(_)) {
        options = options.no_audio();
    }
    let stopper = Stopper::new();
    let mut meter = RateMeter::default();
    let (events, pins) = (send.clone(), send.clone());
    let answered = Arc::new(AtomicBool::new(false));
    let tried = answered.clone();
    let options = options
        .stopper(stopper.clone())
        .on_pin(move |req| {
            let (answer, pin) = mpsc::channel();
            pins(Msg::Pin(req.name.clone(), answer));
            let pin = pin.recv_timeout(PIN_WAIT).ok();
            answered.store(pin.is_some(), Ordering::Relaxed);
            pin
        })
        .on_event(move |e| match e {
            Event::Started(s) => {
                events(Msg::Playing);
                if screen && sound && s.audio.is_none() {
                    events(Msg::NoSound);
                }
            }
            Event::Receiver(r) if r.state == ReceiverState::Lost => {
                events(Msg::Reconnecting);
            }
            Event::Receiver(r) if r.state == ReceiverState::Reconnected => {
                events(Msg::Playing);
            }
            Event::Stats(s) => events(Msg::Rates(meter.next(s))),
            _ => {}
        });
    let asked = stopper.clone();
    std::thread::spawn(move || {
        #[cfg(windows)]
        let _awake = awake::Awake::new(screen);
        let begin = || {
            let options = options.clone();
            match job.clone() {
                Job::Video(p) => crabplay_core::play(crabplay_core::Input::path(p), options),
                Job::Audio(p) => crabplay_core::play_audio(p, options),
                Job::Screen(s) => crabplay_core::screen(s, options),
            }
        };
        let session = loop {
            match begin() {
                // A PIN is easily mistyped: ask for the next one.
                Err(e)
                    if e.code() == Some("pairing-rejected")
                        && tried.swap(false, Ordering::Relaxed) => {}
                session => break session,
            }
        };
        let failure = match session.and_then(Session::wait) {
            Ok(end) => Failure::of_end(&end),
            Err(e) => Failure::of_error(&e),
        };
        // What fails because the user stopped it is not news.
        send(Msg::Ended(failure.filter(|_| !asked.stopped())));
    });
    stopper
}

/// Keeps the computer from going to sleep: nobody touches it while it plays
/// to a TV.
#[cfg(windows)]
mod awake {
    const ES_SYSTEM_REQUIRED: u32 = 1;
    const ES_DISPLAY_REQUIRED: u32 = 2;
    const ES_CONTINUOUS: u32 = 0x8000_0000;

    #[link(name = "kernel32")]
    extern "system" {
        fn SetThreadExecutionState(flags: u32) -> u32;
    }

    /// Holds for the calling thread until dropped there.
    pub struct Awake;

    impl Awake {
        /// With `display`, the screen stays on too (a dark one cannot be
        /// captured).
        pub fn new(display: bool) -> Awake {
            let display = if display { ES_DISPLAY_REQUIRED } else { 0 };
            // SAFETY: takes flags only.
            unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED | display) };
            Awake
        }
    }

    impl Drop for Awake {
        fn drop(&mut self) {
            // SAFETY: takes flags only.
            unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabplay_core::Storage;

    fn run(job: Job, options: Options, sound: bool) -> (Stopper, mpsc::Receiver<Msg>) {
        let (tx, rx) = mpsc::channel();
        let options = options.storage(Storage::memory());
        let stopper = start(job, options, sound, move |m| tx.send(m).unwrap());
        (stopper, rx)
    }

    fn end(rx: &mpsc::Receiver<Msg>) -> Option<Failure> {
        match rx.recv_timeout(Duration::from_secs(20)) {
            Ok(Msg::Ended(e)) => e,
            m => panic!("{m:?}"),
        }
    }

    #[test]
    fn a_failure_is_reported() {
        let job = Job::Video("/does/not/exist.mp4".into());
        let (_, rx) = run(job, Options::new().to("127.0.0.1:9"), true);
        assert!(end(&rx).unwrap().detail.contains("no such file"));
    }

    #[test]
    fn audio_files_ignore_the_sound_switch() {
        let job = Job::Audio("/does/not/exist.mp3".into());
        let (_, rx) = run(job, Options::new().to("127.0.0.1:9"), false);
        assert!(end(&rx).unwrap().detail.contains("no such file"));
    }

    #[test]
    fn stopping_while_connecting_is_no_error() {
        // A receiver that never answers.
        let tv = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = tv.local_addr().unwrap().to_string();
        let file = std::env::current_exe().unwrap();
        let (stopper, rx) = run(Job::Audio(file), Options::new().to(addr), true);
        let (_connection, _) = tv.accept().unwrap();
        stopper.stop();
        assert_eq!(end(&rx), None);
    }

    #[test]
    fn titles() {
        let title = Job::Video("/films/Tom & Jerry.mkv".into()).title();
        assert_eq!(title, "Playing Tom & Jerry.mkv");
    }
}
