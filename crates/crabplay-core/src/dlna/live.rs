//! The screen as a renderer fetches it: a stream over HTTP that begins with
//! the newest picture and never ends.
//!
//! A renderer opens it more than once: to see what it is, and to play it. So
//! each connection is a [`Client`] with a queue, a muxer and a timeline of its
//! own, which begins at a keyframe. Older pictures are not sent first: many
//! renderers would stay behind by that much.
//!
//! Until the renderer plays, it gets everything a little late, and then the rest
//! at once: so there is something in its memory for the first bad moment.
//!
//! What waits too long for the network is left out, up to a keyframe, and the
//! timeline closes over the gap: the renderer gets less to play, not something
//! to wait for. [`Stream::trim`] does the same on purpose.
//!
//! A film comes ahead of its time, and goes to the renderer at once. What a
//! client begins with is due, as with the screen, so it is no further behind.
//!
//! All times are 90 kHz ticks since a point before the session.

use std::collections::VecDeque;
use std::io::{self, Read};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use super::formats::LiveForm;
use crate::error::{Error, Result};
use crate::media::aac;
use crate::media::fmp4::{self, SoundFrames, SoundInfo};
use crate::media::h264::AvcConfig;
use crate::media::ts::{self, Pcr};
use crate::net::serve::Body;
use crate::types::{VideoInfo, VideoProgress, VIDEO_CLOCK_RATE};
use crate::util::time::{rescale, ticks_to_duration};

/// The sample rate of the sound.
pub const SAMPLE_RATE: u32 = 48_000;
/// How long a frame of sound is.
pub const SOUND_FRAME: u64 = aac::FRAME as u64 * TICKS / SAMPLE_RATE as u64;
const TICKS: u64 = VIDEO_CLOCK_RATE as u64;

/// When the first picture of a client is shown.
const START: u64 = TICKS;
/// How far the transport stream's clock is behind the pictures. Sound and
/// picture may come so much apart; it does not add to the delay.
const LEAD: u64 = TICKS * 3 / 10;
/// How long a stream may be silent before its clock is sent again.
const TICK: Duration = Duration::from_millis(50);
/// How far a client is behind until the renderer plays. Then it gets the rest at
/// once, and has that much more in its memory. Some begin with what they have just
/// got, and stop for many seconds when their output wants more than that.
pub const HEAD: Duration = Duration::from_millis(400);
/// One that does not say that it plays gets the rest after this time.
const HEAD_UNTIL: Duration = Duration::from_secs(3);
/// How long a client waits for a new keyframe before it gets the last one.
const FRESH: Duration = Duration::from_millis(600);
/// How old that one may be.
const KEPT: Duration = Duration::from_secs(2);
/// What waits this long for the network arrives in time all the same: every
/// renderer has more than that in its memory.
const HARMLESS: Duration = Duration::from_millis(200);
/// How long something waits when the network does not work, and when it hangs
/// for so long that a renderer may notice.
pub const STUCK: Duration = Duration::from_secs(1);
pub const HUNG: Duration = Duration::from_millis(400);
/// Between two looks at whether what waits becomes more.
const MOMENT: Duration = Duration::from_millis(400);
/// A connection that takes nothing for so long is one that the renderer forgot
/// to close, if it reads another one.
const FORGOTTEN: Duration = Duration::from_secs(5);
/// How long a renderer may take to stop for want of data.
const AFTERMATH: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Picture { keyframe: bool },
    Sound,
}

/// A picture, or a frame of AAC with its ADTS header.
struct Unit {
    kind: Kind,
    /// When it was captured, or is due.
    pts: u64,
    captured: Instant,
    /// When it got here, or when it is due if that is later.
    at: Instant,
    data: Arc<[u8]>,
}

impl Unit {
    fn is_keyframe(&self) -> bool {
        self.kind == Kind::Picture { keyframe: true }
    }

    /// When a client can have it that is so much behind.
    fn due(&self, held: Duration) -> Instant {
        self.at.max(self.captured + held)
    }
}

/// What is left out of a client's stream.
#[derive(Debug, Clone, Copy)]
struct Gap {
    /// The first picture that is missing.
    from: Option<u64>,
    /// It ends with the first keyframe after this.
    until: u64,
}

fn ticks(time: Duration) -> u64 {
    rescale(time.as_micros() as u64, 1_000_000, VIDEO_CLOCK_RATE)
}

struct Client {
    id: u64,
    /// The number of the offer that it came for.
    offer: u64,
    /// It gets the sound, too.
    sound: bool,
    opened: Instant,
    /// How long after its time it gets something, and since when that is so.
    held: Duration,
    since: Instant,
    /// When it last asked for more, and when it last got something.
    asked: Instant,
    got: Instant,
    queue: VecDeque<Arc<Unit>>,
    /// Since when the unit that is being written waits.
    writing: Option<(Instant, Kind)>,
    /// How much earlier than captured its pictures are shown; `None` before
    /// the first one.
    shift: Option<u64>,
    gap: Option<Gap>,
    /// Where its next frame of sound may begin.
    next_sound: u64,
}

impl Client {
    /// When it shows or plays `unit`; `None` if it does not get it.
    fn place(&mut self, unit: &Unit) -> Option<u64> {
        if let Kind::Picture { keyframe } = unit.kind {
            match (self.shift, &mut self.gap) {
                (None, _) if keyframe => self.shift = Some(unit.pts.saturating_sub(START)),
                (None, _) => return None,
                (Some(_), None) => {}
                (Some(shift), Some(gap)) => {
                    let from = *gap.from.get_or_insert(unit.pts);
                    if !keyframe || unit.pts < gap.until {
                        return None;
                    }
                    self.shift = Some(shift + (unit.pts - from));
                    self.gap = None;
                }
            }
            return Some(unit.pts - self.shift?);
        }
        if !self.sound {
            return None;
        }
        let missing = self.gap.and_then(|gap| gap.from);
        let pts = unit.pts.checked_sub(self.shift?)?;
        if pts < self.next_sound || missing.is_some_and(|from| unit.pts >= from) {
            return None;
        }
        self.next_sound = pts + SOUND_FRAME / 2;
        Some(pts)
    }

    /// Leaves out what waits for more than `patience`, and what follows up to
    /// the last keyframe. Returns the number of pictures.
    fn drop_late(&mut self, now: Instant, patience: Duration) -> u64 {
        let late = |u: &Arc<Unit>| now.saturating_duration_since(self.due(u)) > patience;
        if !self.queue.front().is_some_and(late) {
            return 0;
        }
        let keyframe = Kind::Picture { keyframe: true };
        let last = self.queue.iter().rposition(|u| u.kind == keyframe);
        let count = last.filter(|n| *n > 0).unwrap_or(self.queue.len());
        let mut dropped = 0;
        for unit in self.queue.drain(..count) {
            if unit.kind == Kind::Sound {
                continue;
            }
            dropped += 1;
            let gap = self.gap.get_or_insert(Gap {
                from: None,
                until: 0,
            });
            gap.from.get_or_insert(unit.pts);
        }
        dropped
    }

    /// From when on it can have `unit`.
    fn due(&self, unit: &Unit) -> Instant {
        unit.due(self.held).max(self.since)
    }

    /// From now on it gets everything at once.
    fn release(&mut self, now: Instant) {
        if !self.held.is_zero() {
            (self.held, self.since) = (Duration::ZERO, now);
        }
    }

    /// How long the oldest thing waits that it has not got yet.
    fn waits(&self, now: Instant) -> Duration {
        let queued = || self.queue.front().map(|u| self.due(u));
        let since = self.writing.map(|(at, _)| at).or_else(queued);
        since.map_or(Duration::ZERO, |at| now.saturating_duration_since(at))
    }
}

struct State {
    /// The number of the newest offer.
    offer: u64,
    next_id: u64,
    /// In the order in which they came.
    clients: Vec<Client>,
    /// Everything since the last keyframe that is old enough to begin with.
    latest: VecDeque<Arc<Unit>>,
    /// The newest picture, and when it is due.
    newest: Option<(u64, Instant)>,
    patience: Duration,
    paused: bool,
    closed: bool,
    /// The longest that something had to wait lately, and when that was.
    waited: (Duration, Instant),
    /// How long something waited a moment ago, when that was, and whether it
    /// was more than the moment before.
    trend: (Duration, Instant, bool),
    progress: VideoProgress,
}

impl State {
    /// The client that plays: the last one that got something, of those that
    /// still read when the others do.
    fn player(&self) -> Option<&Client> {
        let mut started = self.clients.iter().filter(|c| c.shift.is_some());
        let last = started.clone().map(|c| c.asked).max()?;
        started.rfind(|c| last - c.asked <= STUCK)
    }

    /// Whether it is a film, which comes ahead of its time.
    fn is_ahead(&self) -> bool {
        self.newest
            .is_some_and(|(_, at)| at > Instant::now() + FRESH)
    }

    /// What a client that came at `opened` begins with, of [`latest`](State::latest):
    /// with a film, what is due.
    fn first(&self, opened: Instant, now: Instant) -> Option<usize> {
        let is_due = |u: &Arc<Unit>| u.is_keyframe() && u.at <= now + HARMLESS;
        let is_new = |u: &Arc<Unit>| is_due(u) && u.at + HEAD >= opened;
        let last = self.latest.iter().rposition(is_due);
        if self.is_ahead() {
            return last;
        }
        let new = self.latest.iter().position(is_new);
        new.or(last.filter(|_| now - opened > FRESH))
    }

    /// Whether there is a picture that `client` begins with, or began with.
    fn begins(&self, client: &Client) -> bool {
        client.shift.is_some() || self.first(client.opened, Instant::now()).is_some()
    }

    /// Forgets who takes nothing while the client that plays does.
    fn clean(&mut self, now: Instant) {
        let idle = |c: &Client| now.saturating_duration_since(c.asked);
        if let Some(player) = self.player().filter(|c| idle(c) <= STUCK) {
            let id = player.id;
            self.clients.retain(|c| c.id == id || idle(c) < FORGOTTEN);
        }
    }

    /// How long the oldest thing waits that the renderer has not got yet. One
    /// that is paused does not read, and nobody misses anything.
    fn waits(&self, now: Instant) -> Duration {
        match self.player() {
            Some(player) if !self.paused => player.waits(now),
            _ => Duration::ZERO,
        }
    }

    fn note_wait(&mut self, time: Duration) {
        let (longest, at) = self.waited;
        if !self.paused && (time >= longest || at.elapsed() > AFTERMATH) {
            self.waited = (time, Instant::now());
        }
    }

    /// The client `id` has written what it took last.
    fn written(&mut self, id: u64, bytes: usize) {
        let plays = self.player().is_some_and(|c| c.id == id);
        let Some(client) = self.clients.iter_mut().find(|c| c.id == id) else {
            return;
        };
        client.asked = Instant::now();
        if client.writing.is_some() {
            client.got = client.asked;
        }
        let Some((at, kind)) = client.writing.take().filter(|_| plays) else {
            return;
        };
        self.note_wait(at.elapsed());
        if kind != Kind::Sound {
            self.progress.sent += 1;
            self.progress.bytes_sent += bytes as u64;
        }
    }
}

/// What a client gets next.
enum Next {
    Unit(Arc<Unit>, u64),
    /// Nothing yet.
    Wait,
    End,
}

/// Everything that is offered of one screen.
pub struct Stream {
    state: Mutex<State>,
    news: Condvar,
}

impl Stream {
    pub fn new() -> Stream {
        Stream {
            state: Mutex::new(State {
                offer: 0,
                next_id: 0,
                clients: Vec::new(),
                latest: VecDeque::new(),
                newest: None,
                patience: STUCK,
                paused: false,
                closed: false,
                waited: (Duration::ZERO, Instant::now()),
                trend: (Duration::ZERO, Instant::now(), false),
                progress: VideoProgress::default(),
            }),
            news: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Hands over a picture or some sound that is due at `at`. Returns whether it
    /// can be of use: no picture decodes before the first keyframe.
    pub fn push(&self, at: Instant, kind: Kind, pts: u64, data: Arc<[u8]>) -> bool {
        let now = Instant::now();
        let captured = at;
        let at = at.max(now);
        let mut st = self.lock();
        let st = &mut *st;
        let unit = Arc::new(Unit {
            kind,
            pts,
            captured,
            at,
            data,
        });
        if let Kind::Picture { keyframe } = kind {
            if !keyframe && st.newest.is_none() {
                return false;
            }
            st.newest = Some((pts, at));
        }
        if !st.latest.is_empty() || unit.is_keyframe() {
            st.latest.push_back(unit.clone());
        }
        let age = |u: &Arc<Unit>| now.saturating_duration_since(u.at);
        let is_enough = |u: &Arc<Unit>| u.is_keyframe() && age(u) >= HEAD;
        if let Some(last) = st.latest.iter().rposition(is_enough) {
            st.latest.drain(..last);
        }
        if st.latest.front().is_some_and(|u| age(u) > KEPT) {
            let next = st.latest.iter().skip(1).position(|u| u.is_keyframe());
            let old = next.map_or(st.latest.len(), |n| n + 1);
            st.latest.drain(..old);
        }
        st.clean(now);
        let player = st.player().map(|c| c.id);
        let mut dropped = 0;
        for client in st.clients.iter_mut().filter(|c| c.shift.is_some()) {
            client.queue.push_back(unit.clone());
            let count = client.drop_late(now, st.patience);
            if Some(client.id) == player {
                dropped = count;
            }
        }
        if dropped > 0 && !st.paused {
            debug!("dlna: left out {dropped} pictures that waited too long");
            st.progress.dropped += dropped;
            st.note_wait(st.patience);
        }
        let waits = st.waits(now);
        let (before, at, _) = st.trend;
        if now - at > MOMENT {
            st.trend = (waits, now, waits > before);
        }
        self.news.notify_all();
        true
    }

    /// Offers the stream in this form. Who comes for it ends all connections
    /// of the offers before.
    pub fn offer(
        self: &Arc<Stream>,
        form: LiveForm,
        video: &VideoInfo,
        fetched: Arc<AtomicU64>,
    ) -> Result<Live> {
        let mut st = self.lock();
        st.offer += 1;
        Ok(Live {
            stream: self.clone(),
            offer: st.offer,
            form,
            video: video.clone(),
            config: AvcConfig::parse(&video.avcc)?,
            fetched,
        })
    }

    /// Whether some client gets no picture until the next keyframe.
    pub fn wants_keyframe(&self) -> bool {
        let st = self.lock();
        let newest = st.newest.map_or(0, |(pts, _)| pts);
        let gap = st.player().and_then(|c| c.gap);
        gap.is_some_and(|gap| gap.until <= newest) || !st.clients.iter().all(|c| st.begins(c))
    }

    /// Whether some client gets what comes now.
    pub fn is_heard(&self) -> bool {
        let st = self.lock();
        st.clients.iter().any(|c| st.begins(c))
    }

    /// How much the renderer got, from its first picture to the newest one that
    /// is due: what its clock would show without a delay. `None` if it is not
    /// connected.
    pub fn length(&self) -> Option<Duration> {
        let st = self.lock();
        let player = st.player()?;
        let (newest, at) = st.newest?;
        let early = at.saturating_duration_since(Instant::now());
        let due = newest.saturating_sub(ticks(early));
        let newest = player.gap.and_then(|gap| gap.from).unwrap_or(due).min(due);
        let length = newest.saturating_sub(player.shift? + START);
        Some(ticks_to_duration(length, VIDEO_CLOCK_RATE))
    }

    /// Whether it is a film, which comes ahead of its time.
    pub fn is_ahead(&self) -> bool {
        self.lock().is_ahead()
    }

    /// Whether the renderer has got nothing for a while, and has to play what is in
    /// its memory: the film is over, or the network does not work.
    pub fn rests(&self) -> bool {
        let st = self.lock();
        st.player().is_some_and(|c| c.got.elapsed() > STUCK)
    }

    /// How long there has been something for the renderer that it does not get.
    pub fn waits(&self) -> Duration {
        self.lock().waits(Instant::now())
    }

    /// Whether it does not get what there is for it.
    pub fn is_stuck(&self) -> bool {
        self.waits() > STUCK
    }

    /// The longest that something had to wait for the renderer lately: what it
    /// does now may be because of that.
    pub fn longest_wait(&self) -> Duration {
        let st = self.lock();
        let (longest, at) = st.waited;
        let now = Instant::now();
        let waits = st.waits(now);
        match now - at < AFTERMATH {
            true => longest.max(waits),
            false => waits,
        }
    }

    /// Has the renderer play `time` less, which it then is less behind if it
    /// had that much in its memory.
    pub fn trim(&self, time: Duration) {
        let mut st = self.lock();
        let until = st.newest.map_or(0, |(pts, _)| pts) + ticks(time);
        let player = st.player().map(|c| c.id);
        if let Some(player) = st.clients.iter_mut().find(|c| Some(c.id) == player) {
            player.gap.get_or_insert(Gap { from: None, until });
        }
    }

    /// The renderer plays: it gets what was held back from it.
    pub fn release(&self) {
        let mut st = self.lock();
        let now = Instant::now();
        st.clients.iter_mut().for_each(|c| c.release(now));
        self.news.notify_all();
    }

    /// How long pictures may wait for the network: as long as the renderer has
    /// others to show.
    pub fn set_patience(&self, patience: Duration) {
        self.lock().patience = patience.clamp(STUCK, STUCK * 3);
    }

    pub fn set_paused(&self, paused: bool) {
        self.lock().paused = paused;
    }

    /// Notes that the renderer shows what was captured at `at`.
    pub fn set_shown(&self, at: Option<Instant>) {
        self.lock().progress.shown = at;
    }

    pub fn progress(&self) -> VideoProgress {
        let st = self.lock();
        // What the network makes up for by itself is no reason to send less.
        let waits = match st.trend {
            (_, _, true) => st.waits(Instant::now()),
            _ => Duration::ZERO,
        };
        VideoProgress {
            backlog: waits.saturating_sub(HARMLESS),
            ..st.progress
        }
    }

    /// Ends every connection.
    pub fn close(&self) {
        self.lock().closed = true;
        self.news.notify_all();
    }

    /// Waits for what client `id` gets after what it took before, of which it
    /// has written so many `bytes`.
    fn next(&self, id: u64, bytes: usize) -> Next {
        let mut st = self.lock();
        st.written(id, bytes);
        let until = Instant::now() + TICK;
        loop {
            if st.closed {
                return Next::End;
            }
            let now = Instant::now();
            let ahead = st.is_ahead();
            let Some(client) = st.clients.iter().find(|c| c.id == id) else {
                return Next::End;
            };
            let first = client.shift.is_none();
            let from = match first {
                true => st.first(client.opened, now),
                false => None,
            };
            let State {
                clients,
                latest,
                offer,
                ..
            } = &mut *st;
            let Some(client) = clients.iter_mut().find(|c| c.id == id) else {
                return Next::End;
            };
            if let Some(from) = from {
                client.queue = latest.range(from..).cloned().collect();
                client.since = now;
            }
            if ahead || client.opened.elapsed() > HEAD_UNTIL {
                client.release(now);
            }
            let mut wait = until.saturating_duration_since(now);
            while let Some(unit) = client.queue.pop_front() {
                let early = unit.due(client.held).saturating_duration_since(now);
                if !client.held.is_zero() && !early.is_zero() {
                    client.queue.push_front(unit);
                    wait = wait.min(early);
                    break;
                }
                let Some(pts) = client.place(&unit) else {
                    continue;
                };
                client.writing = Some((client.due(&unit), unit.kind));
                if first {
                    clients.retain(|c| c.offer == *offer);
                }
                return Next::Unit(unit, pts);
            }
            if now >= until {
                return Next::Wait;
            }
            let news = self.news.wait_timeout(st, wait);
            st = news.unwrap_or_else(|e| e.into_inner()).0;
        }
    }
}

/// One offer of a stream.
pub struct Live {
    stream: Arc<Stream>,
    offer: u64,
    form: LiveForm,
    video: VideoInfo,
    config: AvcConfig,
    /// How many bytes of it were taken.
    fetched: Arc<AtomicU64>,
}

impl Body for Live {
    fn size(&self) -> Option<u64> {
        None
    }

    fn open(&self, _from: u64) -> Result<Box<dyn Read + Send>> {
        let (sound, fps) = (self.form.sound.is_some(), self.video.fps);
        let muxer = match self.form.mp4 {
            true => Muxer::Mp4 {
                count: 0,
                frame: TICKS * u64::from(fps.den) / u64::from(fps.num.max(1)),
                muxer: fmp4::Muxer::new(
                    Some(self.video.clone()),
                    sound.then(|| SoundInfo {
                        sample_rate: SAMPLE_RATE,
                        channels: 2,
                        // AAC-LC, 48 kHz, stereo.
                        config: vec![0x11, 0x90],
                    }),
                    0,
                ),
            },
            false => {
                let sound = sound.then_some(ts::Sound::Aac);
                Muxer::Ts {
                    muxer: ts::Muxer::new(self.config.clone(), sound, Pcr::WithVideo),
                    clock: None,
                }
            }
        };
        let mut st = self.stream.lock();
        if self.offer != st.offer {
            return Err(Error::closed("the stream was offered anew"));
        }
        st.next_id += 1;
        let id = st.next_id;
        st.clients.push(Client {
            id,
            offer: self.offer,
            sound,
            opened: Instant::now(),
            held: HEAD,
            since: Instant::now(),
            asked: Instant::now(),
            got: Instant::now(),
            queue: VecDeque::new(),
            writing: None,
            shift: None,
            gap: None,
            next_sound: START,
        });
        Ok(Box::new(Reader {
            stream: self.stream.clone(),
            id,
            muxer,
            fetched: self.fetched.clone(),
            data: Vec::new(),
            read: 0,
        }))
    }
}

/// One connection.
struct Reader {
    stream: Arc<Stream>,
    id: u64,
    muxer: Muxer,
    fetched: Arc<AtomicU64>,
    /// What was muxed last, and how much of it was read.
    data: Vec<u8>,
    read: usize,
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.stream.lock().clients.retain(|c| c.id != self.id);
    }
}

impl Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.read == self.data.len() {
            let next = self.stream.next(self.id, self.data.len());
            self.data.clear();
            self.read = 0;
            match next {
                Next::Unit(unit, pts) => self.muxer.write(&unit, pts, &mut self.data),
                Next::Wait => self.muxer.tick(&mut self.data),
                Next::End => return Ok(0),
            }
        }
        let n = (self.data.len() - self.read).min(buf.len());
        buf[..n].copy_from_slice(&self.data[self.read..self.read + n]);
        self.read += n;
        self.fetched.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

enum Muxer {
    Ts {
        muxer: ts::Muxer,
        /// Its clock, and when it was that late.
        clock: Option<(u64, Instant)>,
    },
    Mp4 {
        muxer: fmp4::Muxer,
        /// Fragments so far.
        count: u32,
        /// How long a picture is shown.
        frame: u64,
    },
}

impl Muxer {
    /// Appends `unit`, which plays at `pts`.
    fn write(&mut self, unit: &Unit, pts: u64, out: &mut Vec<u8>) {
        match self {
            Muxer::Ts { muxer, clock } => {
                let now = pts.saturating_sub(LEAD);
                *clock = Some((now, Instant::now()));
                let result = match unit.kind {
                    Kind::Picture { .. } => muxer.video(&unit.data, pts, now, out),
                    Kind::Sound => {
                        muxer.audio(&unit.data, pts, now, out);
                        Ok(())
                    }
                };
                if let Err(e) = result {
                    debug!("dlna: a picture that makes no sense: {e}");
                }
            }
            Muxer::Mp4 {
                muxer,
                count,
                frame,
            } => {
                if *count == 0 {
                    out.extend(muxer.init());
                }
                *count += 1;
                let pts = pts - START;
                match unit.kind {
                    Kind::Picture { keyframe } => {
                        let pictures = fmp4::Pictures {
                            frames: &[fmp4::Picture {
                                pts,
                                keyframe,
                                data: &unit.data,
                            }],
                            end: pts + *frame,
                        };
                        out.extend(muxer.fragment(*count, Some(pictures), None));
                    }
                    Kind::Sound => {
                        let sound = SoundFrames {
                            pts: rescale(pts, VIDEO_CLOCK_RATE, SAMPLE_RATE),
                            frames: &[&unit.data[aac::ADTS_HEADER..]],
                        };
                        out.extend(muxer.fragment(*count, None, Some(sound)));
                    }
                }
            }
        }
    }

    /// Nothing has come for a while: the clock goes on.
    fn tick(&mut self, out: &mut Vec<u8>) {
        if let Muxer::Ts {
            muxer,
            clock: Some((clock, at)),
        } = self
        {
            let since = rescale(at.elapsed().as_millis() as u64, 1000, VIDEO_CLOCK_RATE);
            muxer.tick(*clock + since, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::formats::{live_forms, Formats};
    use super::*;
    use crate::session::contract::video;

    const FRAME: u64 = TICKS / 30;

    /// Hands over picture `n`, every tenth of them a keyframe, and the sound
    /// that begins with it.
    fn push(stream: &Stream, n: u64) {
        push_at(stream, n, Instant::now());
    }

    fn push_at(stream: &Stream, n: u64, at: Instant) {
        let keyframe = n.is_multiple_of(10);
        let picture = [0, 0, 0, 2, if keyframe { 0x65 } else { 0x41 }, 0x88];
        let pts = 10 * TICKS + n * FRAME;
        stream.push(at, Kind::Picture { keyframe }, pts, picture.into());
        stream.push(at, Kind::Sound, pts, [0xff; 20].into());
    }

    fn forms(sound: bool) -> Vec<LiveForm> {
        live_forms(&Formats::default(), sound, false)
    }

    fn open(stream: &Arc<Stream>, sound: bool) -> Box<dyn Read + Send> {
        let form = forms(sound)[0];
        let offer = stream.offer(form, &video(), Arc::default()).unwrap();
        offer.open(0).unwrap()
    }

    /// What can be read at once: how many frames after the first picture each
    /// picture and each sound is.
    fn read(reader: &mut dyn Read) -> (Vec<u64>, Vec<u64>) {
        let mut times = (Vec::new(), Vec::new());
        let mut buf = vec![0; 1 << 16];
        loop {
            let before = Instant::now();
            let n = reader.read(&mut buf).unwrap();
            if n == 0 || before.elapsed() >= TICK {
                return times;
            }
            for packet in buf[..n].chunks(ts::PACKET) {
                let times = match (packet[1], packet[2]) {
                    (0x50, 0x11) => &mut times.0,
                    (0x51, 0x00) => &mut times.1,
                    _ => continue,
                };
                let pes = match packet[3] >> 4 {
                    1 => &packet[4..],
                    _ => &packet[5 + usize::from(packet[4])..],
                };
                // The lower 30 bits.
                let pts = u64::from(pes[10]) << 22
                    | u64::from(pes[11] >> 1) << 15
                    | u64::from(pes[12]) << 7
                    | u64::from(pes[13] >> 1);
                times.push((pts - START) / FRAME);
            }
        }
    }

    #[test]
    fn begins_with_a_new_picture() {
        let stream = Arc::new(Stream::new());
        assert!(!stream.wants_keyframe());
        push(&stream, 0);
        std::thread::sleep(HEAD + TICK);
        let mut first = open(&stream, true);
        assert!(stream.wants_keyframe());
        assert_eq!((stream.length(), stream.is_heard()), (None, false));
        push(&stream, 1);
        (10..15).for_each(|n| push(&stream, n));
        assert!(!stream.wants_keyframe() && stream.is_heard());
        stream.release();
        let five = Vec::from_iter(0..5);
        assert_eq!(read(&mut *first), (five.clone(), five.clone()));
        let length = stream.length().unwrap().as_millis();
        assert_eq!(length, 4 * 1000 / 30);

        // The first connection was only a look.
        let mut second = open(&stream, false);
        stream.release();
        assert_eq!(read(&mut *second), (five, vec![]));
        assert_eq!(read(&mut *first), (vec![], vec![]));
        assert_eq!(first.read(&mut [0; 9]).unwrap(), 0);
        stream.close();
        assert_eq!(second.read(&mut [0; 9]).unwrap(), 0);
    }

    /// It is behind by as much as it has to play once the renderer does.
    #[test]
    fn holds_something_back_until_the_renderer_plays() {
        let stream = Arc::new(Stream::new());
        let begun = Instant::now();
        (0..3).for_each(|n| push(&stream, n));
        let mut reader = open(&stream, true);
        reader.read_exact(&mut [0; ts::PACKET]).unwrap();
        assert!(begun.elapsed() >= HEAD);
        (3..6).for_each(|n| push(&stream, n));
        assert_eq!(read(&mut *reader).0, [0, 1, 2]);
        assert_eq!(stream.length().unwrap().as_millis(), 5 * 1000 / 30);
        // That is no trouble with the network.
        assert_eq!(stream.waits(), Duration::ZERO);
        stream.release();
        assert_eq!(read(&mut *reader).0, [3, 4, 5]);
        assert!(stream.longest_wait() < HUNG);
        // From now on it gets everything at once.
        push(&stream, 6);
        assert_eq!(read(&mut *reader).0, [6]);

        // One that does not say that it plays.
        let mut silent = open(&stream, true);
        (10..12).for_each(|n| push(&stream, n));
        std::thread::sleep(HEAD_UNTIL);
        assert_eq!(read(&mut *silent).0, [0, 1]);
        push(&stream, 12);
        assert_eq!(read(&mut *silent).0, [2]);
    }

    /// The screen may stand still.
    #[test]
    fn begins_with_the_last_picture_if_there_is_no_new_one() {
        let stream = Arc::new(Stream::new());
        (0..3).for_each(|n| push(&stream, n));
        let mut reader = open(&stream, true);
        std::thread::sleep(FRESH);
        assert_eq!(read(&mut *reader).0, [0, 1, 2]);
    }

    /// A film comes ahead of its time. A client gets all of it that there is, but
    /// is no further behind, or ahead.
    #[test]
    fn begins_a_film_with_what_is_due() {
        let stream = Arc::new(Stream::new());
        // Picture 22 is due now.
        let due = Instant::now();
        let time = |n: u64| Duration::from_secs(1) * n as u32 / 30;
        for n in 0..100 {
            push_at(&stream, n, due + time(n) - time(22));
        }
        let mut reader = open(&stream, true);
        let expected = Vec::from_iter(0..80);
        assert_eq!(read(&mut *reader), (expected.clone(), expected));
        let length = stream.length().unwrap();
        let passed = time(2) + due.elapsed();
        assert!(length.abs_diff(passed) < Duration::from_millis(100));

        // It has enough for now, and takes no more.
        push_at(&stream, 100, due + time(78));
        std::thread::sleep(STUCK + HUNG);
        push_at(&stream, 101, due + time(79));
        assert!(!stream.is_stuck());
        assert_eq!(stream.progress().dropped, 0);
        assert_eq!(read(&mut *reader).0, [80, 81]);
    }

    #[test]
    fn time_closes_over_what_is_left_out() {
        let stream = Arc::new(Stream::new());
        let mut reader = open(&stream, true);
        stream.release();
        (0..3).for_each(|n| push(&stream, n));
        assert_eq!(read(&mut *reader).0, [0, 1, 2]);
        // The network hangs.
        push(&stream, 3);
        std::thread::sleep(STUCK + HUNG);
        assert!(stream.is_stuck());
        push(&stream, 4);
        assert_eq!(stream.progress().dropped, 2);
        assert!(stream.wants_keyframe());
        (5..12).for_each(|n| push(&stream, n));
        assert!(stream.longest_wait() >= STUCK);
        assert_eq!(read(&mut *reader), (vec![3, 4], vec![3, 4]));
        assert!(!stream.is_stuck());

        // On purpose: 0.5 s from now on, up to a keyframe.
        stream.trim(Duration::from_millis(500));
        (12..32).for_each(|n| push(&stream, n));
        let after = vec![5, 6];
        assert_eq!(read(&mut *reader), (after.clone(), after));
        let length = stream.length().unwrap().as_millis();
        assert_eq!(length, 6 * 1000 / 30);
    }

    /// Renderers do not close every connection that they only looked at. It is
    /// the one that is read that counts, first or last.
    #[test]
    fn a_forgotten_connection_does_not_matter() {
        let check = |first: bool| {
            let stream = Arc::new(Stream::new());
            let offer = stream.offer(forms(true)[0], &video(), Arc::default());
            let offer = offer.unwrap();
            let (mut a, mut b) = (offer.open(0).unwrap(), offer.open(0).unwrap());
            stream.release();
            (0..3).for_each(|n| push(&stream, n));
            assert_eq!(read(&mut *a).0, [0, 1, 2]);
            assert_eq!(read(&mut *b).0, [0, 1, 2]);
            let (mut played, mut forgotten) = if first { (a, b) } else { (b, a) };
            push(&stream, 3);
            // It takes something once more, and then nothing.
            forgotten.read_exact(&mut [0; 9]).unwrap();
            let mut buf = vec![0; 1 << 16];
            let mut wanted = 0;
            for n in 4..80 {
                std::thread::sleep(Duration::from_millis(80));
                // The picture and the sound.
                for _ in 0..2 {
                    assert!(played.read(&mut buf).unwrap() > 0);
                }
                push(&stream, n);
                wanted += u32::from(stream.wants_keyframe());
                let length = stream.length().unwrap().as_millis() as u64;
                // Until it is clear.
                assert!(n < 20 || length == n * 1000 / 30, "{length} at {n}");
            }
            assert_eq!(wanted, 0);
            assert_eq!(stream.progress().dropped, 0);
            assert!(stream.longest_wait() < STUCK);
            // Its connection ends.
            let mut rest = Vec::new();
            forgotten.read_to_end(&mut rest).unwrap();
        };
        std::thread::scope(|scope| {
            scope.spawn(|| check(true));
            scope.spawn(|| check(false));
        });
    }

    #[test]
    fn only_the_newest_offer_can_be_fetched() {
        let stream = Arc::new(Stream::new());
        let form = forms(true)[0];
        let offer = || stream.offer(form, &video(), Arc::default()).unwrap();
        let (old, new) = (offer(), offer());
        assert!(old.open(0).is_err());
        assert!(new.open(0).is_ok());
    }

    #[test]
    fn fragmented_mp4() {
        let stream = Arc::new(Stream::new());
        let form = *forms(true).last().unwrap();
        assert!(form.mp4);
        let offer = stream.offer(form, &video(), Arc::default()).unwrap();
        let mut reader = offer.open(0).unwrap();
        push(&stream, 0);
        let mut data = vec![0; 1 << 16];
        let mut boxes = Vec::new();
        for _ in 0..2 {
            let n = reader.read(&mut data).unwrap();
            let mut rest = &data[..n];
            while let Some((size, after)) = rest.split_first_chunk() {
                boxes.push(String::from_utf8_lossy(&after[..4]).into_owned());
                rest = &rest[u32::from_be_bytes(*size) as usize..];
            }
        }
        let fragment = ["styp", "moof", "mdat"];
        let expected = [&["ftyp", "moov"], &fragment[..], &fragment].concat();
        assert_eq!(boxes, expected);
    }
}
