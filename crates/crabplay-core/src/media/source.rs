//! Turns ffmpeg's Matroska output into [`EncodedFrame`]s plus the
//! [`VideoInfo`] / [`AudioInfo`] the sinks need.
//!
//! Timestamps: every track is shifted by the largest CodecDelay so that the
//! first frames land at or after zero, then converted to 90 kHz (video) or
//! sample ticks (audio). Matroska stores 1 ms ticks, too coarse for audio,
//! so audio pts advance by each frame's sample count and only resync to the
//! container timestamp when it drifts by more than one container tick.
//!
//! Sources: RFC 9559 (CodecID, CodecPrivate, CodecDelay); ISO/IEC 14496-15
//! §5.3.3.1.

use std::io::Read;
use std::sync::Arc;

use crate::error::{Error, Result};
use crate::media::h264;
use crate::media::mkv::{Demuxer, Track, TrackType};
pub use crate::types::StreamInfo;
use crate::types::{AudioInfo, EncodedFrame, TrackKind, VideoCodec, VideoInfo, VIDEO_CLOCK_RATE};
use crate::util::ratio::Ratio;

struct Mapped {
    number: u64,
    kind: TrackKind,
    /// Ticks per second of `EncodedFrame::pts`.
    rate: u32,
    codec: Codec,
    next_pts: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Codec {
    H264 { length_size: usize },
    Pcm { bytes_per_frame: usize },
}

pub struct MediaReader<R> {
    demux: Demuxer<R>,
    info: StreamInfo,
    tracks: Vec<Mapped>,
    /// Added to every pts (ns) so codec-delayed tracks start at >= 0.
    origin_ns: i64,
}

impl<R: Read> MediaReader<R> {
    /// Reads the Matroska header. `kinds` are the output tracks in
    /// order (from [`crate::media::ffmpeg::Invocation`]).
    pub fn new(input: R, kinds: &[TrackKind]) -> Result<MediaReader<R>> {
        let demux = Demuxer::new(input)?;
        let assigned = assign(demux.tracks(), kinds)?;
        let mut video = None;
        let mut audio = None;
        let mut tracks = Vec::new();
        for (t, kind) in assigned {
            match kind {
                TrackKind::Video => {
                    let (info, length_size) = video_info(t)?;
                    video = Some(info);
                    tracks.push(Mapped {
                        number: t.number,
                        kind,
                        rate: VIDEO_CLOCK_RATE,
                        codec: Codec::H264 { length_size },
                        next_pts: None,
                    });
                }
                TrackKind::Audio => {
                    let info = audio_info(t)?;
                    tracks.push(Mapped {
                        number: t.number,
                        kind,
                        rate: info.sample_rate,
                        codec: Codec::Pcm {
                            bytes_per_frame: 2 * info.channels as usize,
                        },
                        next_pts: None,
                    });
                    audio = Some(info);
                }
            }
        }
        let video = video.ok_or_else(|| Error::unsupported("media: input has no video track"))?;
        // Only the tracks we read count: an unused track's codec delay
        // must not shift the others.
        let origin_ns = demux
            .tracks()
            .iter()
            .filter(|t| tracks.iter().any(|m| m.number == t.number))
            .map(|t| t.codec_delay_ns.min(10_000_000_000) as i64)
            .max()
            .unwrap_or(0);
        Ok(MediaReader {
            demux,
            info: StreamInfo { video, audio },
            tracks,
            origin_ns,
        })
    }

    pub fn info(&self) -> &StreamInfo {
        &self.info
    }

    /// The next frame of a mapped track; `None` at the end of the stream.
    pub fn next_frame(&mut self) -> Result<Option<EncodedFrame>> {
        loop {
            let Some(f) = self.demux.next_frame()? else {
                return Ok(None);
            };
            let Some(idx) = self.tracks.iter().position(|t| t.number == f.track) else {
                continue;
            };
            let ns = f.pts_ns.saturating_add(self.origin_ns);
            if ns < 0 {
                debug!("dropping frame with negative pts on track {}", f.track);
                continue;
            }
            let scale = self.demux.timestamp_scale();
            let t = &mut self.tracks[idx];
            let measured = ns_to_ticks(ns as u64, t.rate);
            let (pts, keyframe, data) = match t.codec {
                Codec::H264 { length_size } => {
                    let data = to_avcc4(f.data, length_size)?;
                    let idr = h264::is_idr(&data, 4).unwrap_or(false);
                    (measured, f.keyframe && idr, data)
                }
                Codec::Pcm { bytes_per_frame } => {
                    let samples = (f.data.len() / bytes_per_frame) as u64;
                    // One container tick of jitter is expected; more is a
                    // real gap (or overlap) and we follow the container.
                    let tolerance = ns_to_ticks(scale, t.rate) + 1;
                    let pts = match t.next_pts {
                        Some(p) if p.abs_diff(measured) <= tolerance => p,
                        Some(p) => {
                            debug!(
                                "audio track {} resync: expected {} got {} ticks",
                                f.track, p, measured
                            );
                            measured
                        }
                        None => measured,
                    };
                    t.next_pts = Some(pts + samples);
                    (pts, true, f.data)
                }
            };
            return Ok(Some(EncodedFrame {
                track: t.kind,
                pts,
                keyframe,
                data: Arc::from(data),
            }));
        }
    }
}

fn ns_to_ticks(ns: u64, rate: u32) -> u64 {
    // Round to nearest.
    ((ns as u128 * rate as u128 + 500_000_000) / 1_000_000_000) as u64
}

fn assign<'a>(tracks: &'a [Track], kinds: &[TrackKind]) -> Result<Vec<(&'a Track, TrackKind)>> {
    // `-map 0:a:0?` drops the audio outputs when the input has none.
    let audio_less = tracks.len() == 1
        && tracks[0].track_type == TrackType::Video
        && kinds.first() == Some(&TrackKind::Video);
    if audio_less && kinds.len() > 1 {
        warn!("input has no audio; streaming video only");
        return Ok(vec![(&tracks[0], kinds[0])]);
    }
    if tracks.len() != kinds.len() {
        return Err(Error::protocol(format!(
            "media: ffmpeg wrote {} tracks, expected {}",
            tracks.len(),
            kinds.len()
        )));
    }
    tracks
        .iter()
        .zip(kinds)
        .map(|(t, kind)| {
            let ok = matches!(
                (t.track_type, kind),
                (TrackType::Video, TrackKind::Video) | (TrackType::Audio, TrackKind::Audio)
            );
            if ok {
                Ok((t, *kind))
            } else {
                Err(Error::protocol(format!(
                    "media: track {} is {:?}, expected {:?}",
                    t.number, t.track_type, kind
                )))
            }
        })
        .collect()
}

/// Frame rate from a frame duration, snapped to integer and NTSC rates.
pub fn fps_from_duration(ns: u64) -> Option<Ratio> {
    if ns == 0 {
        return None;
    }
    let fps = 1e9 / ns as f64;
    let int = fps.round();
    if int >= 1.0 && (fps - int).abs() < 0.01 {
        return Some(Ratio::integer(int as u32));
    }
    let ntsc = (fps * 1.001).round();
    if ntsc >= 1.0 && (fps - ntsc / 1.001).abs() < 0.01 {
        return Some(Ratio::new(ntsc as u32 * 1000, 1001));
    }
    Ratio::reduced(1_000_000_000, ns)
}

fn video_info(t: &Track) -> Result<(VideoInfo, usize)> {
    match t.codec_id.as_str() {
        "V_MPEG4/ISO/AVC" => {
            let cfg = h264::AvcConfig::parse(&t.codec_private)?;
            let sps = cfg
                .sps
                .first()
                .ok_or_else(|| Error::malformed("media: avcC without SPS"))?;
            let sps = h264::parse_sps(sps)?;
            let fps = sps
                .fps
                .or_else(|| t.default_duration_ns.and_then(fps_from_duration))
                .unwrap_or(Ratio::integer(30));
            let length_size = cfg.length_size as usize;
            // Frames are rewritten to 4-byte lengths; say so in the record.
            let avcc = if length_size == 4 {
                t.codec_private.clone()
            } else {
                h264::AvcConfig {
                    length_size: 4,
                    ..cfg
                }
                .to_bytes()?
            };
            Ok((
                VideoInfo {
                    codec: VideoCodec::H264,
                    width: sps.width,
                    height: sps.height,
                    fps,
                    avcc,
                },
                length_size,
            ))
        }
        other => Err(Error::unsupported(format!(
            "media: unsupported video codec {other}"
        ))),
    }
}

/// Rewrites length prefixes to 4 bytes (a no-op copy for 4).
fn to_avcc4(data: Vec<u8>, length_size: usize) -> Result<Vec<u8>> {
    if length_size == 4 {
        return Ok(data);
    }
    let mut out = Vec::with_capacity(data.len() + 16);
    for nal in h264::avcc_nals(&data, length_size) {
        let nal = nal?;
        out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        out.extend_from_slice(nal);
    }
    Ok(out)
}

fn audio_info(t: &Track) -> Result<AudioInfo> {
    if t.codec_id != "A_PCM/INT/LIT" || t.bit_depth != Some(16) {
        return Err(Error::unsupported(format!(
            "media: unsupported audio codec {}",
            t.codec_id
        )));
    }
    let sample_rate = t.sampling_frequency.unwrap_or(8000.0);
    if !(sample_rate.is_finite() && (1.0..=1_000_000.0).contains(&sample_rate)) {
        return Err(Error::malformed("media: invalid audio sampling frequency"));
    }
    Ok(AudioInfo {
        sample_rate: sample_rate.round() as u32,
        channels: t.channels.unwrap_or(1).max(1),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::vectors;
    use std::time::Duration;

    /// The tracks have to be the ones ffmpeg was asked for.
    #[test]
    fn unexpected_tracks_are_an_error() {
        // H.264, ALAC and Opus.
        let data = vectors::fixture("media/live.mkv");
        let (v, a) = (TrackKind::Video, TrackKind::Audio);
        for (kinds, why) in [
            (&[v][..], "3 tracks, expected 1"),
            (&[v, v, a], "expected Video"),
            (&[v, a, a], "unsupported audio codec A_ALAC"),
        ] {
            let e = MediaReader::new(&data[..], kinds).err().unwrap();
            assert!(e.to_string().contains(why), "{e}");
        }
    }

    /// Runs the real ffmpeg on the fixture with the default test plan.
    #[test]
    fn ffmpeg_encode_roundtrip() {
        use crate::media::ffmpeg::{self, Process, Source};
        let Some((bin, probe)) = ffmpeg::tests::real_ffmpeg() else {
            return;
        };
        let mut plan = ffmpeg::tests::plan();
        plan.video.width = 320;
        plan.video.height = 240;
        plan.video.bitrate_kbps = 500;
        // Resampled from the fixture's 44.1 kHz.
        plan.audio.as_mut().unwrap().sample_rate = 48_000;
        let src = Source::Url {
            url: vectors::path("tests/fixtures/media/live.mkv").into(),
            realtime: false,
            start: Duration::ZERO,
            looped: false,
            mpeg: false,
        };
        let inv = ffmpeg::build(&src, &plan, &probe, "error").unwrap();
        let mut proc = Process::spawn(&bin, &inv.args).unwrap();
        let mut r = MediaReader::new(proc.take_stdout().unwrap(), &inv.tracks).unwrap();
        let info = r.info().clone();
        assert_eq!((info.video.width, info.video.height), (320, 240));
        let pcm = info.audio.as_ref().unwrap();
        assert_eq!((pcm.sample_rate, pcm.channels), (48_000, 2));
        let mut counts = std::collections::HashMap::<TrackKind, Vec<u64>>::new();
        let mut keys = Vec::new();
        let mut pcm_sizes = Vec::new();
        while let Some(fr) = r.next_frame().unwrap() {
            if fr.track == TrackKind::Audio {
                pcm_sizes.push(fr.data.len());
            }
            if fr.track == TrackKind::Video && fr.keyframe {
                keys.push(counts.get(&TrackKind::Video).map_or(0, |v| v.len()));
            }
            counts.entry(fr.track).or_default().push(fr.pts);
        }
        proc.wait().unwrap();
        // Whole 352-sample stereo frames, except possibly the last.
        pcm_sizes.pop();
        assert!(pcm_sizes.iter().all(|&n| n == 352 * 4), "{pcm_sizes:?}");
        let video = &counts[&TrackKind::Video];
        assert_eq!(video.len(), 30);
        assert_eq!(keys, [0]);
        // 90 kHz at 30 fps: 3000 ticks per frame, +-1 ms container rounding.
        assert!(video
            .windows(2)
            .all(|w| w[1] - w[0] >= 2910 && w[1] - w[0] <= 3090));
        assert_eq!(video[0], 0);
        let pcm = &counts[&TrackKind::Audio];
        assert!(pcm[0] < 480, "{}", pcm[0]);
        assert!(pcm.windows(2).all(|w| w[1] - w[0] == 352), "{pcm:?}");
    }

    #[test]
    fn a_simple_decoder_gets_constrained_baseline() {
        use crate::media::ffmpeg::{self, Process, Source};
        let Some((bin, probe)) = ffmpeg::tests::real_ffmpeg() else {
            return;
        };
        let mut plan = ffmpeg::tests::plan();
        plan.video.profile = crate::types::Profile::ConstrainedBaseline;
        let src = Source::TestPattern { clock: false };
        let inv = ffmpeg::build(&src, &plan, &probe, "error").unwrap();
        let mut ffmpeg = Process::spawn(&bin, &inv.args).unwrap();
        let mut r = MediaReader::new(ffmpeg.take_stdout().unwrap(), &inv.tracks).unwrap();
        assert_eq!(r.info().video.avcc[1..3], [66, 0xc0]);
        // And pictures in one piece.
        let frames = std::iter::from_fn(|| r.next_frame().unwrap());
        for frame in frames.filter(|f| f.track == TrackKind::Video).take(5) {
            let slices = h264::avcc_nals(&frame.data, 4)
                .filter(|nal| matches!(nal.as_ref().unwrap()[0] & 0x1f, 1 | 5));
            assert_eq!(slices.count(), 1);
        }
    }

    #[test]
    fn durations() {
        assert_eq!(fps_from_duration(33_333_333), Some(Ratio::integer(30)));
        assert_eq!(fps_from_duration(33_366_667), Some(Ratio::new(30000, 1001)));
        assert_eq!(fps_from_duration(16_683_333), Some(Ratio::new(60000, 1001)));
        assert_eq!(fps_from_duration(40_000_000), Some(Ratio::integer(25)));
        assert_eq!(fps_from_duration(0), None);
    }
}
