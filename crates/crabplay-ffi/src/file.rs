//! Files that the receiver plays by itself.

use std::fs::File;
use std::os::fd::{FromRawFd, OwnedFd};

use crabplay_core::events::ReceiverState;
use crabplay_core::{AudioTrack, Contents, Item, PlayState, Playback, VideoTrack};

use super::*;

#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub extern "system" fn Java_io_github_crabplay_Native_filePlay(
    mut env: JNIEnv,
    _: JClass,
    id: jlong,
    receiver: JString,
    fd: jint,
    title: JString,
    contents: JObject,
    start_ms: jlong,
    only: jboolean,
    listener: JObject,
) -> jboolean {
    throwing(&mut env, 0, |env| {
        if fd < 0 {
            return Err("the file is not open".into());
        }
        // SAFETY: Kotlin detached it, so nobody else closes it.
        let file = File::from(unsafe { OwnedFd::from_raw_fd(fd) });
        let live = STREAMS.get(id).ok_or("the stream has ended")?;
        let title: String = env.get_string(&title)?.into();
        let receiver: String = env.get_string(&receiver)?.into();
        // A pipe of a cloud's app can only be read once.
        let item = match Item::new(title, read_contents(env, &contents)?, file) {
            Ok(item) => item,
            Err(e) if only != 0 => return Err(e.with_code("not-playable").into()),
            Err(_) => return Ok(0),
        };
        let listener = Kotlin::new(env, &listener)?;
        let mut news = News::default();
        let protocol = live.protocol.clone();
        let options = options_to(receiver.clone())
            .stopper(live.stopper.clone())
            .remote(live.remote.clone())
            .start_at(millis(start_ms))
            .on_event(move |event| {
                if let Event::Connected(c) = event {
                    note(&protocol, c);
                }
                if let Some(numbers) = news.of(event) {
                    // Whatever the app throws, the file plays on.
                    let _ = listener.call(|env| {
                        let array = env.new_long_array(numbers.len() as i32)?;
                        env.set_long_array_region(&array, 0, &numbers)?;
                        let argument = [JValue::Object(&array)];
                        Ok(env
                            .call_method(&listener.object, "onPlayback", "([J)V", &argument)?
                            .v()?)
                    });
                }
            });
        let session = match crabplay_core::play_item(item, options) {
            Ok(session) => session,
            Err(e) if only != 0 || matches!(e.code(), Some("stopped" | "refused")) => {
                return Err(e.into())
            }
            Err(e) if e.code() == Some("blocked") => {
                let other = device(&receiver).ok().and_then(|d| d.without_dlna());
                *lock(&live.other) = Some(other.ok_or(e)?);
                return Ok(0);
            }
            // The core has logged why. The receiver may still take a picture.
            Err(_) => return Ok(0),
        };
        let end = session.wait()?;
        let gone = end.reason == EndReason::ReceiversGone;
        live.left.store(gone, Ordering::Relaxed);
        Ok(1)
    })
}

#[no_mangle]
pub extern "system" fn Java_io_github_crabplay_Native_filePlaying(
    _: JNIEnv,
    _: JClass,
    id: jlong,
    on: jboolean,
) {
    if let Some(live) = STREAMS.get(id) {
        live.remote.set_playing(on != 0);
    }
}

#[no_mangle]
pub extern "system" fn Java_io_github_crabplay_Native_fileSeek(
    _: JNIEnv,
    _: JClass,
    id: jlong,
    ms: jlong,
) {
    if let Some(live) = STREAMS.get(id) {
        live.remote.seek(millis(ms));
    }
}

fn millis(ms: jlong) -> Duration {
    Duration::from_millis(ms.max(0) as u64)
}

/// The numbers of a Kotlin `Playback`: the position of the state in its
/// `State`, milliseconds played, all of them (-1: unknown), and 1 if it can be
/// moved.
type Numbers = [jlong; 4];

const RECONNECTING: jlong = 3;
const ASKS: jlong = 4;

/// Turns events into what the app shows.
struct News(Numbers);

impl Default for News {
    fn default() -> News {
        News([0, 0, -1, 0])
    }
}

impl News {
    fn of(&mut self, event: &Event) -> Option<Numbers> {
        let [_, position, duration, seekable] = self.0;
        match event {
            Event::Playback(p) => {
                self.0 = numbers(p)?;
                Some(self.0)
            }
            Event::Receiver(r) => match r.state {
                ReceiverState::Lost => Some([RECONNECTING, position, duration, seekable]),
                ReceiverState::Reconnected => Some(self.0),
                ReceiverState::Asks => Some([ASKS, position, duration, seekable]),
                _ => None,
            },
            _ => None,
        }
    }
}

/// `None` when it is over, which the end of `filePlay` tells.
fn numbers(p: &Playback) -> Option<Numbers> {
    let state = match p.state {
        PlayState::Buffering => 0,
        PlayState::Playing => 1,
        PlayState::Paused => 2,
        _ => return None,
    };
    let ms = |d: Duration| d.as_millis() as jlong;
    let duration = p.duration.map_or(-1, ms);
    Some([state, ms(p.position), duration, p.seekable.into()])
}

/// Reads a Kotlin `FileContents`.
fn read_contents(env: &mut JNIEnv, contents: &JObject) -> Result<Contents> {
    let mut int = |method| -> Result<u32> {
        let n = env.call_method(contents, method, "()I", &[])?.i()?;
        Ok(u32::try_from(n).unwrap_or(0))
    };
    let [profile, level, width, height, channels, rate, duration] = [
        "getProfile",
        "getLevel",
        "getWidth",
        "getHeight",
        "getChannels",
        "getSampleRate",
        "getDurationMs",
    ]
    .map(&mut int);
    let mut found = Contents::default();
    found.mime = container(&text(env, contents, "getMime")?).to_owned();
    found.duration = Some(Duration::from_millis(duration?.into())).filter(|d| !d.is_zero());
    let video = text(env, contents, "getVideoMime")?;
    if !video.is_empty() {
        let mut track = video_track(&video, profile?, level?);
        (track.width, track.height) = (width?, height?);
        found.video = Some(track);
    }
    let audio = text(env, contents, "getAudioMime")?;
    if !audio.is_empty() {
        let mut track = AudioTrack::default();
        track.codec = codec(&audio);
        (track.channels, track.sample_rate) = (channels?.min(255) as u8, rate?);
        found.audio = Some(track);
    }
    Ok(found)
}

/// The usual name of a type of file, which receivers know, for the one that
/// Android gives it.
fn container(mime: &str) -> &str {
    match mime {
        "audio/x-wav" => "audio/wav",
        "audio/aac-adts" => "audio/aac",
        "application/ogg" => "audio/ogg",
        "video/mp2ts" => "video/mp2t",
        "video/mp2p" => "video/mpeg",
        "video/avi" => "video/x-msvideo",
        other => other,
    }
}

/// ffmpeg's name for the codec with Android's type `mime`, which the core
/// knows it by; unknown ones keep the type.
fn codec(mime: &str) -> String {
    match mime {
        "video/avc" => "h264",
        "video/hevc" => "hevc",
        "video/x-vnd.on2.vp8" => "vp8",
        "video/x-vnd.on2.vp9" => "vp9",
        "video/av01" => "av1",
        "video/mp4v-es" => "mpeg4",
        "video/mpeg2" => "mpeg2video",
        "video/3gpp" => "h263",
        "audio/mp4a-latm" => "aac",
        "audio/mpeg" => "mp3",
        "audio/ac3" => "ac3",
        "audio/eac3" => "eac3",
        "audio/raw" => "pcm_s16le",
        other => other.rsplit('/').next().unwrap_or(other),
    }
    .to_owned()
}

/// The video track with the `profile` and the `level` of Android's
/// `MediaCodecInfo.CodecProfileLevel` (0: unknown).
fn video_track(mime: &str, profile: u32, level: u32) -> VideoTrack {
    let mut track = VideoTrack::default();
    track.codec = codec(mime);
    // Levels are bits, from the lowest level on.
    let nth = |levels: &[u32]| {
        let n = level.checked_ilog2().map(|n| n as usize);
        n.and_then(|n| levels.get(n)).copied().unwrap_or(0)
    };
    let (profile, ten_bits) = match (&*track.codec, profile) {
        ("h264", 0x1) => ("Baseline", false),
        ("h264", 0x10000) => ("Constrained Baseline", false),
        ("h264", 0x2) => ("Main", false),
        // Constrained High is High without interlacing.
        ("h264", 0x8 | 0x80000) => ("High", false),
        ("h264", 0x10) => ("High 10", true),
        ("hevc", 0x1) => ("Main", false),
        ("hevc", 0x2 | 0x1000 | 0x2000) => ("Main 10", true),
        _ => ("", false),
    };
    track.profile = profile.into();
    if ten_bits {
        track.pixel_format = "yuv420p10le".into();
    }
    if track.codec == "h264" {
        const LEVELS: [u32; 20] = [
            10, 9, 11, 12, 13, 20, 21, 22, 30, 31, 32, 40, 41, 42, 50, 51, 52, 60, 61, 62,
        ];
        track.level = nth(&LEVELS);
    }
    track
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn android_names_become_those_of_the_core() {
        // MediaCodecInfo.CodecProfileLevel: AVCProfileHigh, AVCLevel41.
        let film = video_track("video/avc", 8, 0x1000);
        assert_eq!(
            (&*film.codec, &*film.profile, film.level),
            ("h264", "High", 41)
        );
        assert_eq!(video_track("video/avc", 1, 0x1).level, 10);
        assert_eq!(video_track("video/avc", 8, 0x10000).level, 52);
        // HEVCProfileMain10HDR10.
        let hdr = video_track("video/hevc", 0x1000, 0x4000);
        assert_eq!((&*hdr.codec, &*hdr.pixel_format), ("hevc", "yuv420p10le"));
        // Not known.
        let film = video_track("video/avc", 0, 0);
        assert_eq!((&*film.profile, film.level), ("", 0));
        assert_eq!(codec("audio/mp4a-latm"), "aac");
        assert_eq!(codec("audio/flac"), "flac");
        assert_eq!(container("audio/x-wav"), "audio/wav");
        assert_eq!(container("video/mp4"), "video/mp4");
    }
}
