//! The `wfd_*` parameters: what a receiver says it takes, and what we choose
//! of it.
//!
//! Source: Miracast Specification 2.3, §6.1 (syntax) and Tables 28 to 38
//! (profiles, levels, picture formats, sound formats).

use crate::error::{Error, Result};
use crate::media::ts::Sound;
use crate::types::{Mode, VideoInfo};

/// The bits of the H.264 profiles. We only send Constrained Baseline, which
/// every decoder reads. "Constrained High" of Miracast is no real use: it is
/// without CABAC, which encoders use in what they call High.
const BASELINE: u32 = 1;
const HIGH: u32 = 2;

/// A picture format of the CEA table.
struct Format {
    /// Its bit in the receiver's list.
    bit: u32,
    mode: Mode,
    level: Level,
}

/// The H.264 level that a format needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Level {
    /// Its bit in `wfd_video_formats`.
    bit: u32,
    /// As H.264 writes it.
    idc: u8,
}

const fn format(bit: u32, (width, height): (u32, u32), fps: u32, level: u8) -> Format {
    let level = Level {
        bit: match level {
            31 => 0x01,
            32 => 0x02,
            40 => 0x04,
            _ => 0x10,
        },
        idc: level,
    };
    let mode = Mode { width, height, fps };
    Format { bit, mode, level }
}

/// Those that we send: progressive ones with square pixels. Every receiver
/// with a screen takes the first one.
const FORMATS: [Format; 11] = [
    format(0, (640, 480), 60, 31),
    format(15, (1280, 720), 24, 31),
    format(10, (1280, 720), 25, 31),
    format(5, (1280, 720), 30, 31),
    format(11, (1280, 720), 50, 32),
    format(6, (1280, 720), 60, 32),
    format(16, (1920, 1080), 24, 40),
    format(12, (1920, 1080), 25, 40),
    format(7, (1920, 1080), 30, 40),
    format(13, (1920, 1080), 50, 42),
    format(8, (1920, 1080), 60, 42),
];

/// What the receiver answered to our questions (M3).
#[derive(Debug)]
pub struct Offer {
    /// The bit of the H.264 profile to announce.
    profile: u32,
    /// The highest level that it decodes, as a bit.
    level: u32,
    /// The bits of the picture formats that it shows.
    formats: u32,
    /// The best sound it takes.
    pub sound: Option<Sound>,
    /// Where it wants the stream, unless its SETUP says something else.
    pub port: u16,
    /// The same in its own words. The number after the port looks like one
    /// for RTCP but is none, so it goes back as it came.
    ports: String,
}

/// What we ask the receiver about.
pub const QUESTIONS: &str = "wfd_video_formats\r\nwfd_audio_codecs\r\nwfd_client_rtp_ports\r\n";

/// The value of `name` in a list of parameters.
fn value<'a>(body: &'a str, name: &str) -> Option<&'a str> {
    body.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        let found = key.trim().eq_ignore_ascii_case(name);
        found.then(|| value.trim())
    })
}

fn hex(field: Option<&str>) -> Option<u32> {
    u32::from_str_radix(field?, 16).ok()
}

impl Offer {
    pub fn parse(body: &str) -> Result<Offer> {
        // `native preferred`, then for each profile: `profile level cea vesa
        // handheld ...`, with commas between them.
        let formats = value(body, "wfd_video_formats").unwrap_or("none");
        let mut best: Option<[u32; 3]> = None;
        for (i, entry) in formats.split(',').enumerate() {
            let mut fields = entry.split_whitespace().skip(if i == 0 { 2 } else { 0 });
            let mut next = || hex(fields.next());
            let (Some(profile), Some(level), Some(cea)) = (next(), next(), next()) else {
                continue;
            };
            if profile & BASELINE != 0 {
                best = Some([BASELINE, level, cea]);
            } else {
                best.get_or_insert([HIGH, level, cea]);
            }
        }
        let [profile, level, formats] =
            best.ok_or_else(|| Error::unsupported("the receiver takes no picture"))?;

        // LPCM comes first: some receivers list AAC and stay silent with it.
        let codecs = value(body, "wfd_audio_codecs").unwrap_or("none");
        let takes = |name: &str, bit: u32| {
            codecs.split(',').any(|codec| {
                let mut fields = codec.split_whitespace();
                fields.next().is_some_and(|f| f.eq_ignore_ascii_case(name))
                    && hex(fields.next()).is_some_and(|modes| modes & bit != 0)
            })
        };
        let sound = if takes("LPCM", 2) {
            Some(Sound::Lpcm)
        } else {
            takes("AAC", 1).then_some(Sound::Aac)
        };

        // `RTP/AVP/UDP;unicast 1028 0 mode=play`
        let ports = value(body, "wfd_client_rtp_ports").unwrap_or_default();
        let port = ports.split_whitespace().nth(1);
        let port = port.and_then(|p| p.parse().ok()).filter(|&p| p != 0);
        Ok(Offer {
            profile,
            level,
            formats,
            sound,
            port: port.ok_or_else(|| Error::protocol("the receiver names no port"))?,
            ports: ports.to_owned(),
        })
    }

    fn formats(&self) -> impl Iterator<Item = &'static Format> + '_ {
        let taken = |f: &&Format| self.formats >> f.bit & 1 == 1 && f.level.bit <= self.level;
        FORMATS.iter().filter(taken)
    }

    /// The pictures that it takes and we can send.
    pub fn modes(&self) -> Vec<Mode> {
        self.formats().map(|f| f.mode).collect()
    }

    /// The parameters for this stream (M4), which the receiver finds at
    /// `url`, and the H.264 level that they promise.
    pub fn choose(
        &self,
        video: &VideoInfo,
        sound: Option<Sound>,
        url: &str,
    ) -> Result<(String, u8)> {
        let same_size = |f: &&Format| (f.mode.width, f.mode.height) == (video.width, video.height);
        let fps = |f: &&Format| (f64::from(f.mode.fps) - video.fps.as_f64()).abs();
        let format = self
            .formats()
            .filter(same_size)
            .min_by(|a, b| fps(a).total_cmp(&fps(b)))
            .ok_or_else(|| {
                let (w, h) = (video.width, video.height);
                Error::unsupported(format!("the receiver takes no picture of {w}x{h}"))
            })?;
        let sound = match sound {
            Some(Sound::Lpcm) => "wfd_audio_codecs: LPCM 00000002 00\r\n",
            Some(Sound::Aac) => "wfd_audio_codecs: AAC 00000001 00\r\n",
            None => "",
        };
        let body = format!(
            "wfd_video_formats: 00 00 {:02X} {:02X} {:08X} 00000000 00000000 00 0000 0000 00 \
             none none\r\n\
             {sound}\
             wfd_presentation_URL: {url} none\r\n\
             wfd_client_rtp_ports: {}\r\n",
            self.profile,
            format.level.bit,
            1 << format.bit,
            self.ports,
        );
        Ok((body, format.level.idc))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::VideoCodec;
    use crate::util::ratio::Ratio;

    const PORTS: &str = "wfd_client_rtp_ports: RTP/AVP/UDP;unicast 1028 0 mode=play\r\n";

    fn offer(video: &str, audio: &str) -> Result<Offer> {
        let body = format!("wfd_video_formats: {video}\r\nwfd_audio_codecs: {audio}\r\n{PORTS}");
        Offer::parse(&body)
    }

    /// The sizes as `1080p60`.
    fn modes(offer: &Offer) -> Vec<String> {
        let name = |m: Mode| format!("{}p{}", m.height, m.fps);
        offer.modes().into_iter().map(name).collect()
    }

    fn video(width: u32, height: u32, fps: Ratio) -> VideoInfo {
        VideoInfo {
            codec: VideoCodec::H264,
            width,
            height,
            fps,
            avcc: Vec::new(),
        }
    }

    const EVERYTHING: [&str; 11] = [
        "480p60", "720p24", "720p25", "720p30", "720p50", "720p60", "1080p24", "1080p25",
        "1080p30", "1080p50", "1080p60",
    ];

    /// What real receivers and other projects' sinks answer.
    #[test]
    fn answers_of_receivers() {
        let lpcm = "LPCM 00000003 00, AAC 0000000F 00";
        // Intel's sink: the high profile comes first.
        let intel = "40 00 02 10 0001FFFF 1FFFFFFF 00000FFF 00 0000 0000 00 none none, \
                     01 10 0001FFFF 1FFFFFFF 00000FFF 00 0000 0000 00 none none";
        let intel = offer(intel, lpcm).unwrap();
        assert_eq!(modes(&intel), EVERYTHING);
        assert_eq!((intel.profile, intel.port), (BASELINE, 1028));
        assert_eq!(intel.sound, Some(Sound::Lpcm));

        // A Hisense TV: AAC only.
        let hisense = "00 01 01 08 000000A0 05155555 00000555 00 0000 0000 13 none none";
        let hisense = offer(hisense, "AAC 00000007 00").unwrap();
        assert_eq!(modes(&hisense), ["720p30", "1080p30"]);
        assert_eq!(hisense.sound, Some(Sound::Aac));

        // The least there is, and no sound.
        let least = "00 00 01 01 00000001 00000000 00000000 00 0000 0000 00 none none";
        let least = offer(least, "none").unwrap();
        assert_eq!(modes(&least), ["480p60"]);
        assert_eq!(least.sound, None);

        // lazycast: only the high profile, and no 1080p60.
        let high = "00 00 02 10 0001FEFF 3FFFFFFF 00000FFF 00 0000 0000 00 none none";
        let high = offer(high, "LPCM 00000002 00, AAC 00000001 00").unwrap();
        assert_eq!(modes(&high), EVERYTHING[..10]);
        assert_eq!(high.profile, HIGH);

        // The level counts, not only the list.
        let level = "00 00 01 02 0001FFFF 00000000 00000000 00 0000 0000 00 none none";
        assert_eq!(modes(&offer(level, "none").unwrap()), EVERYTHING[..6]);
    }

    #[test]
    fn only_what_is_there_is_taken() {
        // Names in any case, bare line feeds, no line about sound.
        let body = "WFD_Client_RTP_Ports:RTP/AVP/UDP;unicast 19000 19001 mode=play\n\
                    WFD_Video_Formats: 00 00 01 01 00000021 0 0 00 0000 0000 00 none none\n";
        let offer = Offer::parse(body).unwrap();
        assert_eq!((offer.port, offer.sound), (19_000, None));

        let formats = "wfd_video_formats: 00 00 01 01 00000001 0 0 00 0000 0000 00 none none\r\n";
        for bad in [
            "",
            PORTS,
            formats,
            &format!("wfd_video_formats: none\r\n{PORTS}"),
            &format!("wfd_video_formats: 00 00 xx 01 1\r\n{PORTS}"),
            &format!("wfd_video_formats: 00\r\n{PORTS}"),
            &format!("{formats}wfd_client_rtp_ports: RTP/AVP/UDP;unicast 0 0 mode=play"),
            &format!("{formats}wfd_client_rtp_ports: RTP/AVP/UDP;unicast 99999"),
            &format!("{formats}wfd_client_rtp_ports: none"),
        ] {
            assert!(Offer::parse(bad).is_err(), "{bad}");
        }
        // A mode of LPCM that not everybody has: 44.1 kHz.
        let only = |codecs| super::Offer::parse(&format!("{formats}{PORTS}{codecs}"));
        let lpcm = only("wfd_audio_codecs: LPCM 00000001 00").unwrap();
        assert_eq!(lpcm.sound, None);
    }

    #[test]
    fn chooses_the_format_of_the_stream() {
        let formats = "00 00 02 10 0001FFFF 0 0 00 0000 0000 00 none none, \
                       01 10 0001FFFF 0 0 00 0000 0000 00 none none";
        let offer = offer(formats, "LPCM 00000002 00").unwrap();
        let url = "rtsp://192.168.1.5/wfd1.0/streamid=0";
        let choose = |w, h, fps| offer.choose(&video(w, h, fps), Some(Sound::Lpcm), url);
        let (body, level) = choose(1280, 720, Ratio::integer(30)).unwrap();
        assert_eq!(level, 31);
        assert_eq!(
            body,
            "wfd_video_formats: 00 00 01 01 00000020 00000000 00000000 00 0000 0000 00 none none\r\n\
             wfd_audio_codecs: LPCM 00000002 00\r\n\
             wfd_presentation_URL: rtsp://192.168.1.5/wfd1.0/streamid=0 none\r\n\
             wfd_client_rtp_ports: RTP/AVP/UDP;unicast 1028 0 mode=play\r\n"
        );
        let (body, level) = choose(1920, 1080, Ratio::new(60_000, 1001)).unwrap();
        assert!(body.starts_with("wfd_video_formats: 00 00 01 10 00000100 "));
        assert_eq!(level, 42);
        assert!(choose(1920, 1200, Ratio::integer(60)).is_err());

        let silent = offer.choose(&video(640, 480, Ratio::integer(60)), None, url);
        assert!(!silent.unwrap().0.contains("audio"));
    }
}
