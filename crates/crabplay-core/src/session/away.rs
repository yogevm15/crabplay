//! A film that is sent as a picture while its receivers come and go.

use std::sync::atomic::Ordering;
use std::sync::{Mutex, MutexGuard};

use super::contract::{picture, video, Screen, FPS};
use super::rejoin::Backoff;
use super::*;
use crate::airplay::fake_mirror::FakeMirror;
use crate::cast::fake::FakeCast;
use crate::dlna::fake::{FakeRenderer, Habits, Memory};
use crate::events::Events;
use crate::miracast::fake_sink::FakeSink;
use crate::storage::{tests::temp_dir, Storage};
use crate::types::{EncodedFrame, PCM_FRAME};
use crate::util::stop::Stop;

type Tv = Arc<dyn Screen + Send + Sync>;

fn pair<S: Screen + Send + Sync + 'static>(tv: impl Fn() -> S) -> [Tv; 2] {
    [Arc::new(tv()), Arc::new(tv())]
}

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

/// A session that plays a film from its tenth second on.
struct Show {
    /// All that happened, and when.
    events: Arc<Mutex<Vec<(Instant, Event)>>>,
    /// Whether a receiver that was lost can be reached again.
    back: Arc<AtomicBool>,
    stop: Stop,
    session: std::thread::JoinHandle<Result<()>>,
}

const START: Duration = Duration::from_secs(10);
const LENGTH: Duration = Duration::from_secs(60);

impl Show {
    /// Each receiver that is lost comes back as the second one of its pair.
    fn start(input: InputSpec, pairs: Vec<[Tv; 2]>) -> Show {
        let events = Arc::<Mutex<Vec<_>>>::default();
        let back = Arc::<AtomicBool>::default();
        let mut ctx = Ctx::new(Storage::memory());
        let heard = events.clone();
        ctx.events = Events::to(move |e| heard.lock().unwrap().push((Instant::now(), e)));
        let mut options = crate::Options::new().start_at(START);
        for n in 0..pairs.len() {
            options = options.to(format!("127.0.0.1:{}", 7000 + n));
        }
        let opts = options.play_options(input);
        let tv = move |t: &Target, again: usize| {
            let pair = &pairs[usize::from(t.addr.port() - 7000)];
            pair[again].clone()
        };
        let mut rejoin = Rejoin::system(secs(60), &ctx);
        rejoin.look_up = Arc::new(Target::clone);
        rejoin.backoff = Backoff {
            first: Duration::from_millis(100),
            max: Duration::from_millis(100),
        };
        let (tv_again, there) = (tv.clone(), back.clone());
        rejoin.connect = Arc::new(move |t, wish, _| {
            if wish.again && !there.load(Ordering::Acquire) {
                return Err(Error::closed("nobody there"));
            }
            tv_again(t, 1).connect(wish)
        });
        let stop = ctx.stop.clone();
        let session = std::thread::spawn(move || {
            play_with(
                None,
                opts,
                Frames::none(),
                &|t: &Target, wish: &Wish| tv(t, 0).connect(wish),
                &|t| ways::connect_player(t, &ctx),
                &ctx,
                &rejoin,
            )
        });
        Show {
            events,
            back,
            stop,
            session,
        }
    }

    fn events(&self) -> MutexGuard<'_, Vec<(Instant, Event)>> {
        self.events.lock().unwrap()
    }

    /// Waits until `f` finds something in the events.
    fn wait<T>(&self, what: &str, mut f: impl FnMut(&(Instant, Event)) -> Option<T>) -> T {
        let until = Instant::now() + secs(30);
        loop {
            if let Some(found) = self.events().iter().find_map(&mut f) {
                return found;
            }
            assert!(Instant::now() < until, "never saw {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait_for(&self, state: ReceiverState) -> Instant {
        let what = format!("{state:?}");
        self.wait(&what, |(at, e)| match e {
            Event::Receiver(r) if r.state == state => Some(*at),
            _ => None,
        })
    }

    fn positions(&self) -> Vec<(Instant, Duration)> {
        let events = self.events();
        let positions = events.iter().filter_map(|(at, e)| match e {
            Event::Stats(s) => Some((*at, s.position?)),
            _ => None,
        });
        positions.collect()
    }

    /// Waits for the next position that is said.
    fn position(&self) -> Duration {
        let now = Instant::now();
        self.wait("a position", |(at, e)| match e {
            Event::Stats(s) if *at > now => s.position,
            _ => None,
        })
    }

    fn end(self) {
        self.stop.request();
        self.session.join().unwrap().unwrap();
    }
}

fn film(name: &str) -> Option<std::path::PathBuf> {
    film_of(name, "testsrc2=s=320x180:r=25")
}

/// With these pictures.
fn film_of(name: &str, pictures: &str) -> Option<std::path::PathBuf> {
    let (bin, _) = ffmpeg::tests::real_ffmpeg()?;
    let film = temp_dir(name).join("film.mp4");
    let length = LENGTH.as_secs().to_string();
    let made = ffmpeg::command(&bin)
        .args(["-v", "error", "-f", "lavfi", "-t", &length])
        .args(["-i", pictures, "-f", "lavfi", "-t"])
        .args([&length, "-i", "sine", "-c:v", "libx264", "-fps_mode", "vfr"])
        .args(["-preset", "ultrafast", "-c:a", "aac"])
        .arg(&film)
        .status();
    assert!(made.unwrap().success());
    Some(film)
}

/// The pictures come steadily, each before the time to show it. Returns for
/// how long.
fn steady(what: &str, tv: &Tv) -> Duration {
    let pictures = tv.pictures();
    let late = pictures.iter().filter(|p| p.at > p.due).count();
    assert!(late * 20 < pictures.len(), "{what}: {late} were late");
    let gaps = pictures
        .windows(2)
        .map(|p| p[1].due.checked_duration_since(p[0].due));
    let in_order: Option<Vec<_>> = gaps.collect();
    let gap = in_order.unwrap().into_iter().max().unwrap();
    assert!(gap < secs(1), "{what}: {gap:?} without one");
    pictures[pictures.len() - 1].due - pictures[0].due
}

/// Whatever the protocol, the viewer misses nothing, however long the
/// receiver is away.
#[test]
fn a_film_waits_for_its_receiver() {
    let Some(film) = film("away") else {
        return;
    };
    const SONG: &str = "AirPlay, a song";
    let receivers = [
        ("AirPlay", pair(FakeMirror::tv)),
        (SONG, pair(FakeMirror::tv)),
        ("Google Cast", pair(FakeCast::tv)),
        ("Miracast", pair(FakeSink::tv)),
        ("DLNA", pair(|| FakeRenderer::tv(secs(1)))),
    ];
    std::thread::scope(|scope| {
        for (what, pair) in receivers {
            let input = match what {
                SONG => InputSpec::Audio(film.clone().into()),
                _ => InputSpec::Path(film.clone().into()),
            };
            scope.spawn(move || waits_for(what, input, pair));
        }
    });
    std::fs::remove_dir_all(film.parent().unwrap()).unwrap();
}

fn waits_for(what: &str, input: InputSpec, [before, after]: [Tv; 2]) {
    let show = Show::start(input, vec![[before.clone(), after.clone()]]);
    // A receiver that speaks Miracast gives a sign of life every five seconds.
    show.wait("the film", |(_, e)| match e {
        Event::Stats(s) if s.position? >= START + secs(7) => Some(()),
        _ => None,
    });
    steady(what, &before);
    let gone = Instant::now();
    before.vanish();
    show.wait_for(ReceiverState::Lost);
    let positions = show.positions();
    let (_, shown) = *positions.iter().rfind(|(at, _)| *at <= gone).unwrap();

    // It goes back to about there, and stays there. The session notices a
    // moment later.
    std::thread::sleep(secs(1));
    let place = show.position();
    let missed = place.saturating_sub(shown);
    let again = shown.saturating_sub(place);
    assert!(
        missed < secs(2) && again < secs(7),
        "{what}: {shown:?}, {place:?}"
    );
    std::thread::sleep(secs(3));
    assert_eq!(show.position(), place, "{what}");
    // A program that sends the film itself finds the place by this.
    let sign = |(_, e): &(Instant, Event)| match e {
        Event::Stats(s) => s.shown,
        _ => None,
    };
    let sign = show.events().iter().filter_map(sign).next_back();
    assert!(sign.unwrap() < gone + secs(1), "{what}");

    show.back.store(true, Ordering::Release);
    let returned = show.wait_for(ReceiverState::Reconnected);
    std::thread::sleep(secs(5));
    let position = show.position() - place;
    let time = returned.elapsed();
    assert!(
        position < time && position + secs(3) > time,
        "{what}: {position:?} in {time:?}"
    );
    let (pictures, sound) = (steady(what, &after), after.sound());
    for got in [pictures, sound] {
        assert!(got + secs(3) > time, "{what}: {pictures:?}, {sound:?}");
    }
    show.end();
}

/// One like Kodi: it begins with the little that it has just got, and as soon as
/// it notices that this is not enough, it waits for a long time.
#[test]
fn a_film_does_not_run_dry() {
    let Some(film) = film("dry") else {
        return;
    };
    let renderer = || {
        let memory = Memory {
            start: Duration::from_millis(300),
            again: secs(8),
            output: Duration::from_millis(500),
            stands: true,
        };
        let habits = Habits {
            live: Some(memory),
            ..Habits::default()
        };
        Arc::new(FakeRenderer::start(habits))
    };
    let (dlna, airplay) = (renderer(), pair(FakeMirror::tv));
    let mirror = airplay[0].clone();
    let input = InputSpec::Path(film.clone().into());
    let show = Show::start(input, vec![[dlna.clone(), renderer()], airplay]);
    show.wait("the film", |(_, e)| match e {
        Event::Stats(s) if s.position? >= START + secs(8) => Some(()),
        _ => None,
    });
    let position = dlna.position();
    let time = show.position() - START;
    // It plays from the beginning, or nearly so, and is in step.
    assert!(
        position > secs(6) && position < time + secs(1),
        "{position:?} of {time:?}"
    );
    let loads = |a: &&String| *a == "SetAVTransportURI";
    assert_eq!(dlna.log().iter().filter(loads).count(), 1);
    // The other one does not get more at once than it takes.
    steady("AirPlay", &mirror);
    show.end();
    std::fs::remove_dir_all(film.parent().unwrap()).unwrap();
}

/// The others go on without the one that is lost.
#[test]
fn a_film_does_not_wait_for_some_of_its_receivers() {
    let Some(film) = film("some-away") else {
        return;
    };
    let (one, other) = (pair(FakeMirror::tv), pair(FakeMirror::tv));
    let ([lost, later], [stays, _]) = (one.clone(), other.clone());
    let input = InputSpec::Path(film.clone().into());
    let show = Show::start(input, vec![one, other]);
    show.wait("the film", |(_, e)| match e {
        Event::Stats(s) if s.position? >= START + secs(2) => Some(()),
        _ => None,
    });
    lost.vanish();
    show.wait_for(ReceiverState::Lost);
    show.back.store(true, Ordering::Release);
    show.wait_for(ReceiverState::Reconnected);
    std::thread::sleep(secs(2));
    steady("the one that stays", &stays);
    steady("the one that comes back", &later);
    let positions = show.positions();
    let ahead = |w: &[(Instant, Duration)]| w[1].1 > w[0].1;
    assert!(positions.windows(2).all(ahead), "{positions:?}");
    show.end();
    std::fs::remove_dir_all(film.parent().unwrap()).unwrap();
}

/// Stops the ffmpeg that reads `film`, as when the computer sleeps, or has it
/// go on.
#[cfg(target_os = "linux")]
fn freeze(film: &Path, on: bool) {
    let reads = |pid: &str| {
        let arguments = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        let arguments = String::from_utf8_lossy(&arguments).into_owned();
        pid.parse::<u32>().is_ok() && arguments.contains(film.to_str().unwrap())
    };
    let processes = std::fs::read_dir("/proc").unwrap();
    let pids = processes.map(|p| p.unwrap().file_name().into_string().unwrap());
    let pid = pids.into_iter().find(|pid| reads(pid)).unwrap();
    let signal = if on { "-STOP" } else { "-CONT" };
    let kill = std::process::Command::new("kill")
        .args([signal, &pid])
        .status();
    assert!(kill.unwrap().success());
}

/// What it missed is not made up for.
#[cfg(target_os = "linux")]
#[test]
fn a_film_goes_on_where_it_was_when_the_computer_wakes_up() {
    const ASLEEP: Duration = Duration::from_secs(4);
    let Some(film) = film("asleep") else {
        return;
    };
    let [tv, other] = pair(FakeMirror::tv);
    let input = InputSpec::Path(film.clone().into());
    let show = Show::start(input, vec![[tv.clone(), other]]);
    show.wait("the film", |(_, e)| match e {
        Event::Stats(s) if s.position? >= START + secs(2) => Some(()),
        _ => None,
    });
    let before = show.position();
    freeze(&film, true);
    std::thread::sleep(ASLEEP);
    freeze(&film, false);
    let awake = Instant::now();
    tv.pictures();
    std::thread::sleep(ASLEEP);
    let went = show.position() - before;
    let time = awake.elapsed();
    assert!(
        went > time - secs(2) && went < time + secs(1),
        "{went:?} in {time:?}"
    );
    steady("AirPlay", &tv);
    show.end();
    std::fs::remove_dir_all(film.parent().unwrap()).unwrap();
}

/// A recording of a screen has no pictures while that stands still. The film goes
/// on meanwhile.
#[test]
fn a_still_part_does_not_stop_a_film() {
    let still = "testsrc2=s=320x180:r=25,select=not(between(t\\,12\\,24))";
    let Some(film) = film_of("still", still) else {
        return;
    };
    let tv = pair(FakeMirror::tv);
    let input = InputSpec::Path(film.clone().into());
    let show = Show::start(input, vec![tv.clone()]);
    show.wait("the film", |(_, e)| match e {
        Event::Stats(s) if s.position? >= START + secs(16) => Some(()),
        _ => None,
    });
    let pictures = steady("AirPlay", &tv[0]);
    let sound = tv[0].sound();
    assert!(
        pictures >= secs(15) && sound >= secs(15),
        "{pictures:?}, {sound:?}"
    );
    show.end();
    std::fs::remove_dir_all(film.parent().unwrap()).unwrap();
}

/// ffmpeg writes sound before the picture of the same time, and makes up for a
/// still part of a recording when that is over. When nobody reads that, it waits.
struct Uneven {
    info: StreamInfo,
    /// In the order in which they are written, and when that is.
    frames: std::vec::IntoIter<(Duration, EncodedFrame)>,
    began: Option<Instant>,
}

impl Uneven {
    /// The time by which the sound comes first.
    const SOONER: Duration = Duration::from_millis(230);
    const LENGTH: u32 = 10;

    fn new() -> Uneven {
        let audio = AudioInfo {
            sample_rate: 48_000,
            channels: 2,
        };
        let mut frames = Vec::new();
        for n in 0..Self::LENGTH * FPS {
            let time = secs(1) * n / FPS;
            // Two seconds of every five are still.
            let still = Duration::from_millis(time.as_millis() as u64 % 5000);
            let more = secs(3).saturating_sub(still);
            let more = if still < secs(1) {
                Duration::ZERO
            } else {
                more
            };
            let picture = picture(n, n.is_multiple_of(FPS / 2), 1000);
            frames.push((time + more + Self::SOONER, picture));
        }
        for n in 0..Self::LENGTH * audio.sample_rate / PCM_FRAME {
            let sound = EncodedFrame {
                track: TrackKind::Audio,
                pts: (n * PCM_FRAME).into(),
                keyframe: true,
                data: vec![1; PCM_FRAME as usize * 4].into(),
            };
            let time = secs((n * PCM_FRAME).into()) / audio.sample_rate;
            frames.push((time, sound));
        }
        frames.sort_by_key(|(at, _)| *at);
        Uneven {
            info: StreamInfo {
                video: video(),
                audio: Some(audio),
            },
            frames: frames.into_iter(),
            began: None,
        }
    }
}

impl Input for Uneven {
    fn info(&self) -> &StreamInfo {
        &self.info
    }

    fn next_frame(&mut self) -> Result<Option<EncodedFrame>> {
        let began = *self.began.get_or_insert_with(Instant::now);
        Ok(self.frames.next().map(|(at, frame)| {
            std::thread::sleep((began + at).saturating_duration_since(Instant::now()));
            frame
        }))
    }

    fn describe(&self) -> String {
        "uneven".into()
    }

    fn finish(self: Box<Self>, _: bool) -> Result<()> {
        Ok(())
    }
}

/// However far apart sound and picture leave ffmpeg, the film keeps its speed.
#[test]
fn sound_and_picture_do_not_wait_for_each_other() {
    let tv = FakeMirror::tv();
    let wish = Wish {
        latency_ms: None,
        audio: true,
        explicit_size: false,
        again: false,
    };
    let sink = tv.connect(&wish).unwrap();
    let length = secs(Uneven::LENGTH.into());
    let place = Place::new(Duration::ZERO, length, false);
    let ctx = Ctx::new(Storage::memory());
    let input = Box::new(Uneven::new());
    let route = events::Route::Ffmpeg;
    let never = |_: &Error| false;
    let end = stream(
        input,
        Some(place),
        route,
        750,
        Duration::ZERO,
        vec![sink],
        never,
        &ctx,
    );
    assert_eq!(end.unwrap().unwrap(), EndReason::Eof);
    let pictures = tv.pictures();
    assert_eq!(pictures.len() as u32, Uneven::LENGTH * FPS);
    let gaps = pictures.windows(2).map(|p| p[1].due - p[0].due);
    let stops: Vec<_> = gaps.filter(|gap| *gap > secs(1) / 5).collect();
    // The first still part comes as a surprise. After that, there is time.
    assert!(stops.len() == 1 && stops[0] < secs(5) / 2, "{stops:?}");
    let sound = tv.sound();
    assert!(sound + secs(1) / 2 > length, "{sound:?}");
}
