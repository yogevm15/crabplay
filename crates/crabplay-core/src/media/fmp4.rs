//! Fragmented MP4 with H.264 and AAC-LC, for what Google Cast plays from a
//! URL: HLS segments, or one stream that goes on for as long as it is read.
//!
//! A fragment depends on nothing that was written before it, so that the
//! receiver can jump: any fragment after the initialization segment plays.
//!
//! Video times are in 90 kHz ticks, those of sound count samples.
//!
//! Sources: ISO/IEC 14496-12 §4.3 (ftyp), §8 (moov, moof and what is in
//! them), §8.16.2 (styp), §12.1.4 (pasp); ISO/IEC 14496-15 §5.4.2 (avc1);
//! ISO/IEC 14496-14 §5.6 (mp4a, esds); ISO/IEC 14496-1 §7.2.6 (descriptors).

use crate::types::{VideoInfo, VIDEO_CLOCK_RATE};
use crate::util::bytes::Writer;
use crate::util::ratio::Ratio;

const VIDEO: u32 = 1;
const SOUND: u32 = 2;

/// Samples per channel of an AAC-LC frame.
const SOUND_FRAME: u32 = 1024;

/// Sample flags: needs no other sample, or does.
const KEYFRAME: u32 = 0x0200_0000;
const NO_KEYFRAME: u32 = 0x0101_0000;

/// An AAC-LC track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoundInfo {
    pub sample_rate: u32,
    pub channels: u8,
    /// The AudioSpecificConfig.
    pub config: Vec<u8>,
}

/// The pictures of a fragment, the first of them a keyframe unless the
/// fragment before is sure to have been read.
#[derive(Debug, Clone, Copy)]
pub struct Pictures<'a> {
    /// In decoding order.
    pub frames: &'a [Picture<'a>],
    /// When the next fragment begins, or is expected to.
    pub end: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct Picture<'a> {
    /// When it is shown.
    pub pts: u64,
    pub keyframe: bool,
    /// The access unit, with NAL lengths as the `avcC` record says.
    pub data: &'a [u8],
}

/// The sound of a fragment, without gaps.
#[derive(Debug, Clone, Copy)]
pub struct SoundFrames<'a> {
    pub pts: u64,
    /// Without ADTS headers.
    pub frames: &'a [&'a [u8]],
}

/// Which tracks a file has, and how they are encoded.
pub struct Muxer {
    video: Option<VideoInfo>,
    /// The width of a pixel by its height.
    pixels: Ratio,
    sound: Option<SoundInfo>,
    /// The video track counts from this much later on, so that no picture
    /// has to be shown before it is decoded. An edit list takes it back.
    delay: u64,
}

impl Muxer {
    /// `reordered` is how many pictures can come before one that is shown
    /// earlier (ffprobe's `has_b_frames`): 0 without B-frames.
    pub fn new(video: Option<VideoInfo>, sound: Option<SoundInfo>, reordered: u32) -> Muxer {
        let delay = video.as_ref().map_or(0, |v| {
            let ticks = u64::from(reordered) * u64::from(VIDEO_CLOCK_RATE);
            (ticks * u64::from(v.fps.den)).div_ceil(u64::from(v.fps.num.max(1)))
        });
        Muxer {
            video,
            pixels: Ratio::integer(1),
            sound,
            delay,
        }
    }

    /// For video whose pixels are not square, but this wide by this high.
    #[cfg(feature = "ffmpeg")]
    pub fn with_pixels(self, pixels: Ratio) -> Muxer {
        Muxer { pixels, ..self }
    }

    /// The initialization segment.
    pub fn init(&self) -> Vec<u8> {
        let mut w = Writer::new();
        // The brand iso6 knows everything that the fragments use.
        put_box(&mut w, b"ftyp", |w| {
            w.bytes(b"iso6").u32_be(0).bytes(b"iso6mp41");
        });
        put_box(&mut w, b"moov", |w| {
            put_box(w, b"mvhd", |w| {
                // Version, creation, modification, timescale, duration.
                w.zeros(12).u32_be(1000).u32_be(0);
                // Speed and volume 1.0.
                w.u32_be(0x0001_0000).u16_be(0x0100).zeros(10);
                put_matrix(w);
                w.zeros(24).u32_be(SOUND + 1);
            });
            if let Some(video) = &self.video {
                put_track(w, VIDEO, VIDEO_CLOCK_RATE, Some((video, self.delay)), |w| {
                    put_avc1(w, video, self.pixels);
                });
            }
            if let Some(sound) = &self.sound {
                put_track(w, SOUND, sound.sample_rate, None, |w| put_mp4a(w, sound));
            }
            put_box(w, b"mvex", |w| {
                let tracks = [
                    self.video.as_ref().map(|_| (VIDEO, 0, 0)),
                    self.sound.as_ref().map(|_| (SOUND, SOUND_FRAME, KEYFRAME)),
                ];
                for (track, duration, flags) in tracks.into_iter().flatten() {
                    put_box(w, b"trex", |w| {
                        w.u32_be(0).u32_be(track).u32_be(1);
                        w.u32_be(duration).u32_be(0).u32_be(flags);
                    });
                }
            });
        });
        w.into_vec()
    }

    /// A media segment of one fragment. `sequence` goes up from fragment to
    /// fragment, by one or more.
    pub fn fragment(
        &self,
        sequence: u32,
        video: Option<Pictures<'_>>,
        sound: Option<SoundFrames<'_>>,
    ) -> Vec<u8> {
        let pictures = video.map_or(&[][..], |v| v.frames);
        let sounds = sound.map_or(&[][..], |s| s.frames);
        let picture_bytes: usize = pictures.iter().map(|p| p.data.len()).sum();
        let mut w = Writer::new();
        put_box(&mut w, b"styp", |w| {
            w.bytes(b"msdh").u32_be(0).bytes(b"msdhiso6");
        });
        let moof = w.len();
        // Where each track's data offset goes, and its place in the data.
        let mut offsets = Vec::new();
        put_box(&mut w, b"moof", |w| {
            put_box(w, b"mfhd", |w| {
                w.u32_be(0).u32_be(sequence);
            });
            if let Some(video) = video {
                put_box(w, b"traf", |w| {
                    offsets.push((put_pictures(w, video, self.delay), 0));
                });
            }
            if let Some(sound) = sound {
                put_box(w, b"traf", |w| {
                    offsets.push((put_sound(w, sound), picture_bytes));
                });
            }
        });
        let data = w.len() - moof + 8;
        for (position, place) in offsets {
            w.patch(position, &((data + place) as u32).to_be_bytes());
        }
        put_box(&mut w, b"mdat", |w| {
            let pictures = pictures.iter().map(|p| p.data);
            for data in pictures.chain(sounds.iter().copied()) {
                w.bytes(data);
            }
        });
        w.into_vec()
    }
}

/// Returns where the data offset goes, as [`put_sound`] does.
fn put_pictures(w: &mut Writer, video: Pictures<'_>, delay: u64) -> usize {
    // When to decode them is not known, but any times will do that go up
    // from picture to picture: the sorted times of showing.
    let mut times: Vec<u64> = video.frames.iter().map(|p| p.pts).collect();
    times.sort_unstable();
    put_fragment_start(w, VIDEO, times.first().copied().unwrap_or(video.end));
    let ends = times.iter().skip(1).chain([&video.end]);
    let mut offset = 0;
    put_box(w, b"trun", |w| {
        // Each sample has a duration, size, flags and composition offset,
        // which is signed in version 1.
        w.u32_be(0x0100_0f01).u32_be(video.frames.len() as u32);
        offset = w.len();
        w.u32_be(0);
        for ((picture, dts), end) in video.frames.iter().zip(&times).zip(ends) {
            w.u32_be(end.saturating_sub(*dts) as u32);
            w.u32_be(picture.data.len() as u32);
            w.u32_be([NO_KEYFRAME, KEYFRAME][usize::from(picture.keyframe)]);
            w.u32_be((picture.pts + delay).wrapping_sub(*dts) as u32);
        }
    });
    offset
}

fn put_sound(w: &mut Writer, sound: SoundFrames<'_>) -> usize {
    put_fragment_start(w, SOUND, sound.pts);
    let mut offset = 0;
    put_box(w, b"trun", |w| {
        // Samples only have a size: the rest is in the `trex` box.
        w.u32_be(0x0000_0201).u32_be(sound.frames.len() as u32);
        offset = w.len();
        w.u32_be(0);
        for frame in sound.frames {
            w.u32_be(frame.len() as u32);
        }
    });
    offset
}

fn put_fragment_start(w: &mut Writer, track: u32, dts: u64) {
    put_box(w, b"tfhd", |w| {
        // Offsets count from the `moof` box.
        w.u32_be(0x0002_0000).u32_be(track);
    });
    put_box(w, b"tfdt", |w| {
        w.u32_be(0x0100_0000).u64_be(dts);
    });
}

fn put_track(
    w: &mut Writer,
    track: u32,
    timescale: u32,
    video: Option<(&VideoInfo, u64)>,
    sample_entry: impl FnOnce(&mut Writer),
) {
    let (width, height) = video.map_or((0, 0), |(v, _)| (v.width as u16, v.height as u16));
    put_box(w, b"trak", |w| {
        put_box(w, b"tkhd", |w| {
            // Enabled, in the movie and its preview; no times.
            w.u32_be(7).zeros(8).u32_be(track).zeros(8);
            w.zeros(12).u16_be(if video.is_some() { 0 } else { 0x0100 });
            w.zeros(2);
            put_matrix(w);
            // 16.16 fixed point.
            w.u16_be(width).u16_be(0).u16_be(height).u16_be(0);
        });
        if let Some((_, delay @ 1..)) = video {
            put_box(w, b"edts", |w| {
                put_box(w, b"elst", |w| {
                    // All of the track, from there on, at speed 1.0.
                    w.u32_be(0).u32_be(1);
                    w.u32_be(0).u32_be(delay as u32).u32_be(0x0001_0000);
                });
            });
        }
        put_box(w, b"mdia", |w| {
            put_box(w, b"mdhd", |w| {
                // The language is "und".
                w.zeros(12).u32_be(timescale).u32_be(0).u32_be(0x55c4_0000);
            });
            put_box(w, b"hdlr", |w| {
                let kind = if video.is_some() { b"vide" } else { b"soun" };
                w.zeros(8).bytes(kind).zeros(13);
            });
            put_box(w, b"minf", |w| {
                if video.is_some() {
                    put_box(w, b"vmhd", |w| {
                        w.u32_be(1).zeros(8);
                    });
                } else {
                    put_box(w, b"smhd", |w| {
                        w.zeros(8);
                    });
                }
                put_box(w, b"dinf", |w| {
                    put_box(w, b"dref", |w| {
                        w.u32_be(0).u32_be(1);
                        // The data is in this file.
                        put_box(w, b"url ", |w| {
                            w.u32_be(1);
                        });
                    });
                });
                put_box(w, b"stbl", |w| {
                    put_box(w, b"stsd", |w| {
                        w.u32_be(0).u32_be(1);
                        sample_entry(w);
                    });
                    // Samples are only in the fragments.
                    for (kind, size) in [(b"stts", 8), (b"stsc", 8), (b"stsz", 12), (b"stco", 8)] {
                        put_box(w, kind, |w| {
                            w.zeros(size);
                        });
                    }
                });
            });
        });
    });
}

fn put_avc1(w: &mut Writer, video: &VideoInfo, pixels: Ratio) {
    put_box(w, b"avc1", |w| {
        w.zeros(6).u16_be(1).zeros(16);
        w.u16_be(video.width as u16).u16_be(video.height as u16);
        // 72 dpi, one frame per sample, no name of the encoder, 24 bits.
        w.u32_be(0x0048_0000).u32_be(0x0048_0000).u32_be(0);
        w.u16_be(1).zeros(32).u16_be(24).u16_be(0xffff);
        put_box(w, b"avcC", |w| {
            w.bytes(&video.avcc);
        });
        put_box(w, b"pasp", |w| {
            w.u32_be(pixels.num).u32_be(pixels.den);
        });
    });
}

fn put_mp4a(w: &mut Writer, sound: &SoundInfo) {
    put_box(w, b"mp4a", |w| {
        w.zeros(6).u16_be(1).zeros(8);
        w.u16_be(u16::from(sound.channels)).u16_be(16).zeros(4);
        // 16.16 fixed point; what does not fit is in the configuration.
        w.u16_be(u16::try_from(sound.sample_rate).unwrap_or(0))
            .u16_be(0);
        put_box(w, b"esds", |w| {
            let mut decoder = Writer::new();
            // MPEG-4 audio, an audio stream, no buffer size and bitrates.
            decoder.u8(0x40).u8(0x15).zeros(11);
            put_descriptor(&mut decoder, 0x05, &sound.config);
            let mut stream = Writer::new();
            stream.zeros(3);
            put_descriptor(&mut stream, 0x04, &decoder.into_vec());
            put_descriptor(&mut stream, 0x06, &[0x02]);
            w.u32_be(0);
            put_descriptor(w, 0x03, &stream.into_vec());
        });
    });
}

fn put_descriptor(w: &mut Writer, tag: u8, content: &[u8]) {
    w.u8(tag);
    // Seven bits a byte, as many bytes as it is usually written with.
    let len = content.len();
    for shift in [21, 14, 7] {
        w.u8((len >> shift) as u8 | 0x80);
    }
    w.u8(len as u8 & 0x7f).bytes(content);
}

/// The transformation that changes nothing.
fn put_matrix(w: &mut Writer) {
    for value in [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        w.u32_be(value);
    }
}

fn put_box(w: &mut Writer, kind: &[u8; 4], content: impl FnOnce(&mut Writer)) {
    let start = w.len();
    w.u32_be(0).bytes(kind);
    content(w);
    let size = (w.len() - start) as u32;
    w.patch(start, &size.to_be_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::VideoCodec;

    fn sound_info() -> SoundInfo {
        SoundInfo {
            sample_rate: 48_000,
            channels: 2,
            config: vec![0x11, 0x90],
        }
    }

    /// The boxes in `data`, which has to consist of whole ones.
    fn boxes(mut data: &[u8]) -> Vec<(&[u8], &[u8])> {
        let mut boxes = Vec::new();
        while !data.is_empty() {
            let size = u32::from_be_bytes(data[..4].try_into().unwrap()) as usize;
            let (this, rest) = data.split_at(size);
            boxes.push((&this[4..8], &this[8..]));
            data = rest;
        }
        boxes
    }

    fn find<'a>(data: &'a [u8], path: &[&[u8; 4]]) -> Vec<&'a [u8]> {
        path.iter().fold(vec![data], |found, kind| {
            let inside = found.into_iter().flat_map(boxes);
            inside.filter(|b| b.0 == *kind).map(|b| b.1).collect()
        })
    }

    fn video_info(avcc: Vec<u8>) -> VideoInfo {
        VideoInfo {
            codec: VideoCodec::H264,
            width: 640,
            height: 360,
            fps: Ratio::integer(25),
            avcc,
        }
    }

    #[test]
    fn a_fragment_says_where_its_data_is() {
        let picture = |pts, keyframe, data| Picture {
            pts,
            keyframe,
            data,
        };
        // Shown in the order 1 3 2, at a time that needs more than 32 bits.
        const T: u64 = 1 << 33;
        let frames = [
            picture(T, true, &b"one"[..]),
            picture(T + 200, false, b"three"),
            picture(T + 90, false, b"two"),
        ];
        let video = Pictures {
            frames: &frames,
            end: T + 330,
        };
        let sound = SoundFrames {
            pts: 7,
            frames: &[b"la", b"lala"],
        };
        let muxer = Muxer::new(Some(video_info(Vec::new())), Some(sound_info()), 1);
        let data = muxer.fragment(9, Some(video), Some(sound));
        let kinds: Vec<&[u8]> = boxes(&data).iter().map(|b| b.0).collect();
        assert_eq!(kinds, [b"styp", b"moof", b"mdat"]);
        assert_eq!(find(&data, &[b"moof", b"mfhd"])[0][4..], [0, 0, 0, 9]);
        let times = find(&data, &[b"moof", b"traf", b"tfdt"]);
        assert_eq!(times[0][4..], T.to_be_bytes());
        assert_eq!(times[1][4..], 7u64.to_be_bytes());

        let moof = data.windows(4).position(|w| w == b"moof").unwrap() - 4;
        let runs: Vec<Vec<u32>> = find(&data, &[b"moof", b"traf", b"trun"])
            .iter()
            .map(|run| run.chunks(4))
            .map(|run| run.map(|n| u32::from_be_bytes(n.try_into().unwrap())))
            .map(Iterator::collect)
            .collect();
        assert_eq!(runs[0][1], 3);
        assert!(data[moof + runs[0][2] as usize..].starts_with(b"onethreetwo"));
        assert_eq!(runs[0][3..7], [90, 3, KEYFRAME, 3600]);
        assert_eq!(runs[0][7..11], [110, 5, NO_KEYFRAME, 3710]);
        assert_eq!(runs[0][11..], [130, 3, NO_KEYFRAME, 3490]);
        assert!(data[moof + runs[1][2] as usize..].ends_with(b"lalala"));
        assert_eq!(runs[1][3..], [2, 4]);
    }

    /// ffmpeg finds every frame at its time and decodes them all, from the
    /// start and from any other fragment.
    #[test]
    #[cfg(feature = "ffmpeg")]
    fn ffmpeg_reads_it() {
        use crate::media::{aac, oracle, ts};
        const START: u64 = 90_000;
        // Keyframes every 25 pictures, and B-frames that refer to others.
        let options = ["-g", "25", "-bf", "3", "-b_strategy", "0"];
        let Some((config, frames)) = oracle::h264(&options) else {
            return;
        };
        assert!(frames.windows(2).any(|f| f[0].timestamp > f[1].timestamp));
        let pcm = oracle::chord(48_000, 188 * aac::FRAME);
        let mut encoder = aac::Encoder::new(48_000).unwrap();
        let sound: Vec<Vec<u8>> = pcm
            .chunks(2 * aac::FRAME)
            .filter_map(|pcm| encoder.encode(48_000, pcm).unwrap())
            .map(|(_, frame)| frame[7..].to_vec())
            .collect();
        let sound: Vec<&[u8]> = sound.iter().map(Vec::as_slice).collect();

        let video = video_info(config.to_bytes().unwrap());
        let muxer = Muxer::new(Some(video), Some(sound_info()), 2);
        let init = muxer.init();
        let (mut segments, mut expected, mut plain) = (Vec::new(), Vec::new(), Vec::new());
        for (i, (frames, sound)) in frames.chunks(25).zip(sound.chunks(47)).enumerate() {
            let pictures: Vec<Picture<'_>> = frames
                .iter()
                .map(|f| Picture {
                    // It came in milliseconds.
                    pts: START + f.timestamp as u64 * 90,
                    keyframe: f.keyframe,
                    data: &f.data,
                })
                .collect();
            let video = Pictures {
                frames: &pictures,
                end: START + (i as u64 + 1) * 90_000,
            };
            let sound = SoundFrames {
                pts: (i * 47 * aac::FRAME) as u64,
                frames: sound,
            };
            segments.push(muxer.fragment(i as u32 + 1, Some(video), Some(sound)));
            let video = pictures.iter().map(|p| (0, p.pts, p.keyframe));
            let times = (sound.pts..).step_by(aac::FRAME).take(sound.frames.len());
            let mut packets: Vec<_> = video.chain(times.map(|pts| (1, pts, true))).collect();
            packets.sort_unstable();
            expected.push(packets);
            for frame in frames {
                ts::annex_b(&frame.data, &config, &mut plain).unwrap();
            }
        }
        assert_eq!(segments.len(), 4);
        for (segment, expected) in segments.iter().zip(&expected) {
            let alone = [&init[..], segment].concat();
            assert_eq!(&oracle::packets(&alone), expected);
        }
        let file = [init, segments.concat()].concat();
        let mut expected = expected.concat();
        expected.sort_unstable();
        assert_eq!(oracle::packets(&file), expected);

        let pictures = "-map 0:v -fps_mode passthrough -f rawvideo -";
        let decoded = oracle::read_back("ffmpeg", &file, pictures);
        assert_eq!(decoded.len(), 100 * 640 * 360 * 3 / 2);
        assert!(decoded == oracle::read_back("ffmpeg", &plain, pictures));
        let decoded = oracle::read_back("ffmpeg", &file, "-map 0:a -f s16le -");
        assert_eq!(decoded.len() / 4, sound.len() * aac::FRAME);
    }

    /// Music, and a live stream with a fragment for each frame.
    #[test]
    #[cfg(feature = "ffmpeg")]
    fn one_track_is_enough() {
        use crate::media::{aac, ffmpeg::tests::real_ffmpeg, oracle};
        if real_ffmpeg().is_none() {
            return;
        }
        let pcm = oracle::chord(48_000, 47 * aac::FRAME);
        let mut encoder = aac::Encoder::new(48_000).unwrap();
        let muxer = Muxer::new(None, Some(sound_info()), 0);
        let mut file = muxer.init();
        let mut expected = Vec::new();
        for (i, pcm) in pcm.chunks(2 * aac::FRAME).enumerate() {
            let frame = encoder.encode((i * 1024) as u64, pcm).unwrap();
            if let Some((pts, frame)) = frame {
                let frames = &[&frame[7..]];
                file.extend(muxer.fragment(i as u32, None, Some(SoundFrames { pts, frames })));
                expected.push((0, pts, true));
            }
        }
        assert_eq!(oracle::packets(&file), expected);
        let decoded = oracle::read_back("ffmpeg", &file, "-f s16le -");
        let decoded = decoded.chunks(2).map(|b| i16::from_le_bytes([b[0], b[1]]));
        let decoded: Vec<i16> = decoded.collect();
        assert_eq!(decoded.len(), expected.len() * 2 * aac::FRAME);
        // The first frame lacks the one before it, which would begin before 0.
        let from = 2 * aac::FRAME;
        assert!(oracle::snr(&pcm[from..], &decoded[from..]) > 25.0);
    }
}
