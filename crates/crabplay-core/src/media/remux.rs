//! ffmpeg turning a file into something a receiver plays, while it is sent.

use std::ffi::OsString;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::ChildStdout;
use std::sync::Arc;
use std::time::Duration;

use crate::error::{Error, Result};
use crate::log::Level;
use crate::media::ffmpeg::{self, ArgList, Process};
use crate::media::mkv::Demuxer;
use crate::net::serve::Body;
use crate::types::{Encoder, Profile, VideoCodec};

/// The video of a converted file: what every receiver decodes that plays
/// files at all, H.264 level 4.1.
const MAX_WIDTH: u32 = 1920;
const MAX_HEIGHT: u32 = 1080;
const MAX_FPS: u32 = 30;
const VIDEO_KBPS: u32 = 8000;
/// Seconds from one keyframe to the next.
const KEYFRAMES: u32 = 2;

/// What a file is packed in. The time in all but Matroska begins at 0,
/// wherever in the file it begins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Container {
    /// For receivers.
    MpegTs,
    /// MPEG-TS for TVs and players from before 2013, many of which know no
    /// AAC in it.
    MpegTsAc3,
    /// MP4 that can be sent while it is made.
    FragmentedMp4,
    /// Bare samples, big-endian: the type `audio/L16` of 44.1 kHz.
    L16,
    Wav,
    Mp3,
    /// For a muxer of our own. It keeps the times of the file.
    Matroska,
}

impl Container {
    /// ffmpeg's options for it.
    fn format(self) -> &'static [&'static str] {
        const FRAGMENTED: &str = "frag_keyframe+empty_moov+default_base_moof";
        match self {
            Container::MpegTs | Container::MpegTsAc3 => &["-f", "mpegts"],
            Container::FragmentedMp4 => &["-f", "mp4", "-movflags", FRAGMENTED],
            Container::L16 => &["-f", "s16be"],
            Container::Wav => &["-f", "wav"],
            Container::Mp3 => &["-f", "mp3"],
            Container::Matroska => &["-f", "matroska"],
        }
    }

    /// The codec for the sound, ffmpeg's options for its bitrate, and its
    /// samples per second.
    fn sound(self) -> (&'static str, &'static [&'static str], &'static str) {
        match self {
            Container::MpegTsAc3 => ("ac3", &["-b:a", "448k"], "48000"),
            Container::L16 => ("pcm_s16be", &[], "44100"),
            Container::Wav => ("pcm_s16le", &[], "44100"),
            Container::Mp3 => ("libmp3lame", &["-b:a", "320k"], "44100"),
            _ => ("aac", &["-b:a", "192k"], "48000"),
        }
    }
}

/// How to convert a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Recipe {
    pub container: Container,
    /// Takes the video as it is. Else it becomes H.264 with a keyframe every
    /// two seconds from `from` on.
    pub copy_video: bool,
    /// Takes the sound as it is. Else it becomes stereo, in the codec that
    /// goes with the container: AAC at 48 kHz in most.
    pub copy_audio: bool,
    /// Where to begin; with copied video, at the last keyframe before
    /// ([`Converter::body`] says where that is).
    pub from: Duration,
}

/// Converts one file.
#[derive(Debug, Clone)]
pub struct Converter {
    ffmpeg: PathBuf,
    encoder: Encoder,
    file: PathBuf,
}

impl Converter {
    /// `encoder` is one that works here, not `Auto`.
    pub fn new(ffmpeg: PathBuf, encoder: Encoder, file: PathBuf) -> Converter {
        Converter {
            ffmpeg,
            encoder,
            file,
        }
    }

    /// The converted file, and where in the file it begins: with copied video,
    /// up to a keyframe distance before [`Recipe::from`]. ffmpeg runs for as
    /// long as someone reads it, and no faster than they do.
    pub fn body(&self, recipe: &Recipe) -> Result<(Arc<dyn Body>, Duration)> {
        let start = match recipe.copy_video && !recipe.from.is_zero() {
            true => self.start(recipe)?,
            false => recipe.from,
        };
        let body = Converted {
            args: self.args(recipe)?,
            ffmpeg: self.ffmpeg.clone(),
        };
        Ok((Arc::new(body), start))
    }

    /// Where `recipe` begins. Which keyframe ffmpeg goes to depends on the
    /// format of the file, so it is asked, for the first frame with the times
    /// of the file.
    fn start(&self, recipe: &Recipe) -> Result<Duration> {
        let timed = Recipe {
            container: Container::Matroska,
            copy_audio: false,
            ..*recipe
        };
        let out = Output::of(&self.ffmpeg, &self.args(&timed)?)?;
        let first = Demuxer::new(out)?.next_frame()?;
        let time = first.and_then(|frame| u64::try_from(frame.pts_ns).ok());
        Ok(time.map_or(recipe.from, Duration::from_nanos))
    }

    fn args(&self, recipe: &Recipe) -> Result<Vec<OsString>> {
        let mut a = ArgList::default();
        a.extend(["-hide_banner", "-nostdin", "-nostats"])
            .extend(["-loglevel", "warning"]);
        if !recipe.copy_video && self.encoder == Encoder::Vaapi {
            a.extend(["-vaapi_device", ffmpeg::VAAPI_DEVICE]);
        }
        if recipe.container == Container::Matroska {
            a.extend(["-copyts", "-start_at_zero"]);
        }
        if recipe.copy_video {
            // Without it, the sound would begin later than the picture.
            a.push("-noaccurate_seek");
        }
        a.push("-ss")
            .push(format!("{:.3}", recipe.from.as_secs_f64()))
            .push("-i")
            .push(&self.file)
            // `V` leaves out album covers.
            .extend(["-map", "0:V:0?", "-map", "0:a:0?"]);
        if recipe.copy_video {
            a.extend(["-c:v", "copy"]);
        } else {
            self.push_encoder(&mut a)?;
        }
        if recipe.copy_audio {
            a.extend(["-c:a", "copy"]);
        } else {
            let (codec, bitrate, rate) = recipe.container.sound();
            a.extend(["-c:a", codec, "-ac", "2", "-ar", rate])
                .extend(bitrate.iter().copied());
        }
        a.extend(recipe.container.format().iter().copied())
            .push("pipe:1");
        Ok(a.0)
    }

    fn push_encoder(&self, a: &mut ArgList) -> Result<()> {
        let name = ffmpeg::encoder_name(self.encoder, VideoCodec::H264)
            .ok_or_else(|| Error::usage("encoder not resolved"))?;
        let kbps = format!("{VIDEO_KBPS}k");
        let buffer = format!("{}k", 2 * VIDEO_KBPS);
        a.extend(["-c:v", name, "-vf", &filter(self.encoder)])
            .extend(["-b:v", &kbps, "-maxrate", &kbps, "-bufsize", &buffer])
            // `t` is 0 where the conversion begins.
            .extend(["-bf", "0", "-force_key_frames"])
            .push(format!("expr:gte(t,n_forced*{KEYFRAMES})"));
        if self.encoder == Encoder::X264 {
            a.extend(["-preset", "veryfast"]);
        }
        a.extend(ffmpeg::hardware_options(self.encoder))
            .extend(ffmpeg::profile_options(self.encoder, Profile::High));
        Ok(())
    }
}

/// Fits the picture into the maximum, in its own shape and no larger than it
/// is.
fn filter(encoder: Encoder) -> String {
    format!(
        "scale='min({MAX_WIDTH},iw)':'min({MAX_HEIGHT},ih)':force_original_aspect_ratio=decrease:\
         force_divisible_by=2,fps='min(source_fps,{MAX_FPS})',{}",
        ffmpeg::format_filter(encoder)
    )
}

struct Converted {
    ffmpeg: PathBuf,
    args: Vec<OsString>,
}

impl Body for Converted {
    fn size(&self) -> Option<u64> {
        None
    }

    fn open(&self, _: u64) -> Result<Box<dyn Read + Send>> {
        Ok(Box::new(Output::of(&self.ffmpeg, &self.args)?))
    }
}

/// What ffmpeg writes. Dropping it ends ffmpeg.
struct Output {
    // Dropped first: ffmpeg cannot be stuck writing.
    out: ChildStdout,
    process: Process,
}

impl Output {
    fn of(ffmpeg: &Path, args: &[OsString]) -> Result<Output> {
        let mut process = Process::spawn_logging(ffmpeg, args, Level::Debug)?;
        let out = process
            .take_stdout()
            .ok_or_else(|| Error::process("ffmpeg stdout not piped"))?;
        Ok(Output { out, process })
    }
}

impl Read for Output {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.out.read(buf)?;
        if n == 0 {
            // A file cut short must not look like its end.
            self.process.wait().map_err(io::Error::other)?;
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::ffmpeg::tests::real_ffmpeg;
    use crate::storage::tests::temp_dir;

    /// Converts 10 s of 1440p at 60 fps, with a keyframe every 3 s and sound
    /// in AC-3, by `recipe`. Returns what ffprobe says of `streams`, the times
    /// of the keyframes, and where in the film it begins. `None` without
    /// ffmpeg.
    fn convert(name: &str, recipe: &Recipe, streams: &str) -> Option<(String, Vec<f64>, f64)> {
        let (bin, _) = real_ffmpeg()?;
        let dir = temp_dir(name);
        let film = dir.join("film.mkv");
        let made = ffmpeg::command(&bin)
            .args(["-v", "error", "-f", "lavfi", "-i"])
            .arg("testsrc2=s=2560x1440:r=60:d=10")
            .args(["-f", "lavfi", "-i", "sine=d=10:r=48000"])
            .args(["-c:v", "libx264", "-preset", "ultrafast", "-g", "180"])
            .args(["-c:a", "ac3", "-ac", "2"])
            .arg(&film)
            .status()
            .unwrap();
        assert!(made.success());
        let converter = Converter::new(bin.clone(), Encoder::X264, film);
        let (body, start) = converter.body(recipe).unwrap();
        assert_eq!(body.size(), None);
        let out = dir.join("out");
        let mut file = std::fs::File::create(&out).unwrap();
        io::copy(&mut body.open(0).unwrap(), &mut file).unwrap();
        let ffprobe = ffmpeg::locate_sibling(&bin, "ffprobe").unwrap();
        let ask = |args: &[&str]| probe(&ffprobe, &out, args);
        let said = ask(&["-show_entries", &format!("stream={streams}")]);
        let packets = ["-select_streams", "v", "-show_entries"];
        let packets = ask(&[&packets[..], &["packet=pts_time,flags"]].concat());
        let keyframes = packets
            .lines()
            .filter_map(|l| l.split_once(",K"))
            .map(|(time, _)| time.parse().unwrap())
            .collect();
        std::fs::remove_dir_all(&dir).unwrap();
        Some((said, keyframes, start.as_secs_f64()))
    }

    fn probe(ffprobe: &Path, file: &Path, args: &[&str]) -> String {
        let out = ffmpeg::command(ffprobe)
            .args(["-v", "error", "-of", "csv=p=0"])
            .args(args)
            .arg(file)
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    }

    #[test]
    fn an_encoded_file_has_a_keyframe_every_two_seconds() {
        let recipe = Recipe {
            container: Container::Matroska,
            copy_video: false,
            copy_audio: false,
            from: Duration::from_secs(4),
        };
        let streams = "codec_name,width,height,avg_frame_rate,channels";
        let Some((said, keyframes, start)) = convert("remux-encode", &recipe, streams) else {
            return;
        };
        // Smaller and slower, as every receiver takes it.
        assert_eq!(said, "h264,1920,1080,30/1\naac,2,0/0\n");
        // At the times of the file.
        assert_eq!((start, keyframes), (4.0, vec![4.0, 6.0, 8.0]));
    }

    #[test]
    fn copied_video_begins_at_a_keyframe() {
        let recipe = Recipe {
            container: Container::MpegTs,
            copy_video: true,
            copy_audio: false,
            from: Duration::from_secs(5),
        };
        let streams = "codec_name,width,start_time";
        let Some((said, keyframes, start)) = convert("remux-copy", &recipe, streams) else {
            return;
        };
        // ffprobe lists the streams of a transport stream twice.
        let lines: Vec<Vec<&str>> = said.lines().map(|l| l.split(',').collect()).collect();
        let video = lines.iter().find(|l| l[0] == "h264").unwrap();
        let sound = lines.iter().find(|l| l[0] == "aac").unwrap();
        assert_eq!(video[1], "2560");
        // From the one at 3 s on: the next comes 3 s later.
        assert!((start - 3.0).abs() < 0.1, "{start}");
        assert_eq!(keyframes.len(), 3, "{keyframes:?}");
        assert!((keyframes[1] - keyframes[0] - 3.0).abs() < 0.01);
        // With the sound from the same place.
        let start = |s: &[&str]| s[s.len() - 1].parse::<f64>().unwrap();
        assert!((start(video) - start(sound)).abs() < 0.1, "{said}");
    }

    #[test]
    fn every_form_has_its_codecs() {
        for (name, container, codecs) in [
            ("remux-ac3", Container::MpegTsAc3, ["h264", "ac3"]),
            ("remux-mp4", Container::FragmentedMp4, ["h264", "aac"]),
        ] {
            let recipe = Recipe {
                container,
                copy_video: true,
                copy_audio: false,
                from: Duration::from_secs(8),
            };
            let Some((said, ..)) = convert(name, &recipe, "codec_name") else {
                return;
            };
            assert!(codecs.iter().all(|c| said.contains(c)), "{said}");
        }
    }

    #[test]
    fn music_without_a_picture() {
        let Some((bin, _)) = real_ffmpeg() else {
            return;
        };
        let song = temp_dir("remux-music").join("song.flac");
        let made = ffmpeg::command(&bin)
            .args(["-v", "error", "-f", "lavfi", "-i", "sine=d=3:r=48000"])
            .arg(&song)
            .status()
            .unwrap();
        assert!(made.success());
        let converter = Converter::new(bin, Encoder::X264, song);
        let convert = |container| {
            let recipe = Recipe {
                container,
                copy_video: false,
                copy_audio: false,
                from: Duration::from_secs(1),
            };
            let mut out = Vec::new();
            let (body, _) = converter.body(&recipe).unwrap();
            body.open(0).unwrap().read_to_end(&mut out).unwrap();
            out
        };
        // Two seconds of stereo.
        assert_eq!(convert(Container::L16).len(), 2 * 44_100 * 4);
        assert!(convert(Container::Wav).starts_with(b"RIFF"));
        let mp3 = convert(Container::Mp3);
        assert!(mp3.starts_with(b"ID3") || mp3.starts_with(&[0xff]));
    }

    #[test]
    fn a_failure_is_not_the_end_of_the_file() {
        let Some((bin, _)) = real_ffmpeg() else {
            return;
        };
        let converter = Converter::new(bin, Encoder::X264, "/does/not/exist.mkv".into());
        let recipe = Recipe {
            container: Container::MpegTs,
            copy_video: true,
            copy_audio: true,
            from: Duration::ZERO,
        };
        let (body, _) = converter.body(&recipe).unwrap();
        let mut body = body.open(0).unwrap();
        assert!(body.read(&mut [0; 100]).is_err());
    }
}
