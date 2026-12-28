//! What every [`Sink`] and every [`Player`] has to do, whatever its protocol.
//! The session relies on all of it, so each protocol has a test that runs
//! [`sink`] or [`player`] against its fake receiver.

use std::io::Read;
use std::ops::RangeInclusive;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::rejoin::is_loss;
use crate::ctx::Ctx;
use crate::error::{ErrorKind, Result};
use crate::media::clock::{MediaClock, SessionClock, Tolerance};
use crate::media::item::{AudioTrack, Contents, Item, VideoTrack};
use crate::net::serve::{Body, MediaServer};
use crate::net::target::Target;
use crate::storage::Storage;
use crate::types::{
    AudioInfo, EncodedFrame, KeyframeNeed, PlayState, Playback, Player, Protocol, Sink, SinkStatus,
    TrackKind, VideoCodec, VideoInfo, VideoProgress, Wish, PCM_FRAME, VIDEO_CLOCK_RATE,
};
use crate::util::ratio::Ratio;
use crate::util::vectors;

/// How long a lost or closed connection may go unnoticed.
const NOTICED: Duration = Duration::from_secs(15);
/// How long stopping may take, also when nobody answers.
const STOPPED: Duration = Duration::from_secs(3);

/// Waits until `f` gives something.
fn wait<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let until = Instant::now() + NOTICED;
    loop {
        if let Some(found) = f() {
            return found;
        }
        assert!(Instant::now() < until, "never saw {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

// ---------------------------------------------------------------------------
// Sinks

/// A fake receiver of a picture and sound, with full HD at 60 fps.
pub trait Screen {
    /// Connects a sink to it, without pairing.
    fn connect(&self, wish: &Wish) -> Result<Box<dyn Sink>>;
    /// From now on the network carries this many bytes a second (0: any
    /// number).
    fn slow_down(&self, rate: usize);
    /// It leaves the network without a goodbye.
    fn vanish(&self);
    /// Its user ends the session there.
    fn leave(&self);
    /// The pictures that arrived since the last call.
    fn pictures(&self) -> Vec<Arrival>;
    /// How much sound has arrived.
    fn sound(&self) -> Duration;
}

/// A picture that arrived.
#[derive(Debug, Clone, Copy)]
pub struct Arrival {
    pub at: Instant,
    /// When its timestamp says to show it.
    pub due: Instant,
    pub bytes: usize,
}

/// Runs every check of a sink, each on a receiver of its own.
pub fn sink<S: Screen>(start: impl Fn() -> S + Sync) {
    let checks: [fn(&S); 6] = [
        begins_with_a_keyframe,
        does_not_wait_for_the_network,
        shows_pictures_when_they_were_taken,
        takes_any_sound,
        notices_a_loss,
        notices_the_end,
    ];
    // They wait most of the time.
    std::thread::scope(|scope| {
        for check in checks {
            let start = &start;
            scope.spawn(move || check(&start()));
        }
    });
}

pub const FPS: u32 = 30;

/// The time between two pictures.
fn frame() -> Duration {
    Duration::from_secs(1) / FPS
}

/// The stream that the pictures are of.
pub fn video() -> VideoInfo {
    VideoInfo {
        codec: VideoCodec::H264,
        width: 1920,
        height: 1080,
        fps: Ratio::integer(FPS),
        avcc: vectors::load("airplay-mirror/video.txt")
            .iter()
            .find(|v| v.name() == "avcC record for codec packet")
            .unwrap()
            .hex("payload"),
    }
}

/// A picture of `bytes` bytes. Nothing decodes it: only its beginning is real.
pub fn picture(n: u32, keyframe: bool, bytes: usize) -> EncodedFrame {
    let unit = if keyframe { 0x65 } else { 0x41 };
    let mut data = Vec::new();
    data.extend((bytes as u32 + 2).to_be_bytes());
    data.extend([unit, 0x88]);
    data.resize(data.len() + bytes, 0xa5);
    EncodedFrame {
        track: TrackKind::Video,
        pts: u64::from(n * VIDEO_CLOCK_RATE / FPS),
        keyframe,
        data: data.into(),
    }
}

/// A sink under test and what is played on it.
struct Session {
    sink: Box<dyn Sink>,
    audio: Option<AudioInfo>,
    /// When the picture 0 was taken.
    epoch: Instant,
    /// Sound frames pushed so far.
    sounds: u64,
    /// How much of it the sink took.
    heard: Duration,
    progress: VideoProgress,
    /// Frames it did not take.
    dropped: u32,
    /// How long each push took.
    pushes: Vec<Duration>,
}

impl Session {
    fn start(receiver: &impl Screen, audio: Option<AudioInfo>) -> Session {
        let wish = Wish {
            latency_ms: None,
            audio: audio.is_some(),
            explicit_size: false,
            again: false,
        };
        let mut sink = receiver.connect(&wish).unwrap();
        let clock = SessionClock::new(Arc::new(MediaClock::new()));
        sink.set_clock(clock.clone());
        sink.start(&video(), audio.as_ref()).unwrap();
        let epoch = Instant::now();
        let clock = clock.clock();
        clock.schedule(0, VIDEO_CLOCK_RATE, epoch, Tolerance::DEFAULT);
        Session {
            sink,
            audio,
            epoch,
            sounds: 0,
            heard: Duration::ZERO,
            progress: VideoProgress::default(),
            dropped: 0,
            pushes: Vec::new(),
        }
    }

    fn push(&mut self, frame: &EncodedFrame) -> Result<SinkStatus> {
        let before = Instant::now();
        let status = self.sink.push(frame);
        self.pushes.push(before.elapsed());
        self.count();
        self.dropped += u32::from(matches!(status, Ok(SinkStatus::Dropped)));
        status
    }

    /// Counts never go back.
    fn count(&mut self) {
        let (old, new) = (self.progress, self.sink.video_progress());
        let ahead =
            new.sent >= old.sent && new.bytes_sent >= old.bytes_sent && new.dropped >= old.dropped;
        assert!(ahead, "{old:?}, then {new:?}");
        self.progress = new;
    }

    fn sleep_until(&self, picture: u32) {
        let due = self.epoch + frame() * picture;
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
    }

    /// Plays these pictures of `bytes` bytes at the time they are taken, and
    /// the sound that goes with them.
    fn play(&mut self, pictures: RangeInclusive<u32>, bytes: usize) -> Result<SinkStatus> {
        let mut status = SinkStatus::Accepted;
        for n in pictures {
            self.sleep_until(n);
            status = self.push(&picture(n, n.is_multiple_of(FPS / 2), bytes))?;
            let Some(AudioInfo {
                sample_rate,
                channels,
            }) = self.audio
            else {
                continue;
            };
            let sound = Duration::from_secs(PCM_FRAME.into()) / sample_rate;
            while sound * self.sounds as u32 <= frame() * n {
                let samples = (0..PCM_FRAME * u32::from(channels)).map(|i| i as i16);
                let sound_frame = EncodedFrame {
                    track: TrackKind::Audio,
                    pts: self.sounds * u64::from(PCM_FRAME),
                    keyframe: true,
                    data: samples.flat_map(i16::to_le_bytes).collect(),
                };
                if self.push(&sound_frame)? == SinkStatus::Accepted {
                    self.heard += sound;
                }
                self.sounds += 1;
            }
        }
        Ok(status)
    }

    /// Stops it, twice.
    fn stop(mut self) -> Result<()> {
        let before = Instant::now();
        let result = self.sink.stop();
        assert!(before.elapsed() < STOPPED, "took {:?}", before.elapsed());
        self.sink.stop().unwrap();
        self.count();
        result
    }
}

/// Nothing decodes before the first keyframe.
fn begins_with_a_keyframe(receiver: &impl Screen) {
    let mut session = Session::start(receiver, None);
    let status = session.push(&picture(0, false, 100)).unwrap();
    assert_eq!(status, SinkStatus::Dropped);
    // As many as a receiver has in its memory before it shows them.
    for n in 1..=4 {
        let status = session.push(&picture(n, n == 1, 100)).unwrap();
        assert_eq!(status, SinkStatus::Accepted);
        assert_ne!(session.sink.keyframe_need(), KeyframeNeed::Required);
    }
    let mut arrived = Vec::new();
    wait("the pictures", || {
        arrived.extend(receiver.pictures());
        (arrived.len() == 4).then_some(())
    });
    session.stop().unwrap();
}

/// Whatever the network does not take is dropped, up to a keyframe. The
/// sound goes on, and so do the other receivers of the session.
fn does_not_wait_for_the_network(receiver: &impl Screen) {
    let stereo = AudioInfo {
        sample_rate: 44_100,
        channels: 2,
    };
    let mut session = Session::start(receiver, Some(stereo));
    session.play(0..=9, 1_000).unwrap();
    receiver.slow_down(1_000);
    session.play(10..=99, 100_000).unwrap();
    let dropped = u64::from(session.dropped) + session.progress.dropped;
    assert!(dropped > 0, "{:?}", session.progress);
    // This computer may be busy with something else now and then.
    let slow = |d: &&Duration| **d > Duration::from_millis(5);
    let waited = session.pushes.iter().filter(slow).count();
    assert!(waited * 20 < session.pushes.len(), "{:?}", session.pushes);
    session.stop().unwrap();
}

/// Timestamps are capture times, not those when a frame came by.
fn shows_pictures_when_they_were_taken(receiver: &impl Screen) {
    const COUNT: u32 = 30;
    let mut session = Session::start(receiver, None);
    for n in 0..COUNT {
        // In threes: two of them late.
        session.sleep_until(n / 3 * 3 + 2);
        let status = session.push(&picture(n, n == 0, 1_000)).unwrap();
        assert_eq!(status, SinkStatus::Accepted);
    }
    let mut arrived = Vec::new();
    wait("all pictures", || {
        arrived.extend(receiver.pictures());
        (arrived.len() == COUNT as usize).then_some(())
    });
    assert!(arrived.iter().all(|a| a.bytes >= 1_000), "{arrived:?}");
    let in_time = arrived.iter().filter(|a| a.at <= a.due).count();
    assert!(in_time * 2 > arrived.len(), "{arrived:?}");
    let delays = (0..).zip(&arrived).map(|(n, a): (u32, &Arrival)| {
        let taken = session.epoch + frame() * n;
        a.due
            .checked_duration_since(taken)
            .expect("shown before it was taken")
    });
    let (least, most) = (delays.clone().min().unwrap(), delays.max().unwrap());
    assert!(
        most - least < Duration::from_millis(5),
        "{least:?} {most:?}"
    );
    session.stop().unwrap();
}

/// The session's sound has the rate that suits the first receiver.
fn takes_any_sound(receiver: &impl Screen) {
    for (sample_rate, channels) in [(44_100, 2), (44_100, 1), (48_000, 2), (48_000, 1)] {
        let before = receiver.sound();
        let audio = AudioInfo {
            sample_rate,
            channels,
        };
        let mut session = Session::start(receiver, Some(audio));
        session.play(0..=2 * FPS, 1_000).unwrap();
        let heard = session.heard;
        assert!(heard > Duration::from_secs(1), "took only {heard:?}");
        let arrived = wait("the sound", || {
            Some(receiver.sound() - before).filter(|sound| *sound > heard * 4 / 5)
        });
        assert!(arrived < heard * 6 / 5, "{arrived:?} instead of {heard:?}");
        session.stop().unwrap();
    }
}

/// It may come back: the session connects it again.
fn notices_a_loss(receiver: &impl Screen) {
    let mut session = Session::start(receiver, None);
    session.play(0..=9, 1_000).unwrap();
    receiver.vanish();
    let vanished = Instant::now();
    let pictures = NOTICED.as_secs() as u32 * FPS;
    let e = session.play(10..=pictures, 1_000).unwrap_err();
    assert!(is_loss(&e), "{e:?}");
    // What it missed by then is known, too: a file goes back that far.
    let shown = session.progress.shown;
    assert!(shown.is_none_or(|at| at < vanished + frame()), "{shown:?}");
    // Nobody is there to say goodbye to.
    let _ = session.stop();
}

/// It is not connected again then.
fn notices_the_end(receiver: &impl Screen) {
    let mut session = Session::start(receiver, None);
    session.play(0..=9, 1_000).unwrap();
    receiver.leave();
    let mut n = 10;
    wait("the end", || {
        n += 1;
        let status = session.play(n..=n, 1_000).unwrap();
        (status == SinkStatus::Finished).then_some(())
    });
    let _ = session.stop();
}

// ---------------------------------------------------------------------------
// Players

/// A fake receiver that plays files by itself. The next one it gets is always
/// [`film`].
pub trait Renderer {
    /// Connects a player to it.
    fn connect(&self, ctx: &Ctx) -> Result<Box<dyn Player>>;
    /// Whether something plays there, whoever started it.
    fn is_playing(&self) -> bool;
    /// The film gets to its end.
    fn finish(&self);
    /// Somebody has it play something else.
    fn take(&self);
    /// It leaves the network without a goodbye.
    fn vanish(&self);
    /// It is on the network again, where it still plays the film.
    fn come_back(&self);
    /// From now on it refuses every file.
    fn refuse(&self);
    /// From now on it cannot reach this computer, whose firewall is in the
    /// way: it takes the URL of a file, but fetches nothing.
    fn block(&self);
    /// From now on it takes forever to load a file.
    fn hesitate(&self);
}

/// How long [`film`] plays.
pub const LENGTH: Duration = Duration::from_secs(60);

struct Film;

impl Body for Film {
    fn size(&self) -> Option<u64> {
        Some(4)
    }

    fn open(&self, from: u64) -> Result<Box<dyn Read + Send>> {
        Ok(Box::new(&b"film"[from as usize..]))
    }
}

/// A file that says of itself what every receiver plays.
pub fn film() -> Item {
    Item {
        title: "A film".into(),
        contents: Contents {
            mime: "video/mp4".into(),
            video: Some(VideoTrack {
                codec: "h264".into(),
                profile: "High".into(),
                level: 40,
                pixel_format: "yuv420p".into(),
                width: 1920,
                height: 1080,
                rotated: false,
            }),
            audio: Some(AudioTrack {
                codec: "aac".into(),
                channels: 2,
                sample_rate: 48_000,
            }),
            duration: Some(LENGTH),
        },
        file: Arc::new(Film),
        #[cfg(feature = "ffmpeg")]
        converter: None,
    }
}

/// Runs every check of a player, each on a receiver of its own.
pub fn player<R: Renderer>(start: impl Fn() -> R) {
    plays_and_pauses(&start());
    leaves_others_alone(&start());
    comes_back_after_a_loss(&start());
    says_that_a_file_is_refused(&start());
    says_that_it_is_blocked(&start());
    gives_up_when_stopped(&start());
}

/// The longest wait for news.
const NEWS: Duration = Duration::from_millis(100);

struct Playing {
    player: Box<dyn Player>,
    server: MediaServer,
}

impl Playing {
    fn connect(receiver: &impl Renderer, ctx: &Ctx) -> Playing {
        let here = Target::at(Protocol::Cast, ([127, 0, 0, 1], 0).into());
        Playing {
            player: receiver.connect(ctx).unwrap(),
            server: MediaServer::start(&here).unwrap(),
        }
    }

    fn load(&mut self, at: Duration) -> Result<()> {
        self.player.load(&film(), &self.server, at)
    }

    /// Waits until it says `state`.
    fn wait(&mut self, state: PlayState) -> Playback {
        wait(&format!("{state:?}"), || {
            Some(self.player.status(NEWS).unwrap()).filter(|now| now.state == state)
        })
    }

    /// Stops it, twice.
    fn stop(mut self) {
        let before = Instant::now();
        self.player.stop().unwrap();
        self.player.stop().unwrap();
        assert!(before.elapsed() < STOPPED, "took {:?}", before.elapsed());
    }
}

fn ctx() -> Ctx {
    Ctx::new(Storage::memory())
}

/// Whether `at` is `secs` or up to ten seconds later.
fn about(at: Duration, secs: u64) -> bool {
    (secs..=secs + 10).contains(&at.as_secs())
}

fn plays_and_pauses(receiver: &impl Renderer) {
    let mut playing = Playing::connect(receiver, &ctx());
    playing.load(Duration::from_secs(20)).unwrap();
    let now = playing.wait(PlayState::Playing);
    assert!(about(now.position, 20), "{now:?}");
    assert!(receiver.is_playing());

    playing.player.set_playing(false).unwrap();
    playing.wait(PlayState::Paused);
    assert!(!receiver.is_playing());
    // Without news it waits for some, or the session would not rest.
    let before = Instant::now();
    for _ in 0..5 {
        playing.player.status(NEWS).unwrap();
    }
    let waited = before.elapsed();
    assert!(waited > NEWS * 2 && waited < NEWS * 20, "{waited:?}");

    // It stays paused.
    playing.player.seek(Duration::from_secs(40)).unwrap();
    wait("the new position", || {
        let now = playing.wait(PlayState::Paused);
        about(now.position, 40).then_some(())
    });
    assert!(!receiver.is_playing());

    playing.player.set_playing(true).unwrap();
    let now = playing.wait(PlayState::Playing);
    assert!(about(now.position, 40), "{now:?}");
    receiver.finish();
    playing.wait(PlayState::Ended);

    // Once more, as a looped file does.
    playing.load(Duration::ZERO).unwrap();
    let now = playing.wait(PlayState::Playing);
    assert!(about(now.position, 0), "{now:?}");
    playing.stop();
    assert!(!receiver.is_playing());
}

fn leaves_others_alone(receiver: &impl Renderer) {
    let mut playing = Playing::connect(receiver, &ctx());
    playing.load(Duration::ZERO).unwrap();
    playing.wait(PlayState::Playing);
    receiver.take();
    playing.wait(PlayState::Taken);
    playing.stop();
    assert!(receiver.is_playing());
}

fn comes_back_after_a_loss(receiver: &impl Renderer) {
    let mut playing = Playing::connect(receiver, &ctx());
    playing.load(Duration::ZERO).unwrap();
    playing.wait(PlayState::Playing);
    receiver.vanish();
    let e = wait("the loss", || playing.player.status(NEWS).err());
    assert!(is_loss(&e), "{e:?}");
    // Not before it answers.
    let e = playing.player.reconnect().unwrap_err();
    assert!(is_loss(&e), "{e:?}");
    receiver.come_back();
    wait("it again", || playing.player.reconnect().ok());
    playing.wait(PlayState::Playing);
    playing.stop();
    assert!(!receiver.is_playing());
}

fn says_that_a_file_is_refused(receiver: &impl Renderer) {
    receiver.refuse();
    let mut playing = Playing::connect(receiver, &ctx());
    let e = playing.load(Duration::ZERO).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Unsupported, "{e:?}");
    assert_ne!(e.code(), Some("blocked"), "{e:?}");
    playing.stop();
}

fn says_that_it_is_blocked(receiver: &impl Renderer) {
    receiver.block();
    let mut playing = Playing::connect(receiver, &ctx());
    let e = playing.load(Duration::ZERO).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Unsupported, "{e:?}");
    assert_eq!(e.code(), Some("blocked"), "{e:?}");
    playing.stop();
}

fn gives_up_when_stopped(receiver: &impl Renderer) {
    receiver.hesitate();
    let ctx = ctx();
    let mut playing = Playing::connect(receiver, &ctx);
    let user = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        ctx.stop.request();
        Instant::now()
    });
    let _ = playing.load(Duration::ZERO).unwrap_err();
    let stopped = user.join().unwrap();
    assert!(stopped.elapsed() < STOPPED, "took {:?}", stopped.elapsed());
    playing.stop();
}
