//! What a renderer says it plays, and in which forms to offer it a file or the
//! screen.
//!
//! TVs leave out formats that they play and name some that they do not. So
//! their list only decides what is tried first.

use std::fmt;
use std::time::Duration;

use super::xml::escape;
use crate::media::item::{Contents, Item};
#[cfg(feature = "ffmpeg")]
use crate::media::remux::{Container, Recipe};

/// The answer to `GetProtocolInfo`; empty if there was none.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Formats(Vec<Format>);

#[derive(Debug, Clone, PartialEq, Eq)]
struct Format {
    /// In lower case: `video/mpeg`, `audio/l16;rate=44100;channels=2`, or `*`.
    mime: String,
    /// `*`, or `DLNA.ORG_PN=…` with the name of a profile.
    info: String,
}

/// How profiles call the sound.
const AAC: &str = "_AAC_MULT5";
const AC3: &str = "_AC3";

/// A stream in packets of 192 bytes, unless the profile ends in `_ISO`.
const TS_WITH_TIMES: &str = "video/vnd.dlna.mpeg-tts";

/// The names that renderers have for a type, the most common one first.
fn names(mime: &str) -> &'static [&'static str] {
    match mime {
        "video/mp2t" => &["video/mpeg", "video/mp2t", TS_WITH_TIMES],
        "video/mpeg" => &["video/mpeg"],
        "video/mp4" => &["video/mp4", "video/quicktime", "video/x-m4v"],
        "video/x-matroska" => &["video/x-matroska", "video/x-mkv", "video/mkv"],
        "video/webm" => &["video/webm"],
        "video/x-msvideo" => &["video/x-msvideo", "video/avi", "video/msvideo"],
        "video/ogg" => &["video/ogg", "application/ogg"],
        "audio/mp4" => &["audio/mp4", "audio/m4a", "audio/x-m4a"],
        "audio/mpeg" => &["audio/mpeg", "audio/mp3", "audio/x-mp3"],
        "audio/aac" => &["audio/aac", "audio/vnd.dlna.adts", "audio/x-aac"],
        "audio/flac" => &["audio/flac", "audio/x-flac"],
        "audio/wav" => &["audio/wav", "audio/x-wav", "audio/wave"],
        "audio/ogg" => &["audio/ogg", "application/ogg", "audio/x-ogg"],
        "audio/x-matroska" => &["audio/x-matroska"],
        "audio/webm" => &["audio/webm"],
        "audio/L16" => &["audio/L16;rate=44100;channels=2"],
        _ => &[],
    }
}

/// Splits at every comma without a backslash before it.
fn entries(list: &str) -> impl Iterator<Item = &str> {
    let mut escaped = false;
    list.split(move |c| {
        let ends = c == ',' && !escaped;
        escaped = c == '\\' && !escaped;
        ends
    })
}

impl Formats {
    /// Reads `http-get:*:video/mp4:DLNA.ORG_PN=…,http-get:*:audio/mpeg:*`.
    pub fn parse(sink: &str) -> Formats {
        let format = |entry: &str| {
            let mut parts = entry.trim().splitn(4, ':');
            let (protocol, _network) = (parts.next()?, parts.next()?);
            let mime = parts.next()?.replace(' ', "").to_lowercase();
            let info = parts.next().unwrap_or("*").to_owned();
            protocol
                .eq_ignore_ascii_case("http-get")
                .then_some(Format { mime, info })
        };
        Formats(entries(sink).filter_map(format).collect())
    }

    /// Whether it plays anything of `kind`, which is `video/` or `audio/`.
    /// Without a list, that is anybody's guess.
    pub fn plays(&self, kind: &str) -> bool {
        let any = |f: &Format| f.mime == "*" || f.mime.starts_with(kind);
        self.0.is_empty() || self.0.iter().any(any)
    }

    /// Whether it says that it plays whatever there is, also of `mime`: `*` or
    /// `audio/*`.
    fn everything_like(&self, mime: &str) -> bool {
        let like = |f: &Format| {
            f.mime
                .strip_suffix('*')
                .is_some_and(|m| mime.starts_with(m))
        };
        self.0.iter().any(like)
    }

    fn lists(&self, name: &str) -> bool {
        let same = |f: &Format| {
            // `audio/l16;channels=2` is one of any rate.
            let mut parts = f.mime.split(';');
            let mut names = name.split(';');
            let is = |a: &str, b: &str| a.eq_ignore_ascii_case(b);
            parts
                .next()
                .zip(names.next())
                .is_some_and(|(a, b)| is(a, b))
                && parts.all(|p| names.clone().any(|n| is(p, n)))
        };
        self.0
            .iter()
            .any(|f| same(f) && (name != TS_WITH_TIMES || f.info.contains("_ISO")))
    }

    /// Its own name for the type `mime`, if it lists that.
    fn name(&self, mime: &str) -> Option<&'static str> {
        let names = names(mime);
        let listed = names.iter().find(|name| self.lists(name));
        listed
            .or_else(|| names.first().filter(|_| self.everything_like(mime)))
            .copied()
    }

    /// The name for the type `mime` that it is most likely to know.
    fn best_name(&self, mime: &str) -> &'static str {
        let first = names(mime).first().copied();
        self.name(mime).or(first).unwrap_or_default()
    }

    fn mentions(&self, words: &[&str]) -> bool {
        let mention = |f: &Format| {
            let format = format!("{};{}", f.mime, f.info).to_uppercase();
            words.iter().any(|w| format.contains(w))
        };
        self.0.iter().any(mention)
    }

    /// Whether a file is worth trying as it is, before it is converted. What
    /// is not known about the file is no reason against it.
    fn suits(&self, contents: &Contents) -> bool {
        let mime = &*contents.mime;
        let webm = mime == "video/webm" || mime == "audio/webm";
        let video = contents.video.as_ref().is_none_or(|v| match &*v.codec {
            "" => true,
            // Newer TVs decode every level, and the others whether or not
            // their list says so. To convert these costs their quality, and
            // needs a fast computer.
            "h264" => eight_bit(&v.pixel_format),
            "hevc" | "vp9" | "av1" => true,
            "mpeg1video" | "mpeg2video" => matches!(mime, "video/mpeg" | "video/mp2t"),
            "mpeg4" => mime == "video/x-msvideo",
            "vp8" => webm,
            _ => false,
        });
        let audio = contents.audio.as_ref().is_none_or(|a| match &*a.codec {
            "" | "aac" | "mp3" => true,
            "ac3" | "mp2" => contents.video.is_some(),
            "eac3" => self.mentions(&["EAC3", "E-AC-3", "EC-3"]),
            "flac" => mime == "audio/flac",
            "pcm_s16le" => mime == "audio/wav",
            "opus" | "vorbis" => webm || mime == "audio/ogg",
            _ => false,
        });
        let listed = self.0.is_empty() || self.name(mime).is_some();
        listed && (self.everything_like(mime) || video && audio)
    }

    /// The profile that it plays H.264 in a transport stream with, together
    /// with this `sound`, if it names one.
    fn profile(&self, sound: &str) -> Option<&str> {
        self.0.iter().find_map(|f| {
            let name = f
                .info
                .split(';')
                .find_map(|p| p.strip_prefix("DLNA.ORG_PN="))?;
            let fits = name.starts_with("AVC_TS_") && name.contains(sound);
            Some(name).filter(|n| fits && n.ends_with("_ISO"))
        })
    }
}

fn eight_bit(pixel_format: &str) -> bool {
    matches!(pixel_format, "" | "yuv420p" | "yuvj420p")
}

/// One way to offer a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Offer {
    /// As it is.
    File,
    #[cfg(feature = "ffmpeg")]
    Converted(Container, Length),
}

/// How a response says how long something is that is still being made. Every
/// way is the only one that some TVs take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Length {
    /// In chunks, as HTTP/1.1 wants it.
    Chunked,
    /// Until the connection ends.
    Open,
    /// It says 100 GB.
    Huge,
}

impl Length {
    fn id(self) -> &'static str {
        match self {
            Length::Chunked => "chunked",
            Length::Open => "open",
            Length::Huge => "huge",
        }
    }

    fn headers(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Length::Chunked => &[],
            Length::Open => &[CLOSE],
            Length::Huge => &[CLOSE, ("Content-Length", "107374182400")],
        }
    }
}

/// The ways to offer `item`, the best first. `refused`: this renderer is known
/// not to play such files as they are.
pub fn offers(item: &Item, formats: &Formats, refused: bool) -> Vec<Offer> {
    let mut offers = converted(item, formats);
    if !names(&item.contents.mime).is_empty() {
        let first = !refused && formats.suits(&item.contents);
        let place = if first { 0 } else { offers.len() };
        offers.insert(place, Offer::File);
    }
    offers
}

#[cfg(not(feature = "ffmpeg"))]
fn converted(_: &Item, _: &Formats) -> Vec<Offer> {
    Vec::new()
}

#[cfg(feature = "ffmpeg")]
fn converted(item: &Item, formats: &Formats) -> Vec<Offer> {
    match item.converter {
        Some(_) => converted_forms(item.contents.video.is_some(), formats),
        None => Vec::new(),
    }
}

#[cfg(feature = "ffmpeg")]
fn converted_forms(video: bool, formats: &Formats) -> Vec<Offer> {
    use Container::*;
    if video {
        return vec![
            Offer::Converted(MpegTs, Length::Chunked),
            Offer::Converted(MpegTs, Length::Open),
            Offer::Converted(MpegTs, Length::Huge),
            Offer::Converted(MpegTsAc3, Length::Chunked),
            Offer::Converted(FragmentedMp4, Length::Chunked),
        ];
    }
    let listed = |c: &Container| formats.name(mime(*c)).is_some();
    let mut containers: Vec<Container> = [L16, Wav, Mp3].into_iter().filter(listed).collect();
    if containers.is_empty() {
        containers.push(Wav);
    }
    let offer = |length| move |&c: &Container| Offer::Converted(c, length);
    let chunked = containers.iter().map(offer(Length::Chunked));
    let others = [Length::Open, Length::Huge].map(|length| offer(length)(&containers[0]));
    chunked.chain(others).collect()
}

/// The type of a converted file.
#[cfg(feature = "ffmpeg")]
fn mime(container: Container) -> &'static str {
    match container {
        Container::MpegTs | Container::MpegTsAc3 => "video/mp2t",
        Container::FragmentedMp4 => "video/mp4",
        Container::L16 => "audio/L16",
        Container::Wav => "audio/wav",
        Container::Mp3 => "audio/mpeg",
        Container::Matroska => "video/x-matroska",
    }
}

/// How the name of a converted file ends.
#[cfg(feature = "ffmpeg")]
fn extension(container: Container) -> &'static str {
    match container {
        Container::MpegTs | Container::MpegTsAc3 => "ts",
        Container::FragmentedMp4 => "mp4",
        Container::L16 => "pcm",
        Container::Wav => "wav",
        Container::Mp3 => "mp3",
        Container::Matroska => "mkv",
    }
}

/// How to convert `contents` for `container`, from `from` on.
#[cfg(feature = "ffmpeg")]
pub fn recipe(contents: &Contents, container: Container, from: Duration) -> Recipe {
    // Players from before 4K show no more than full HD, and ffmpeg cannot take
    // B-frames out of an AVI file. The copy would not say that it has to be
    // turned.
    let copy_video = contents.video.as_ref().is_some_and(|v| {
        v.codec == "h264"
            && eight_bit(&v.pixel_format)
            && v.level <= 42
            && v.width <= 1920
            && v.height <= 1088
            && !v.rotated
            && contents.mime != "video/x-msvideo"
    });
    let copy_audio = contents.audio.as_ref().is_some_and(|a| match container {
        Container::MpegTs | Container::FragmentedMp4 => a.codec == "aac" && a.channels <= 2,
        Container::MpegTsAc3 => a.codec == "ac3",
        Container::Mp3 => a.codec == "mp3",
        _ => false,
    });
    Recipe {
        container,
        copy_video,
        copy_audio,
        from,
    }
}

/// How a resource is described to a renderer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Description {
    /// Its type, by the name that the renderer has for it.
    pub mime: &'static str,
    /// DLNA's parameters, or `*` for none.
    pub features: String,
    pub extension: &'static str,
    /// Headers that say how long it is, where that is not known.
    pub length: &'static [(&'static str, &'static str)],
}

/// The body ends with the connection.
const CLOSE: (&str, &str) = ("Connection", "close");

/// The flags of a file: it can be streamed or fetched in the background, and
/// the renderer may stop reading for a while, which is how it pauses.
const FLAGS: &str = "DLNA.ORG_FLAGS=01700000000000000000000000000000";
/// Those of the screen: it comes as fast as it is made, and neither its
/// beginning nor its end stays where it is.
const LIVE_FLAGS: &str = "DLNA.ORG_FLAGS=8D100000000000000000000000000000";

/// DLNA's parameters for what is `converted` while it is sent. Only the second
/// attempt names a profile: a wrong one is worse than none.
fn features(converted: String, length: Length, profile: Option<&str>) -> String {
    match (length, profile) {
        (Length::Open, Some(profile)) => format!("DLNA.ORG_PN={profile};{converted}"),
        (Length::Open, None) => "*".into(),
        _ => converted,
    }
}

impl Offer {
    /// For the [`Memory`](crate::storage::Memory): `ts chunked`.
    pub fn id(self) -> String {
        match self {
            Offer::File => "file".into(),
            #[cfg(feature = "ffmpeg")]
            Offer::Converted(container, length) => {
                let sound = match container {
                    Container::MpegTsAc3 => " ac3",
                    _ => "",
                };
                format!("{}{sound} {}", extension(container), length.id())
            }
        }
    }

    pub fn describe(self, contents: &Contents, formats: &Formats) -> Description {
        match self {
            // `OP=01`: any range of bytes can be asked for.
            Offer::File => Description {
                mime: formats.best_name(&contents.mime),
                features: format!("DLNA.ORG_OP=01;DLNA.ORG_CI=0;{FLAGS}"),
                extension: contents.extension(),
                length: &[],
            },
            #[cfg(feature = "ffmpeg")]
            Offer::Converted(container, length) => {
                let converted = format!("DLNA.ORG_OP=00;DLNA.ORG_CI=1;{FLAGS}");
                let features = match container {
                    Container::L16 => format!("DLNA.ORG_PN=LPCM;{converted}"),
                    Container::MpegTs => features(converted, length, formats.profile(AAC)),
                    Container::MpegTsAc3 => features(converted, length, formats.profile(AC3)),
                    _ => features(converted, length, None),
                };
                Description {
                    mime: formats.best_name(mime(container)),
                    features,
                    extension: extension(container),
                    length: length.headers(),
                }
            }
        }
    }
}

/// One way to offer the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveForm {
    /// Fragmented MP4 instead of a transport stream.
    pub mp4: bool,
    /// `None`: it has no sound track.
    pub sound: Option<LiveSound>,
    pub length: Length,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveSound {
    Aac,
    /// In a transport stream only.
    Ac3,
}

/// The ways to offer the screen, the best first; `ac3`: that can be made here.
/// Without a sound track the picture is less behind, but some TVs want one:
/// they get silence.
pub fn live_forms(formats: &Formats, sound: bool, ac3: bool) -> Vec<LiveForm> {
    let ts = |sound, length| LiveForm {
        mp4: false,
        sound,
        length,
    };
    let aac = Some(LiveSound::Aac);
    let with_ac3 = ac3.then_some(ts(Some(LiveSound::Ac3), Length::Chunked));
    // One that knows only that may show the picture and be silent otherwise.
    let ac3_first = formats.profile(AC3).is_some() && formats.profile(AAC).is_none();
    let mute = (!sound).then_some(ts(None, Length::Chunked));
    let mut forms: Vec<LiveForm> = mute.into_iter().collect();
    forms.extend(with_ac3.filter(|_| ac3_first));
    forms.extend([Length::Chunked, Length::Open, Length::Huge].map(|length| ts(aac, length)));
    forms.extend(with_ac3.filter(|_| !ac3_first));
    forms.push(LiveForm {
        mp4: true,
        sound: aac,
        length: Length::Chunked,
    });
    forms
}

impl LiveForm {
    fn extension(self) -> &'static str {
        match self.mp4 {
            true => "mp4",
            false => "ts",
        }
    }

    /// For the [`Memory`](crate::storage::Memory): `ts mute chunked`.
    pub fn id(self) -> String {
        let sound = match self.sound {
            None => " mute",
            Some(LiveSound::Aac) => "",
            Some(LiveSound::Ac3) => " ac3",
        };
        format!("{}{sound} {}", self.extension(), self.length.id())
    }

    pub fn describe(self, formats: &Formats) -> Description {
        let (mime, profile) = match self.mp4 {
            true => ("video/mp4", None),
            false => ("video/mp2t", formats.profile(AAC)),
        };
        let live = format!("DLNA.ORG_OP=00;DLNA.ORG_CI=1;{LIVE_FLAGS}");
        Description {
            mime: formats.best_name(mime),
            features: features(live, self.length, profile),
            extension: self.extension(),
            length: self.length.headers(),
        }
    }
}

/// What the renderer shows and fetches, as DIDL-Lite.
pub struct Didl<'a> {
    pub title: &'a str,
    pub url: &'a str,
    pub video: bool,
    pub mime: &'a str,
    pub features: &'a str,
    /// Of a file that is offered as it is.
    pub duration: Option<Duration>,
    pub size: Option<u64>,
}

impl fmt::Display for Didl<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const START: &str = "<DIDL-Lite xmlns=\"urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/\" \
             xmlns:dc=\"http://purl.org/dc/elements/1.1/\" \
             xmlns:upnp=\"urn:schemas-upnp-org:metadata-1-0/upnp/\">\
             <item id=\"1\" parentID=\"0\" restricted=\"1\">";
        let class = match self.video {
            true => "videoItem",
            false => "audioItem.musicTrack",
        };
        write!(
            f,
            "{START}<dc:title>{}</dc:title><upnp:class>object.item.{class}</upnp:class>\
             <res protocolInfo=\"http-get:*:{}:{}\"",
            escape(self.title),
            self.mime,
            self.features
        )?;
        if let Some(duration) = self.duration {
            let millis = duration.subsec_millis();
            write!(f, " duration=\"{}.{millis:03}\"", clock(duration))?;
        }
        if let Some(size) = self.size {
            write!(f, " size=\"{size}\"")?;
        }
        write!(f, ">{}</res></item></DIDL-Lite>", escape(self.url))
    }
}

/// `1:02:03`.
pub fn clock(time: Duration) -> String {
    let secs = time.as_secs();
    format!("{}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60)
}

/// Reads `H+:MM:SS`, `H+:MM:SS.F+` and `H+:MM:SS.F0/F1`; `NOT_IMPLEMENTED` and
/// anything else is no time.
pub fn time(text: &str) -> Option<Duration> {
    let (clock, fraction) = text.split_once('.').unwrap_or((text, ""));
    let parts: Option<Vec<u64>> = clock.split(':').map(|p| p.parse().ok()).collect();
    let [hours, minutes, seconds] = parts?[..] else {
        return None;
    };
    let secs = hours
        .checked_mul(3600)?
        .checked_add(minutes.checked_mul(60)?)?
        .checked_add(seconds)?;
    let fraction = match fraction.split_once('/') {
        Some((n, of)) => n.parse::<f64>().ok()? / of.parse::<f64>().ok()?,
        None => format!("0.{fraction}").parse().unwrap_or(0.0),
    };
    let fraction = Duration::try_from_secs_f64(fraction).ok()?;
    let time = Duration::from_secs(secs).checked_add(fraction)?;
    Some(time).filter(|t| *t < LONGEST)
}

/// Whoever says more than a thousand hours means something else.
const LONGEST: Duration = Duration::from_secs(1000 * 3600);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::fuzz::Rng;
    use crate::media::item::{AudioTrack, VideoTrack};
    use crate::session::contract::film;
    use crate::util::vectors::fixture;

    fn read(name: &str) -> Formats {
        let list = fixture(&format!("dlna/{name}-formats.txt"));
        Formats::parse(&String::from_utf8(list).unwrap())
    }

    /// A file of this type, with H.264 and AAC if it is a video.
    fn contents(mime: &str, video: &str, audio: &str) -> Contents {
        let mut contents = film().contents;
        contents.mime = mime.into();
        contents.video = contents.video.filter(|_| !video.is_empty());
        if let Some(track) = &mut contents.video {
            track.codec = video.into();
        }
        contents.audio.as_mut().unwrap().codec = audio.into();
        contents
    }

    #[test]
    fn lists_of_formats() {
        let list = "http-get:*:video/MP4:DLNA.ORG_PN=A\\,B;x, http-get:*:audio/l16;channels=2;\
             Rate=44100:*,rtsp:*:video/x-matroska:*,garbage,http-get:*,:::,,";
        let formats = Formats::parse(list);
        assert_eq!(formats.0.len(), 2, "{formats:?}");
        assert_eq!(formats.name("video/mp4"), Some("video/mp4"));
        let l16 = Some("audio/L16;rate=44100;channels=2");
        assert_eq!(formats.name("audio/L16"), l16);
        assert_eq!(
            Formats::parse("http-get:*:audio/L16:*").name("audio/L16"),
            l16
        );
        let mono = Formats::parse("http-get:*:audio/L16;rate=44100;channels=1:*");
        assert_eq!(mono.name("audio/L16"), None);
        assert_eq!(formats.name("video/x-matroska"), None);
        assert!(formats.plays("video/") && formats.plays("audio/"));

        let speaker = Formats::parse("http-get:*:audio/mpeg:*");
        assert!(!speaker.plays("video/") && speaker.plays("audio/"));
        let anything = Formats::parse("http-get:*:*:*");
        assert_eq!(anything.name("audio/wav"), Some("audio/wav"));
        // Nobody knows.
        assert!(Formats::default().plays("video/"));

        let times = "http-get:*:video/vnd.dlna.mpeg-tts:DLNA.ORG_PN=AVC_TS_HD";
        assert_eq!(Formats::parse(times).name("video/mp2t"), None);
        let without = Formats::parse(&format!("{times}_ISO"));
        assert_eq!(without.name("video/mp2t"), Some(TS_WITH_TIMES));

        let mut rng = Rng::new(3);
        let seeds = ["kodi", "rygel"].map(|n| fixture(&format!("dlna/{n}-formats.txt")));
        for _ in 0..2_000 {
            let list = rng.mutate_any(&seeds);
            let formats = Formats::parse(&String::from_utf8_lossy(&list));
            formats.suits(&film().contents);
        }
    }

    #[test]
    fn what_plays_as_it_is() {
        let [kodi, rygel, gmediarender] = ["kodi", "rygel", "gmediarender"].map(read);
        let mkv = contents("video/x-matroska", "h264", "ac3");
        let hevc = contents("video/mp4", "hevc", "aac");
        // It says that it plays everything.
        assert!(kodi.suits(&hevc) && kodi.suits(&mkv));
        assert!(gmediarender.suits(&hevc) && gmediarender.suits(&mkv));
        assert!(rygel.suits(&hevc) && rygel.suits(&mkv));
        // What it calls MP4.
        assert_eq!(gmediarender.name("video/mp4"), Some("video/quicktime"));

        let tv = "video/mp4,video/x-mkv,video/webm,video/mpeg,video/avi,audio/mpeg,audio/mp4";
        let tv: Vec<String> = tv.split(',').map(|m| format!("http-get:*:{m}:*")).collect();
        let tv = Formats::parse(&tv.join(","));
        for (mime, video, audio, suits) in [
            ("video/mp4", "h264", "aac", true),
            ("video/mp4", "h264", "eac3", false),
            ("video/mp4", "", "aac", true),
            ("video/x-matroska", "h264", "dts", false),
            ("video/x-matroska", "vp9", "aac", true),
            ("video/x-matroska", "vp8", "aac", false),
            ("video/mp4", "hevc", "dts", false),
            ("video/webm", "vp9", "opus", true),
            ("video/mpeg", "mpeg2video", "mp2", true),
            ("video/x-msvideo", "mpeg4", "mp3", true),
            ("video/mp4", "mpeg4", "aac", false),
            ("audio/mpeg", "", "mp3", true),
            ("audio/mp4", "", "alac", false),
            ("audio/flac", "", "flac", false),
            ("", "h264", "aac", false),
        ] {
            let contents = contents(mime, video, audio);
            assert_eq!(tv.suits(&contents), suits, "{mime} {video} {audio}");
        }
        let mut ten_bit = contents("video/mp4", "h264", "aac");
        ten_bit.video.as_mut().unwrap().pixel_format = "yuv420p10le".into();
        assert!(!tv.suits(&ten_bit));
        // As from Android, which knows little about a file.
        let unknown = Contents {
            mime: "video/mp4".into(),
            video: Some(VideoTrack::default()),
            audio: Some(AudioTrack::default()),
            duration: None,
        };
        assert!(tv.suits(&unknown));
        // Nor does a renderer that sends no list.
        assert!(Formats::default().suits(&unknown));
    }

    #[test]
    fn without_a_converter_there_is_only_the_file() {
        for refused in [false, true] {
            let offers = offers(&film(), &Formats::default(), refused);
            assert_eq!(offers, [Offer::File]);
        }
        let mut unknown = film();
        unknown.contents.mime = String::new();
        assert_eq!(offers(&unknown, &Formats::default(), false), []);
    }

    #[cfg(feature = "ffmpeg")]
    #[test]
    fn forms_of_a_converted_file() {
        let ids = |video, formats: &Formats| -> Vec<String> {
            let offers = converted_forms(video, formats).into_iter();
            offers.map(Offer::id).collect()
        };
        let video = [
            "ts chunked",
            "ts open",
            "ts huge",
            "ts ac3 chunked",
            "mp4 chunked",
        ];
        assert_eq!(ids(true, &read("rygel")), video);
        // The samples as they are, if it takes them.
        let rygel = [
            "pcm chunked",
            "wav chunked",
            "mp3 chunked",
            "pcm open",
            "pcm huge",
        ];
        assert_eq!(ids(false, &read("rygel")), rygel);
        let nothing_known = ["wav chunked", "wav open", "wav huge"];
        assert_eq!(ids(false, &Formats::default()), nothing_known);

        let profiles = "http-get:*:video/vnd.dlna.mpeg-tts:DLNA.ORG_PN=AVC_TS_MP_HD_AAC_MULT5,\
             http-get:*:video/mpeg:DLNA.ORG_PN=AVC_TS_MP_HD_AAC_MULT5_ISO;DLNA.ORG_OP=01";
        let formats = Formats::parse(profiles);
        let describe = |container, length| {
            let offer = Offer::Converted(container, length);
            offer.describe(&film().contents, &formats)
        };
        let converted = format!("DLNA.ORG_OP=00;DLNA.ORG_CI=1;{FLAGS}");
        let ts = describe(Container::MpegTs, Length::Chunked);
        assert_eq!((ts.mime, &ts.features), ("video/mpeg", &converted));
        let named = describe(Container::MpegTs, Length::Open).features;
        let profile = "DLNA.ORG_PN=AVC_TS_MP_HD_AAC_MULT5_ISO";
        assert_eq!(named, format!("{profile};{converted}"));
        assert_eq!(describe(Container::MpegTsAc3, Length::Open).features, "*");
    }

    #[test]
    fn forms_of_the_screen() {
        let ids = |formats: &Formats, sound, ac3| -> Vec<String> {
            let forms = live_forms(formats, sound, ac3).into_iter();
            forms.map(LiveForm::id).collect()
        };
        let any = Formats::default();
        let loud = ["ts chunked", "ts open", "ts huge", "mp4 chunked"];
        assert_eq!(ids(&any, true, false), loud);
        let mute = [&["ts mute chunked"], &loud[..]].concat();
        assert_eq!(ids(&any, false, false), mute);
        assert_eq!(ids(&any, true, true)[3], "ts ac3 chunked");
        let old = "http-get:*:video/mpeg:DLNA.ORG_PN=AVC_TS_MP_HD_AC3_ISO";
        assert_eq!(ids(&Formats::parse(old), true, true)[0], "ts ac3 chunked");

        let formats = Formats::parse(
            "http-get:*:video/mpeg:DLNA.ORG_PN=AVC_TS_MP_HD_AAC_MULT5_ISO,http-get:*:video/x-m4v:*",
        );
        let described: Vec<Description> = live_forms(&formats, true, false)
            .iter()
            .map(|form| form.describe(&formats))
            .collect();
        let live = "DLNA.ORG_OP=00;DLNA.ORG_CI=1;DLNA.ORG_FLAGS=8D100000000000000000000000000000";
        assert_eq!(
            (described[0].mime, &*described[0].features),
            ("video/mpeg", live)
        );
        let named = format!("DLNA.ORG_PN=AVC_TS_MP_HD_AAC_MULT5_ISO;{live}");
        assert_eq!(described[1].features, named);
        assert_eq!(
            (described[2].length.len(), &*described[2].features),
            (2, live)
        );
        assert_eq!(
            (described[3].mime, described[3].extension),
            ("video/x-m4v", "mp4")
        );
    }

    #[cfg(feature = "ffmpeg")]
    #[test]
    fn only_what_has_to_be_is_encoded() {
        let copies = |mime, video, audio, container| {
            let recipe = recipe(&contents(mime, video, audio), container, Duration::ZERO);
            (recipe.copy_video, recipe.copy_audio)
        };
        const MKV: &str = "video/x-matroska";
        assert_eq!(copies(MKV, "h264", "dts", Container::MpegTs), (true, false));
        assert_eq!(copies(MKV, "hevc", "aac", Container::MpegTs), (false, true));
        assert_eq!(
            copies(MKV, "h264", "ac3", Container::MpegTsAc3),
            (true, true)
        );
        let avi = copies("video/x-msvideo", "h264", "mp3", Container::MpegTs);
        assert_eq!(avi, (false, false));
        let mut tall = contents(MKV, "h264", "aac");
        tall.video.as_mut().unwrap().height = 1920;
        assert!(!recipe(&tall, Container::MpegTs, Duration::ZERO).copy_video);
        let mut upright = contents(MKV, "h264", "aac");
        upright.video.as_mut().unwrap().rotated = true;
        assert!(!recipe(&upright, Container::MpegTs, Duration::ZERO).copy_video);
    }

    #[test]
    fn metadata() {
        let didl = Didl {
            title: "Tom & <Jerry>",
            url: "http://10.0.0.1:80/a.mp4",
            video: true,
            mime: "video/mp4",
            features: "DLNA.ORG_OP=01",
            duration: Some(Duration::from_millis(3_723_045)),
            size: Some(12),
        };
        let text = didl.to_string();
        let title = "<dc:title>Tom &amp; &lt;Jerry&gt;</dc:title>";
        assert!(text.contains(title), "{text}");
        let res = "<res protocolInfo=\"http-get:*:video/mp4:DLNA.ORG_OP=01\" \
             duration=\"1:02:03.045\" size=\"12\">http://10.0.0.1:80/a.mp4</res></item>";
        assert!(text.contains(res), "{text}");
        assert!(!text.contains('\n') && !text.contains("  "), "{text}");
        let song = Didl {
            video: false,
            duration: None,
            size: None,
            ..didl
        };
        let class = "<upnp:class>object.item.audioItem.musicTrack</upnp:class>";
        assert!(song.to_string().contains(class));
    }

    #[test]
    fn times() {
        for (text, millis) in [
            ("0:00:00", Some(0)),
            ("00:01:05", Some(65_000)),
            ("0:00:01.250", Some(1_250)),
            ("0:00:01.1/4", Some(1_250)),
            ("123:00:00", Some(442_800_000)),
            ("0:00:01.", Some(1_000)),
            ("0:00:01.x", Some(1_000)),
            ("0:00:01.1/0", None),
            ("NOT_IMPLEMENTED", None),
            ("", None),
            ("1:2", None),
            ("-1:00:00", None),
            ("18446744073709551615:00:00", None),
            ("999:59:59", Some(3_599_999_000)),
            ("0:00:18446744073709551615.99", None),
        ] {
            assert_eq!(time(text).map(|t| t.as_millis()), millis, "{text}");
        }
        assert_eq!(clock(Duration::from_millis(3_723_900)), "1:02:03");
    }
}
