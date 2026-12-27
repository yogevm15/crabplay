//! What the desktop clients share: a [`Job`] runs on a worker thread and
//! reports to the UI as [`Msg`]s. The [`RateMeter`] is the command line's too.

mod failure;
mod stats;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::time::Duration;

use crabplay_core::events::ReceiverState;
use crabplay_core::{
    pair_with, Event, Options, PinRequest, Playback, Protocol, Remote, ScreenSource, Session,
    Stopper,
};

pub use failure::{Failure, Reason};
pub use stats::{clock, RateMeter, Rates};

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
    /// The PIN was right; the job goes on.
    Paired,
    /// The receiver is connected, in this way: it may not be the one that was
    /// expected. [`Msg::Playing`] follows.
    Connected(Protocol),
    /// The receiver plays it now (again, after [`Msg::Reconnecting`]).
    Playing,
    /// The connection was lost and is being restored.
    Reconnecting,
    /// The receiver asks its viewer whether to allow this. The job goes on
    /// when somebody does.
    Asks,
    /// About every second while a picture is sent.
    Rates(Rates),
    /// Instead of [`Msg::Rates`], how it goes with a file that the receiver
    /// plays by itself: on every change, and about every second, also once
    /// before the first [`Msg::Playing`]. Then [`Control::remote`] works.
    Playback(Playback),
    /// The receiver shows the picture this much later than others would.
    Behind(Duration),
    /// The screen is shared, but there is no sound to go with it.
    NoSound,
    /// The job is over, with what went wrong or that the receiver ended it.
    /// Always the last message.
    Ended(Option<Failure>),
}

/// What the user does with a running job.
#[derive(Debug, Clone)]
pub struct Control {
    /// Works from the start, also while the job connects.
    pub stopper: Stopper,
    /// Pauses and moves a file that the receiver plays by itself. What comes
    /// of it is in [`Msg::Playback`].
    pub remote: Remote,
}

/// Starts `job` with `options` (which name the receiver) on a thread of its
/// own and returns at once. The job has ended when [`Msg::Ended`] comes.
pub fn start(
    job: Job,
    mut options: Options,
    sound: bool,
    send: impl Fn(Msg) + Clone + Send + 'static,
) -> Control {
    let screen = matches!(job, Job::Screen(_));
    // An audio file without its sound would be nothing.
    if !sound && !matches!(job, Job::Audio(_)) {
        options = options.no_audio();
    }
    let control = Control {
        stopper: Stopper::new(),
        remote: Remote::new(),
    };
    let mut playing = false;
    let mut meter = RateMeter::default();
    let (events, pins) = (send.clone(), send.clone());
    let answered = Arc::new(AtomicBool::new(false));
    let tried = answered.clone();
    // The later requests come with an address instead of the name.
    let receiver = Arc::<OnceLock<PinRequest>>::default();
    let asking = receiver.clone();
    let ask = move |req: &PinRequest| {
        let (answer, pin) = mpsc::channel();
        let name = &asking.get_or_init(|| req.clone()).name;
        pins(Msg::Pin(name.clone(), answer));
        let pin = pin.recv_timeout(PIN_WAIT).ok();
        answered.store(pin.is_some(), Ordering::Relaxed);
        pin
    };
    let options = options
        .stopper(control.stopper.clone())
        .remote(control.remote.clone())
        .on_pin(ask.clone())
        .on_event(move |e| match e {
            Event::Connected(c) => c
                .receivers
                .iter()
                .for_each(|r| events(Msg::Connected(r.protocol))),
            Event::Started(s) => {
                events(Msg::Playing);
                if screen && sound && s.audio.is_none() {
                    events(Msg::NoSound);
                }
            }
            Event::Paired(_) => events(Msg::Paired),
            Event::Receiver(r) if r.state == ReceiverState::Asks => events(Msg::Asks),
            Event::Receiver(r) if r.state == ReceiverState::Lost => {
                events(Msg::Reconnecting);
            }
            Event::Receiver(r) if r.state == ReceiverState::Reconnected => {
                events(Msg::Playing);
            }
            Event::Stats(s) => events(Msg::Rates(meter.next(s))),
            Event::Playback(p) => {
                events(Msg::Playback(*p));
                // Not before: until then it could be a picture that plays.
                if !std::mem::replace(&mut playing, true) {
                    events(Msg::Playing);
                }
            }
            Event::Behind(b) => events(Msg::Behind(b.by)),
            _ => {}
        });
    let asked = control.stopper.clone();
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
        let mut session = begin();
        // A PIN is easily mistyped: ask for the next one. Only that: another
        // begin could have the desktop ask what to share every time.
        while let (Err(e), Some(receiver)) = (&session, receiver.get()) {
            if e.code() != Some("pairing-rejected") || !tried.swap(false, Ordering::Relaxed) {
                break;
            }
            session = pair_with(&receiver.address, &options, &ask).and_then(|_| begin());
        }
        let failure = match session.and_then(Session::wait) {
            Ok(end) => Failure::of_end(&end),
            Err(e) => Failure::of_error(&e),
        };
        // What fails because the user stopped it is not news.
        send(Msg::Ended(failure.filter(|_| !asked.stopped())));
    });
    control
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
        let control = start(job, options, sound, move |m| tx.send(m).unwrap());
        (control.stopper, rx)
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
        let failure = end(&rx).unwrap();
        assert_eq!(failure.reason, Reason::FileMissing);
        assert!(failure.detail.contains("no such file"));
    }

    #[test]
    fn audio_files_ignore_the_sound_switch() {
        let job = Job::Audio("/does/not/exist.mp3".into());
        let (_, rx) = run(job, Options::new().to("127.0.0.1:9"), false);
        let failure = end(&rx).unwrap();
        assert_eq!(failure.reason, Reason::FileMissing);
        assert!(failure.detail.contains("no such file"));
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

    /// Answers requests as a receiver that shows a PIN and takes none.
    /// Returns whether it was a session that wanted to start.
    fn refuse(connection: std::net::TcpStream) -> bool {
        use std::io::{BufRead, BufReader, Read, Write};
        let mut started = false;
        let mut answers = connection.try_clone().unwrap();
        let mut requests = BufReader::new(connection);
        loop {
            let (mut path, mut sequence, mut length) = (String::new(), String::new(), 0);
            loop {
                let mut line = String::new();
                if requests.read_line(&mut line).unwrap_or(0) == 0 {
                    return started;
                }
                match line.trim_end().split_once(": ") {
                    Some(("CSeq", n)) => sequence = n.to_owned(),
                    Some(("Content-Length", n)) => length = n.parse().unwrap(),
                    None if line == "\r\n" => break,
                    None => path = line.split(' ').nth(1).unwrap().to_owned(),
                    _ => {}
                }
            }
            let mut body = vec![0; length];
            requests.read_exact(&mut body).unwrap();
            // TLVs: 0x06 is the state, 0x13 the flags of a pairing without a
            // PIN, 0x07 the error (2: authentication), 0x02 and 0x03 the salt
            // and the key.
            let state = |n: u8| body.windows(3).any(|w| w == [6, 1, n]);
            let body = if path != "/pair-setup" {
                vec![]
            } else if state(1) && body.windows(2).any(|w| w == [0x13, 1]) {
                started = true;
                vec![6, 1, 2, 7, 1, 2]
            } else if state(1) {
                let key = [[3, 255].as_slice(), &[5; 255], &[3, 129], &[5; 129]].concat();
                [[6, 1, 2, 2, 16].as_slice(), &[7; 16], &key].concat()
            } else {
                vec![6, 1, 4, 7, 1, 2]
            };
            let head = format!(
                "RTSP/1.0 200 OK\r\nCSeq: {sequence}\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            answers.write_all(head.as_bytes()).unwrap();
            answers.write_all(&body).unwrap();
        }
    }

    #[test]
    fn a_wrong_pin_repeats_only_the_pairing() {
        let tv = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = tv.local_addr().unwrap().to_string();
        let starts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = starts.clone();
        std::thread::spawn(move || {
            for connection in tv.incoming() {
                let started = refuse(connection.unwrap());
                counted.fetch_add(started.into(), Ordering::SeqCst);
            }
        });
        let file = std::env::current_exe().unwrap();
        let (_, rx) = run(Job::Audio(file), Options::new().to(&addr), true);
        for pin in ["1111", "2222", "3333"] {
            match rx.recv_timeout(Duration::from_secs(20)) {
                Ok(Msg::Pin(name, answer)) => {
                    assert_eq!(name, addr);
                    answer.send(pin.into()).unwrap();
                }
                m => panic!("{m:?}"),
            }
        }
        // Gives up at the fourth.
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(20)),
            Ok(Msg::Pin(..))
        ));
        assert_eq!(end(&rx), None);
        assert_eq!(starts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn titles() {
        let title = Job::Video("/films/Tom & Jerry.mkv".into()).title();
        assert_eq!(title, "Playing Tom & Jerry.mkv");
    }
}
