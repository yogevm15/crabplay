//! A file for a receiver that plays files by itself.

use std::fs::File;
use std::sync::Arc;
use std::time::Duration;

use crate::error::Result;
#[cfg(feature = "ffmpeg")]
use crate::media::remux::Converter;
use crate::net::serve::{Body, FileBody};
use crate::storage::clean;

/// What is in a file: from it, the session tells whether a receiver plays it
/// as it is. What is not known stays empty.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Contents {
    /// The type of the file by its contents, whatever its name says:
    /// `video/mp4`, `audio/mpeg`, …
    pub mime: String,
    /// Its video; the cover of an album is none.
    pub video: Option<VideoTrack>,
    /// Its first sound track.
    pub audio: Option<AudioTrack>,
    /// How long it plays.
    pub duration: Option<Duration>,
}

impl Contents {
    /// The type of a file in ffprobe's `format` with these tracks; empty for
    /// one that no receiver would know.
    #[cfg(feature = "ffmpeg")]
    pub(crate) fn mime_of(&self, format: &str) -> &'static str {
        let video = self.video.is_some();
        let codecs = self.video.iter().map(|v| &*v.codec);
        let mut codecs = codecs.chain(self.audio.iter().map(|a| &*a.codec));
        match format {
            "mov,mp4,m4a,3gp,3g2,mj2" if video => "video/mp4",
            "mov,mp4,m4a,3gp,3g2,mj2" => "audio/mp4",
            // WebM is Matroska with these codecs only.
            "matroska,webm"
                if codecs.all(|c| matches!(c, "vp8" | "vp9" | "av1" | "opus" | "vorbis")) =>
            {
                match video {
                    true => "video/webm",
                    false => "audio/webm",
                }
            }
            "matroska,webm" if video => "video/x-matroska",
            "matroska,webm" => "audio/x-matroska",
            "mpegts" => "video/mp2t",
            "mpeg" => "video/mpeg",
            "avi" => "video/x-msvideo",
            "ogg" if video => "video/ogg",
            "ogg" => "audio/ogg",
            "mp3" => "audio/mpeg",
            "aac" => "audio/aac",
            "flac" => "audio/flac",
            "wav" => "audio/wav",
            _ => "",
        }
    }

    /// How the names of such files end.
    pub(crate) fn extension(&self) -> &'static str {
        match self.mime.as_str() {
            "video/mp4" => "mp4",
            "audio/mp4" => "m4a",
            "video/webm" | "audio/webm" => "webm",
            "video/x-matroska" => "mkv",
            "audio/x-matroska" => "mka",
            "video/mp2t" => "ts",
            "video/mpeg" => "mpg",
            "video/x-msvideo" => "avi",
            "video/ogg" => "ogv",
            "audio/ogg" => "ogg",
            "audio/mpeg" => "mp3",
            "audio/aac" => "aac",
            "audio/flac" => "flac",
            "audio/wav" => "wav",
            _ => "bin",
        }
    }
}

/// The kinds of files that a receiver did not play as they are, the newest
/// last, as the [`Memory`](crate::storage::Memory) keeps them.
pub(crate) struct Refused(Vec<String>);

impl Refused {
    /// Of how many to remember it.
    const MAX: usize = 20;

    pub fn parse(value: &str) -> Refused {
        Refused(value.split("; ").map(str::to_owned).collect())
    }

    fn kind(contents: &Contents) -> String {
        let video = contents.video.as_ref();
        let video = video.map(|v| format!(" {} {} {}", v.codec, v.profile, v.level));
        let audio = contents.audio.as_ref().map(|a| format!(" {}", a.codec));
        let (video, audio) = (video.unwrap_or_default(), audio.unwrap_or_default());
        clean(&format!("{}{video}{audio}", contents.mime)).replace(';', "")
    }

    pub fn has(&self, contents: &Contents) -> bool {
        self.0.contains(&Refused::kind(contents))
    }

    pub fn add(&mut self, contents: &Contents) {
        self.0.push(Refused::kind(contents));
        self.0.drain(..self.0.len().saturating_sub(Refused::MAX));
    }
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0.join("; "))
    }
}

/// The video in a file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct VideoTrack {
    /// ffmpeg's name for the codec: `h264`, `hevc`, …
    pub codec: String,
    /// ffmpeg's name for the profile: `High`, `Main 10`, …
    pub profile: String,
    /// The level as the stream has it: 41 is H.264's 4.1.
    pub level: u32,
    /// ffmpeg's name for the pixel format: `yuv420p`, …
    pub pixel_format: String,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
}

/// The sound in a file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct AudioTrack {
    /// ffmpeg's name for the codec: `aac`, `ac3`, …
    pub codec: String,
    /// Channels.
    pub channels: u8,
    /// Samples per second.
    pub sample_rate: u32,
}

/// A file for [`play_item`](crate::play_item).
#[derive(Clone)]
pub struct Item {
    /// What the receiver shows.
    pub(crate) title: String,
    pub(crate) contents: Contents,
    /// The file as it is.
    pub(crate) file: Arc<dyn Body>,
    /// Makes something else of it, for a receiver that does not play it as it
    /// is.
    #[cfg(feature = "ffmpeg")]
    pub(crate) converter: Option<Converter>,
}

impl Item {
    /// `file`, shown as `title`. It is sent as it is, so this is for files
    /// the receiver knows. Fails when `file` can only be read from its start
    /// to its end, as a pipe.
    pub fn new(title: impl Into<String>, contents: Contents, file: File) -> Result<Item> {
        Ok(Item {
            title: title.into(),
            contents,
            file: Arc::new(FileBody::new(file)?),
            #[cfg(feature = "ffmpeg")]
            converter: None,
        })
    }
}

impl std::fmt::Debug for Item {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Item")
            .field("title", &self.title)
            .field("contents", &self.contents)
            .finish_non_exhaustive()
    }
}

#[cfg(all(test, feature = "ffmpeg"))]
mod tests {
    use super::*;

    #[test]
    fn types_come_from_the_contents() {
        let contents = |video: Option<&str>, audio: &str| Contents {
            video: video.map(|codec| VideoTrack {
                codec: codec.into(),
                ..VideoTrack::default()
            }),
            audio: Some(AudioTrack {
                codec: audio.into(),
                ..AudioTrack::default()
            }),
            ..Contents::default()
        };
        const MP4: &str = "mov,mp4,m4a,3gp,3g2,mj2";
        const MATROSKA: &str = "matroska,webm";
        for (format, video, audio, mime, extension) in [
            (MP4, Some("h264"), "aac", "video/mp4", "mp4"),
            (MP4, None, "aac", "audio/mp4", "m4a"),
            (MATROSKA, Some("h264"), "opus", "video/x-matroska", "mkv"),
            (MATROSKA, Some("vp9"), "opus", "video/webm", "webm"),
            (MATROSKA, Some("vp9"), "aac", "video/x-matroska", "mkv"),
            (MATROSKA, None, "flac", "audio/x-matroska", "mka"),
            ("mp3", None, "mp3", "audio/mpeg", "mp3"),
            ("asf", Some("wmv3"), "wmav2", "", "bin"),
        ] {
            let mut contents = contents(video, audio);
            contents.mime = contents.mime_of(format).into();
            assert_eq!((&*contents.mime, contents.extension()), (mime, extension));
        }
    }
}
