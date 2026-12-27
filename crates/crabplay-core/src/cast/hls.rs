//! A file as HLS, converted while the receiver plays it.
//!
//! The playlist is complete from the start, so that the receiver knows how
//! long the file is and can jump. The segments are only made when it asks for
//! them, or is about to: ffmpeg runs from where the receiver plays, and starts
//! again where it jumps to. It writes frames; the segments are put together
//! here, because ffmpeg's own would not fit to those of the run before.
//!
//! A segment begins with a keyframe, at the first one from its planned start
//! on. When the video is encoded, they are placed that way; else the plan is
//! made of the keyframes that are there.
//!
//! Sources: RFC 8216 (HLS);
//! <https://developers.google.com/cast/docs/media/streaming_protocols>.

use std::collections::BTreeMap;
use std::fmt::Write;
use std::io::{Cursor, Read};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use crate::error::{Error, Result};
use crate::media::aac;
use crate::media::fmp4::{Muxer, Picture, Pictures, SoundFrames, SoundInfo};
use crate::media::item::Contents;
use crate::media::mkv::{Demuxer, Frame, Track, TrackType};
use crate::media::remux::{Container, Converter, Recipe};
use crate::net::http::Headers;
use crate::net::serve::{Body, MediaServer, Resource};
use crate::types::{VideoCodec, VideoInfo, VIDEO_CLOCK_RATE};
use crate::util::ratio::Ratio;
use crate::util::stop::Stop;

/// The type of a playlist.
pub const PLAYLIST: &str = "application/x-mpegurl";

/// How long a segment of encoded video is: from one keyframe to the next. The
/// receiver shows nothing until all of the first one is there.
const SEGMENT: Duration = Duration::from_secs(2);
/// The shortest one of video that is taken as it is, which is there at once.
const MIN_COPIED: Duration = Duration::from_secs(4);
/// Longer ones take too long to begin with: the video is encoded instead.
const MAX_COPIED: Duration = Duration::from_secs(30);
/// No film is longer. What says so is broken, and would need no end of
/// segments.
const MAX_LENGTH: Duration = Duration::from_secs(48 * 3600);
/// How far before its planned start a keyframe may be: the times are rounded.
const TOLERANCE: Duration = Duration::from_millis(50);
/// A track is over when it is this far behind the other: ffmpeg writes their
/// frames in order, as long as there are no ten seconds between the two.
const INTERLEAVED: Duration = Duration::from_secs(12);

/// How far ahead of what the receiver asks for segments are made, and how long
/// they are kept in case it asks again.
const AHEAD: Duration = Duration::from_secs(20);
const BEHIND: Duration = Duration::from_secs(10);
/// None is made ahead while there is this much.
const ENOUGH: usize = 64 << 20;
/// To go further than this, ffmpeg starts again there: that is quicker than
/// converting what is in between.
const JUMP: Duration = Duration::from_secs(6);
/// The most that a segment may have.
const MAX_SEGMENT_SIZE: usize = 225 << 20;

/// Samples in an AAC frame.
const SOUND_FRAME: u64 = aac::FRAME as u64;

/// A file under conversion. Dropping it ends that, and what was made is gone,
/// though the server may still offer it.
pub struct Hls(Arc<Shared>);

struct Shared {
    converter: Converter,
    copy_video: bool,
    /// See [`Muxer::new`].
    reordered: u32,
    /// When each segment begins, and the end of the last.
    times: Vec<Duration>,
    state: Mutex<State>,
    /// Signalled when `state` changes.
    changed: Condvar,
}

#[derive(Default)]
struct State {
    /// What comes before every segment.
    init: Option<Arc<[u8]>>,
    segments: BTreeMap<usize, Arc<[u8]>>,
    /// The last one that the receiver asked for since ffmpeg runs.
    wanted: usize,
    /// The number of the last run of ffmpeg. Another number, or none, ends it.
    run: u64,
    /// The segment that it makes next, until it ends.
    next: Option<usize>,
    /// Why it ended early.
    failed: Option<Error>,
    closed: bool,
}

impl Hls {
    /// Plans the segments of a file with these `contents`, unless `stop` is
    /// requested.
    pub fn new(
        converter: &Converter,
        contents: &Contents,
        copy_video: bool,
        stop: &Stop,
    ) -> Result<Hls> {
        let length = contents.duration;
        let length = length.filter(|d| !d.is_zero() && *d <= MAX_LENGTH);
        let length =
            length.ok_or_else(|| Error::unsupported("the file does not say how long it is"))?;
        let (times, reordered) = if copy_video {
            let keyframes = converter.keyframes(length, stop)?;
            (plan(&keyframes.times, length)?, keyframes.reordered)
        } else {
            (grid(length), 0)
        };
        Ok(Hls(Arc::new(Shared {
            converter: converter.clone(),
            copy_video,
            reordered,
            times,
            state: Mutex::default(),
            changed: Condvar::new(),
        })))
    }

    /// Puts the file on `server`, and returns the URL of its playlist. The
    /// receiver is going to begin at `at`.
    pub fn serve(&self, server: &MediaServer, at: Duration) -> Result<String> {
        let shared = &self.0;
        let first = shared.times.partition_point(|t| *t <= at);
        let first = first.clamp(1, shared.count()) - 1;
        shared.start(&mut shared.lock(), first)?;

        let add = |segment, extension| {
            let body = Arc::new(Part {
                hls: shared.clone(),
                segment,
            });
            server.add(resource(body, "video/mp4"), extension)
        };
        let init = add(None, "mp4")?;
        let segments: Vec<String> = (0..shared.count())
            .map(|i| add(Some(i), "m4s"))
            .collect::<Result<_>>()?;
        let playlist = playlist(&init, &segments, &shared.times);
        let mut resource = resource(Arc::new(Text(playlist)), PLAYLIST);
        resource.headers.set("Cache-Control", "no-cache");
        server.add(resource, "m3u8")
    }
}

impl Drop for Hls {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.closed = true;
        state.init = None;
        state.segments.clear();
        self.0.changed.notify_all();
    }
}

fn resource(body: Arc<dyn Body>, mime: &str) -> Resource {
    let mut headers = Headers::new();
    headers.set("Content-Type", mime);
    Resource { body, headers }
}

/// The times for video that gets its keyframes to suit them.
fn grid(length: Duration) -> Vec<Duration> {
    let starts = (0..).map(|n| SEGMENT * n);
    // A short rest goes to the last one.
    let mut times: Vec<Duration> = starts
        .take_while(|t| *t + SEGMENT / 2 < length || t.is_zero())
        .collect();
    times.push(length);
    times
}

/// The times for video whose keyframes are there already.
fn plan(keyframes: &[Duration], length: Duration) -> Result<Vec<Duration>> {
    let mut times = vec![Duration::ZERO];
    for &t in keyframes {
        if t >= times[times.len() - 1] + MIN_COPIED && t + MIN_COPIED < length {
            times.push(t);
        }
    }
    times.push(length);
    let longest = times.windows(2).map(|t| t[1] - t[0]).max();
    match longest.is_some_and(|l| l <= MAX_COPIED) {
        true => Ok(times),
        false => Err(Error::unsupported("the video has too few keyframes")),
    }
}

fn playlist(init: &str, segments: &[String], times: &[Duration]) -> String {
    let lengths = times.windows(2).map(|t| (t[1] - t[0]).as_secs_f64());
    let longest = lengths.clone().fold(1.0, f64::max).round();
    let mut out = format!(
        "#EXTM3U\n\
         #EXT-X-VERSION:7\n\
         #EXT-X-TARGETDURATION:{longest}\n\
         #EXT-X-PLAYLIST-TYPE:VOD\n\
         #EXT-X-INDEPENDENT-SEGMENTS\n\
         #EXT-X-MAP:URI=\"{init}\"\n"
    );
    for (length, url) in lengths.zip(segments) {
        let _ = write!(out, "#EXTINF:{length:.3},\n{url}\n");
    }
    out + "#EXT-X-ENDLIST\n"
}

struct Text(String);

impl Body for Text {
    fn size(&self) -> Option<u64> {
        Some(self.0.len() as u64)
    }

    fn open(&self, from: u64) -> Result<Box<dyn Read + Send>> {
        let mut text = Cursor::new(self.0.clone());
        text.set_position(from);
        Ok(Box::new(text))
    }
}

/// A segment, or what comes before all of them.
struct Part {
    hls: Arc<Shared>,
    segment: Option<usize>,
}

impl Body for Part {
    fn size(&self) -> Option<u64> {
        None
    }

    fn open(&self, _: u64) -> Result<Box<dyn Read + Send>> {
        let data = match self.segment {
            Some(i) => self.hls.segment(i)?,
            None => self.hls.init()?,
        };
        Ok(Box::new(Cursor::new(data)))
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn count(&self) -> usize {
        self.times.len() - 1
    }

    /// Runs ffmpeg from the segment `first` on, and no longer from elsewhere.
    fn start(self: &Arc<Self>, state: &mut State, first: usize) -> Result<()> {
        if state.closed {
            return Err(Error::closed("the file plays no more"));
        }
        state.run += 1;
        state.wanted = first;
        state.next = Some(first);
        state.failed = None;
        let (shared, run) = (self.clone(), state.run);
        let spawned = std::thread::Builder::new()
            .name("hls".into())
            .spawn(move || shared.run(run, first));
        spawned
            .map(drop)
            .map_err(|e| Error::io("spawn the converter", e))
    }

    fn init(self: &Arc<Self>) -> Result<Arc<[u8]>> {
        let mut state = self.lock();
        if state.init.is_none() && state.next.is_none() {
            let wanted = state.wanted;
            self.start(&mut state, wanted)?;
        }
        self.wait(state, |s| s.init.clone())
    }

    fn segment(self: &Arc<Self>, i: usize) -> Result<Arc<[u8]>> {
        let mut state = self.lock();
        let at = self.times[i];
        let kept = at.saturating_sub(BEHIND)..=at + AHEAD;
        state.segments.retain(|&n, _| kept.contains(&self.times[n]));
        let near = |n| i <= n + 1 || at <= self.times[n] + JUMP;
        let soon = state.next.is_some_and(|n| i >= n && near(n));
        if !soon && !state.segments.contains_key(&i) {
            self.start(&mut state, i)?;
        }
        // Another request may wait for one that comes later.
        state.wanted = state.wanted.max(i);
        self.changed.notify_all();
        self.wait(state, |s| s.segments.get(&i).cloned())
    }

    /// Waits until the run under way has made something.
    fn wait(
        &self,
        mut state: MutexGuard<'_, State>,
        made: impl Fn(&State) -> Option<Arc<[u8]>>,
    ) -> Result<Arc<[u8]>> {
        let run = state.run;
        loop {
            if let Some(data) = made(&state) {
                return Ok(data);
            }
            if state.closed || state.run != run {
                return Err(Error::closed("the player went elsewhere"));
            }
            if let Some(e) = &state.failed {
                return Err(e.clone_lossy());
            }
            let changed = self.changed.wait(state);
            state = changed.unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Makes the segments from `first` on, as the run `run`.
    fn run(&self, run: u64, first: usize) {
        let result = self.make(run, first);
        let mut state = self.lock();
        if state.run == run {
            state.next = None;
            if let Err(e) = result {
                warn!("converting the file: {e}");
                state.failed = Some(e);
            }
            self.changed.notify_all();
        }
    }

    fn make(&self, run: u64, first: usize) -> Result<()> {
        let recipe = Recipe {
            container: Container::Matroska,
            copy_video: self.copy_video,
            copy_audio: false,
            from: self.times[first],
        };
        let length = self.times[self.count()];
        let frames = self.converter.frames(&recipe, length)?;
        let mut cutter = Cutter::new(
            frames,
            self.reordered,
            self.copy_video,
            self.times[first],
            length,
        )?;
        let init = cutter.muxer.init().into();
        let mut state = self.lock();
        if state.closed {
            return Ok(());
        }
        state.init.get_or_insert(init);
        drop(state);
        self.changed.notify_all();
        for i in first..self.count() {
            let segment = cutter.cut(i as u32 + 1, self.times[i + 1])?.into();
            if !self.keep(run, i, segment) {
                break;
            }
        }
        Ok(())
    }

    /// Keeps a segment once the receiver is about to ask for it. False: the
    /// run is not wanted any more.
    fn keep(&self, run: u64, i: usize, segment: Arc<[u8]>) -> bool {
        let mut state = self.lock();
        loop {
            if state.closed || state.run != run {
                return false;
            }
            let size: usize = state.segments.values().map(|s| s.len()).sum();
            let near = self.times[i] <= self.times[state.wanted] + AHEAD;
            if i <= state.wanted || (near && size < ENOUGH) {
                state.segments.insert(i, segment);
                state.next = Some(i + 1);
                self.changed.notify_all();
                return true;
            }
            let changed = self.changed.wait(state);
            state = changed.unwrap_or_else(|e| e.into_inner());
        }
    }
}

/// Puts the frames of one run of ffmpeg together to segments.
struct Cutter<R> {
    frames: Demuxer<R>,
    muxer: Muxer,
    /// The tracks: their numbers, and for the sound its rate.
    video: Option<u64>,
    sound: Option<(u64, u32)>,
    /// Nothing before this belongs to the first segment.
    start: Duration,
    /// What was read and is in no segment yet.
    pictures: Vec<Frame>,
    sounds: Vec<Frame>,
    /// Where the sound goes on, in samples.
    next_sound: u64,
    /// An encoded frame of silence.
    silence: Vec<u8>,
    /// ffmpeg wrote its last frame.
    ended: bool,
    /// The video is as it is in the file, which may have less of it than of
    /// the sound.
    copied: bool,
    /// When the file is over.
    length: Duration,
}

/// When `frame` is shown or heard.
fn time(frame: &Frame) -> Duration {
    Duration::from_nanos(frame.pts_ns.try_into().unwrap_or(0))
}

fn ticks(time: Duration, rate: u32) -> u64 {
    (time.as_nanos() * u128::from(rate) / 1_000_000_000) as u64
}

impl<R: Read> Cutter<R> {
    fn new(
        frames: Demuxer<R>,
        reordered: u32,
        copied: bool,
        start: Duration,
        length: Duration,
    ) -> Result<Cutter<R>> {
        let track = |kind| frames.tracks().iter().find(|t| t.track_type == kind);
        let (video, sound) = (track(TrackType::Video), track(TrackType::Audio));
        if video.is_none() && sound.is_none() {
            return Err(Error::unsupported("the file has neither video nor sound"));
        }
        let rate = |t: &Track| t.sampling_frequency.unwrap_or(48_000.0) as u32;
        Ok(Cutter {
            muxer: Muxer::new(
                video.map(video_info),
                sound.map(|t| SoundInfo {
                    sample_rate: rate(t),
                    channels: t.channels.unwrap_or(2),
                    config: t.codec_private.clone(),
                }),
                reordered,
            )
            .with_pixels(video.and_then(pixels).unwrap_or(Ratio::integer(1))),
            video: video.map(|t| t.number),
            sound: sound.map(|t| (t.number, rate(t))),
            next_sound: sound.map_or(0, |t| ticks(start, rate(t))),
            frames,
            start,
            pictures: Vec::new(),
            sounds: Vec::new(),
            silence: silence()?,
            ended: false,
            copied,
            length,
        })
    }

    /// The segment up to `end`.
    fn cut(&mut self, sequence: u32, end: Duration) -> Result<Vec<u8>> {
        let mut size = 0;
        let (pictures, sounds) = loop {
            if let Some(at) = self.complete(end) {
                break at;
            }
            let Some(frame) = self.frames.next_frame()? else {
                self.ended = true;
                continue;
            };
            size += frame.data.len();
            if size > MAX_SEGMENT_SIZE {
                return Err(Error::unsupported("a part of the video is too large"));
            }
            self.push(frame);
        };
        let next = self.pictures.split_off(pictures);
        let pictures = std::mem::replace(&mut self.pictures, next);
        let next_sounds = self.sounds.split_off(sounds);
        let sounds = std::mem::replace(&mut self.sounds, next_sounds);
        Ok(self.mux(sequence, end, &pictures, &sounds))
    }

    /// Takes a frame, unless it belongs before the first segment.
    fn push(&mut self, frame: Frame) {
        if Some(frame.track) == self.video {
            let begins = frame.keyframe && time(&frame) + TOLERANCE >= self.start;
            if begins || !self.pictures.is_empty() {
                self.pictures.push(frame);
            }
        } else if self.sound.is_some_and(|(track, _)| track == frame.track)
            && frame.pts_ns >= 0
            && time(&frame) >= self.start
        {
            self.sounds.push(frame);
        }
    }

    /// How many pictures and sound frames there are before `end`, once all of
    /// them are there.
    fn complete(&self, end: Duration) -> Option<(usize, usize)> {
        let newest = |frames: &[Frame]| frames.last().map(time);
        let (seen, heard) = (newest(&self.pictures), newest(&self.sounds));
        // What the other track says about one that lags behind.
        let over = |other: Option<Duration>| other.is_some_and(|t| t >= end + INTERLEAVED);

        let begins = |f: &Frame| f.keyframe && time(f) + TOLERANCE >= end;
        let next = self.pictures.iter().position(begins);
        let all_seen = match seen {
            _ if next.is_some() || self.video.is_none() => true,
            // No keyframe follows the last segment.
            Some(t) if t >= end => end >= self.length,
            _ => self.copied && over(heard),
        };
        // A frame of sound is a little longer than that.
        let last = |t| t + Duration::from_millis(20) >= end;
        let all_heard = self.sound.is_none() || heard.is_some_and(last) || over(seen);
        (self.ended || (all_seen && all_heard)).then(|| {
            let sounds = self.sounds.partition_point(|f| time(f) < end);
            (next.unwrap_or(self.pictures.len()), sounds)
        })
    }

    fn mux(
        &mut self,
        sequence: u32,
        end: Duration,
        pictures: &[Frame],
        sounds: &[Frame],
    ) -> Vec<u8> {
        let pts = |f: &Frame| ticks(time(f), VIDEO_CLOCK_RATE);
        let shown: Vec<Picture<'_>> = pictures
            .iter()
            .map(|f| Picture {
                pts: pts(f),
                keyframe: f.keyframe,
                data: &f.data,
            })
            .collect();
        // The last one of all is shown until the sound is over, too.
        let next = self.pictures.first().map(pts);
        let video = (!shown.is_empty()).then(|| Pictures {
            frames: &shown,
            end: next.unwrap_or(ticks(self.length, VIDEO_CLOCK_RATE)),
        });

        // In many files the sound begins later than the video, or ends
        // earlier. Players would wait for it, so there is silence instead.
        let start = self.next_sound;
        let mut heard: Vec<&[u8]> = Vec::new();
        if let Some((_, rate)) = self.sound {
            let missing = |until: Duration, heard: &[&[u8]]| {
                let next = start + SOUND_FRAME * heard.len() as u64;
                // To the nearest frame.
                (ticks(until, rate).saturating_sub(next) + SOUND_FRAME / 2) / SOUND_FRAME
            };
            for frame in sounds {
                for _ in 0..missing(time(frame), &heard) {
                    heard.push(&self.silence);
                }
                heard.push(&frame.data);
            }
            for _ in 0..missing(end, &heard) {
                heard.push(&self.silence);
            }
        }
        self.next_sound += SOUND_FRAME * heard.len() as u64;
        let sound = (!heard.is_empty()).then_some(SoundFrames {
            pts: start,
            frames: &heard,
        });
        self.muxer.fragment(sequence, video, sound)
    }
}

/// A frame of silence, as it follows others like it.
fn silence() -> Result<Vec<u8>> {
    let mut encoder = aac::Encoder::new(48_000)?;
    let mut frame = Vec::new();
    for n in 0..4 {
        let encoded = encoder.encode(n * SOUND_FRAME, &[0; 2 * aac::FRAME])?;
        if let Some((_, adts)) = encoded {
            frame = adts[aac::ADTS_HEADER..].to_vec();
        }
    }
    Ok(frame)
}

/// The width of a pixel by its height, unless they are square: what remains of
/// the shape of the picture when its size in pixels is taken out.
fn pixels(track: &Track) -> Option<Ratio> {
    let shape = |width: Option<u32>, height: Option<u32>| Some((width?.into(), height?.into()));
    let (width, height): (u64, u64) = shape(track.pixel_width, track.pixel_height)?;
    let (shown_width, shown_height): (u64, u64) = shape(track.display_width, track.display_height)?;
    let pixels = Ratio::reduced(shown_width * height, shown_height * width)?;
    (pixels.num > 0 && pixels.den > 0).then_some(pixels)
}

fn video_info(track: &Track) -> VideoInfo {
    // Films have the lowest rate of what is usual.
    let nanos = track.default_duration_ns.unwrap_or(1_000_000_000 / 24);
    VideoInfo {
        codec: VideoCodec::H264,
        width: track.pixel_width.unwrap_or(0),
        height: track.pixel_height.unwrap_or(0),
        fps: Ratio::new(1_000_000_000, nanos.clamp(1, 1_000_000_000) as u32),
        avcc: track.codec_private.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cast::fake::fetch;
    use crate::media::ffmpeg::{self, tests::real_ffmpeg};
    use crate::media::oracle;
    use crate::net::target::Target;
    use crate::storage::tests::temp_dir;
    use crate::types::{Encoder, Protocol};
    use std::path::{Path, PathBuf};
    use std::time::Instant;

    fn secs(all: &[u64]) -> Vec<Duration> {
        all.iter().copied().map(Duration::from_secs).collect()
    }

    #[test]
    fn segments_begin_at_keyframes() {
        let length = Duration::from_secs;
        assert_eq!(grid(length(6)), secs(&[0, 2, 4, 6]));
        assert_eq!(grid(length(7)), secs(&[0, 2, 4, 7]));
        assert_eq!(grid(length(1)), secs(&[0, 1]));

        let all = plan(&secs(&[0, 5, 6, 10, 25, 38]), length(40)).unwrap();
        assert_eq!(all, secs(&[0, 5, 10, 25, 40]));
        assert!(plan(&secs(&[0, 5]), length(50)).is_err());
        assert!(plan(&[], length(40)).is_err());
        assert_eq!(plan(&[], length(10)).unwrap(), secs(&[0, 10]));
    }

    #[test]
    fn the_playlist_says_how_long_everything_is() {
        let times = [0.0, 6.006, 12.5].map(Duration::from_secs_f64);
        let segments = ["http://a/0.m4s", "http://a/1.m4s"].map(String::from);
        let expected = "#EXTM3U\n\
            #EXT-X-VERSION:7\n\
            #EXT-X-TARGETDURATION:6\n\
            #EXT-X-PLAYLIST-TYPE:VOD\n\
            #EXT-X-INDEPENDENT-SEGMENTS\n\
            #EXT-X-MAP:URI=\"http://a/init.mp4\"\n\
            #EXTINF:6.006,\n\
            http://a/0.m4s\n\
            #EXTINF:6.494,\n\
            http://a/1.m4s\n\
            #EXT-X-ENDLIST\n";
        assert_eq!(playlist("http://a/init.mp4", &segments, &times), expected);
    }

    /// 40 seconds with keyframes every five, B-frames, and sound that no
    /// receiver plays.
    const FILM: &str = "-f lavfi -i testsrc2=s=320x180:r=24000/1001:d=40 \
        -f lavfi -i sine=d=40:r=48000 \
        -c:v libx264 -preset ultrafast -bf 2 -b_strategy 0 -g 120 -c:a ac3 -ac 2";

    fn converter(file: &Path) -> Converter {
        Converter::new(real_ffmpeg().unwrap().0, Encoder::X264, file.to_owned())
    }

    /// A file for a test, deleted with it.
    struct File(PathBuf);

    impl File {
        /// `None` without ffmpeg.
        fn make(name: &str, options: &str) -> Option<File> {
            let (bin, _) = real_ffmpeg()?;
            let file = temp_dir(name.split('.').next().unwrap()).join(name);
            let made = ffmpeg::command(&bin)
                .args(["-v", "error"])
                .args(options.split_whitespace())
                .arg(&file)
                .status();
            assert!(made.unwrap().success());
            Some(File(file))
        }

        fn serve(&self, copy_video: bool, length: f64) -> Served {
            let contents = Contents {
                duration: Some(Duration::from_secs_f64(length)),
                ..Contents::default()
            };
            let stop = Stop::new();
            let hls = Hls::new(&converter(&self.0), &contents, copy_video, &stop).unwrap();
            let here = Target::at(Protocol::Cast, ([127, 0, 0, 1], 0).into());
            let server = MediaServer::start(&here).unwrap();
            let url = hls.serve(&server, Duration::ZERO).unwrap();
            let playlist = String::from_utf8(fetch(&url, "GET", None).1).unwrap();
            let init = playlist.split('"').nth(1).unwrap().to_owned();
            let segments = playlist.lines().filter(|l| !l.starts_with('#'));
            Served {
                init,
                segments: segments.map(str::to_owned).collect(),
                hls,
                _server: server,
            }
        }
    }

    impl Drop for File {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(self.0.parent().unwrap());
        }
    }

    struct Served {
        init: String,
        segments: Vec<String>,
        hls: Hls,
        _server: MediaServer,
    }

    impl Served {
        /// The packets of the video and the sound in these segments, played
        /// one after the other.
        fn packets(&self, segments: &[usize]) -> [Vec<u64>; 2] {
            let mut file = fetch(&self.init, "GET", None).1;
            for &i in segments {
                file.extend(fetch(&self.segments[i], "GET", None).1);
            }
            let all = oracle::packets(&file);
            [0, 1].map(|track| {
                let own = all.iter().filter(|(stream, ..)| *stream == track);
                own.map(|(_, pts, _)| *pts).collect()
            })
        }
    }

    impl Served {
        /// When the last picture of a segment ends, in seconds: ffprobe does
        /// not say how long it is shown.
        fn end(&self, segment: usize) -> f64 {
            let data = fetch(&self.segments[segment], "GET", None).1;
            // The video comes first. After the name of a box, its version.
            let inside = |name: &[u8]| {
                let at = data.windows(4).position(|w| w == name).unwrap();
                &data[at + 8..]
            };
            let number = |data: &[u8]| u32::from_be_bytes(data[..4].try_into().unwrap());
            let run = inside(b"trun");
            let pictures = run[8..].chunks(16).take(number(run) as usize);
            let shown: u64 = pictures.map(|p| u64::from(number(p))).sum();
            let start = u64::from_be_bytes(inside(b"tfdt")[..8].try_into().unwrap());
            (start + shown) as f64 / f64::from(VIDEO_CLOCK_RATE)
        }
    }

    /// The distance between two pictures.
    const PICTURE: u64 = 3754;

    fn is_continuous(video: &[u64], sound: &[u64]) {
        let video = video.windows(2).map(|t| t[1] - t[0]);
        // The times come in milliseconds.
        assert!(
            video.clone().all(|d| d.abs_diff(PICTURE) <= 90),
            "{video:?}"
        );
        let sound = sound.windows(2).map(|t| t[1] - t[0]);
        assert!(sound.clone().all(|d| d == SOUND_FRAME), "{sound:?}");
    }

    #[test]
    fn segments_fit_together() {
        let Some(film) = File::make("hls-film.mkv", FILM) else {
            return;
        };
        for copy in [true, false] {
            let served = film.serve(copy, 40.04);
            let count = served.segments.len();
            assert_eq!(count, if copy { 7 } else { 20 });
            let all: Vec<usize> = (0..count).collect();
            let [video, sound] = served.packets(&all);
            is_continuous(&video, &sound);
            assert_eq!(video.len(), 960);
            // 40 seconds of sound.
            assert!(sound.len().abs_diff(40 * 48_000 / 1024) <= 2);
            assert!(video[0] < PICTURE && sound[0] < 2 * SOUND_FRAME);
            for (i, next) in served.hls.0.times.iter().skip(1).enumerate() {
                assert!((served.end(i) - next.as_secs_f64()).abs() < 0.05, "{i}");
            }

            // The receiver jumps to the end, and back.
            for i in [count - 2, 2, count - 1, 0] {
                let [video, sound] = served.packets(&[i]);
                is_continuous(&video, &sound);
                let (start, end) = (served.hls.0.times[i], served.hls.0.times[i + 1]);
                let near = |a: u64, b, rate| a.abs_diff(ticks(b, rate)) < u64::from(rate) / 10;
                assert!(near(video[0], start, VIDEO_CLOCK_RATE), "{i}: {video:?}");
                assert!(near(sound[0], start, 48_000), "{i}: {sound:?}");
                assert!(near(sound[sound.len() - 1], end, 48_000), "{i}: {sound:?}");
            }
        }
    }

    /// The keyframes are found in the files of cameras, too, and one that
    /// does not start at 0.
    #[test]
    fn a_copy_shows_what_the_file_has() {
        // One of them is missed by looking only every six seconds.
        for (name, options, found) in [
            ("hls-copy.mp4", "", &[0, 1, 2, 3, 4, 5, 7][..]),
            ("hls-late.mkv", "-output_ts_offset 4", &[0, 1, 2, 3, 5, 6]),
        ] {
            let Some(film) = File::make(name, &format!("{FILM} {options}")) else {
                return;
            };
            let keyframes = converter(&film.0)
                .keyframes(Duration::from_secs(40), &Stop::new())
                .unwrap();
            assert_eq!(keyframes.reordered, 2);
            let times: Vec<f64> = keyframes.times.iter().map(Duration::as_secs_f64).collect();
            assert_eq!(times.len(), found.len(), "{times:?}");
            for (time, n) in times.iter().zip(found) {
                assert!((time - f64::from(*n) * 5.005).abs() < 0.02, "{times:?}");
            }
            let [video, sound] = film.serve(true, 40.04).packets(&[0, 1, 2]);
            is_continuous(&video, &sound);
            assert_eq!(video.len(), 360);
        }
    }

    #[test]
    fn little_is_made_ahead() {
        let Some(film) = File::make("hls-ahead.mkv", FILM) else {
            return;
        };
        let served = film.serve(true, 40.04);
        fetch(&served.segments[0], "GET", None);
        let kept = || {
            let state = served.hls.0.lock();
            state.segments.keys().copied().collect::<Vec<_>>()
        };
        let since = Instant::now();
        while kept().len() < 4 {
            assert!(since.elapsed() < Duration::from_secs(20));
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(300));
        // Of five seconds each.
        assert_eq!(kept(), [0, 1, 2, 3]);
        fetch(&served.segments[3], "GET", None);
        assert_eq!(kept()[0], 2);
    }

    #[test]
    fn music_needs_no_picture() {
        let options = "-f lavfi -i sine=d=20:r=44100 -c:a alac";
        let Some(music) = File::make("hls-music.m4a", options) else {
            return;
        };
        let music = music.serve(false, 20.0);
        let all: Vec<usize> = (0..music.segments.len()).collect();
        let [sound, nothing] = music.packets(&all);
        assert!(nothing.is_empty());
        is_continuous(&[], &sound);
        assert!(sound.len().abs_diff(20 * 48_000 / 1024) <= 2);
    }

    /// A TV recording in 16:9, whether its video is encoded or not.
    #[test]
    fn a_film_keeps_its_shape() {
        let film = "-f lavfi -i testsrc2=s=720x576:r=25:d=4,setsar=64/45 -g 50 -c:v";
        for (name, codec, expected) in [
            ("hls-pal.mpg", "mpeg2video", "1024,576,1:1"),
            ("hls-pal.mkv", "libx264", "720,576,64:45"),
        ] {
            let Some(file) = File::make(name, &format!("{film} {codec}")) else {
                return;
            };
            let served = file.serve(codec == "libx264", 4.0);
            let mut data = fetch(&served.init, "GET", None).1;
            data.extend(fetch(&served.segments[0], "GET", None).1);
            let show = "-show_entries stream=width,height,sample_aspect_ratio -of csv=p=0";
            let said = String::from_utf8(oracle::read_back("ffprobe", &data, show)).unwrap();
            assert_eq!(said.trim(), expected, "{name}");
        }
    }

    /// Players wait for sound or video that is missing somewhere, even where
    /// there never was any.
    #[test]
    fn sound_and_video_are_there_all_the_time() {
        let film = "-f lavfi -i testsrc2=s=320x180:r=24000/1001";
        let sine = "-f lavfi -i sine=r=48000";
        for (name, options, count) in [
            // Encoded and copied, the sound begins late and ends early.
            (
                "hls-quiet.avi",
                format!("{film}:d=16 -itsoffset 3 {sine}:d=10 -c:v mpeg4"),
                8,
            ),
            (
                "hls-silent.mkv",
                format!("{film}:d=16 -itsoffset 3 {sine}:d=10 -g 120"),
                3,
            ),
            // The video ends early.
            (
                "hls-still.mkv",
                format!("{film}:d=10 {sine}:d=16 -c:v mpeg4"),
                8,
            ),
            (
                "hls-frozen.mkv",
                format!("{film}:d=10 {sine}:d=16 -g 120"),
                2,
            ),
        ] {
            let Some(file) = File::make(name, &options) else {
                return;
            };
            let served = file.serve(count < 8, 16.0);
            assert_eq!(served.segments.len(), count, "{name}");
            let all: Vec<usize> = (0..count).collect();
            let [video, sound] = served.packets(&all);
            is_continuous(&video, &sound);
            assert!(sound[0] < 2 * SOUND_FRAME, "{name}: {sound:?}");
            assert!(sound.len().abs_diff(16 * 48_000 / 1024) <= 2, "{name}");
            // What ends early in a copy stays on the screen.
            assert!(
                (served.end(count - 1) - 16.0).abs() < 0.05,
                "{name}: {}",
                served.end(count - 1)
            );
            let pictures = if name == "hls-frozen.mkv" { 240 } else { 384 };
            assert!(
                video.len().abs_diff(pictures) <= 2,
                "{name}: {}",
                video.len()
            );
            // Also when the receiver goes straight there. But a still cannot
            // be made of a video that is over by then.
            if name != "hls-still.mkv" {
                let served = file.serve(count < 8, 16.0);
                let [video, sound] = served.packets(&[count - 1]);
                is_continuous(&video, &sound);
                assert!(!video.is_empty(), "{name}");
                let start = ticks(served.hls.0.times[count - 1], 48_000);
                assert!(sound[0].abs_diff(start) < SOUND_FRAME, "{name}");
                let end = sound[sound.len() - 1] + SOUND_FRAME;
                assert!(end.abs_diff(16 * 48_000) < SOUND_FRAME, "{name}");
            }
        }
    }

    /// What a file says about its length need not be true.
    #[test]
    fn a_file_may_end_early() {
        let Some(film) = File::make("hls-short.mkv", FILM) else {
            return;
        };
        for copy in [true, false] {
            let served = film.serve(copy, 48.0);
            let all: Vec<usize> = (0..served.segments.len()).collect();
            let [video, sound] = served.packets(&all);
            is_continuous(&video, &sound);
            assert!(video.len() >= 960);
            assert!(sound.len().abs_diff(48 * 48_000 / 1024) <= 2);
        }
    }

    #[test]
    fn a_failure_ends_the_wait() {
        if real_ffmpeg().is_none() {
            return;
        }
        let missing = converter(Path::new("/does/not/exist.mkv"));
        let contents = Contents {
            duration: Some(Duration::from_secs(40)),
            ..Contents::default()
        };
        let new = |copy| Hls::new(&missing, &contents, copy, &Stop::new());
        let hls = new(false).unwrap();
        assert!(hls.0.init().is_err());
        assert!(hls.0.segment(3).is_err());
        assert!(new(true).is_err());
    }

    #[test]
    fn dropping_it_ends_the_wait() {
        let Some(film) = File::make("hls-drop.mkv", FILM) else {
            return;
        };
        let served = film.serve(true, 40.04);
        let shared = served.hls.0.clone();
        // It waits for a run that makes nothing.
        shared.lock().next = Some(5);
        let waits = shared.clone();
        let waiting = std::thread::spawn(move || waits.segment(6).is_err());
        std::thread::sleep(Duration::from_millis(100));
        let made = Vec::from("one").into();
        shared.lock().segments.insert(5, made);
        // The server goes on, as when the file is looped.
        drop(Hls(shared.clone()));
        assert!(waiting.join().unwrap());
        assert!(shared.segment(0).is_err() && shared.init().is_err());
        let state = shared.lock();
        assert!(state.init.is_none() && state.segments.is_empty());
    }
}
