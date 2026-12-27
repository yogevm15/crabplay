//! Agreeing with the receiver's mirroring app on the streams: our OFFER says
//! what we can send, its ANSWER what it takes, and where.
//!
//! Sources: openscreen (BSD-3-Clause)
//! `cast/protocol/streaming_session_protocol.md`,
//! `cast/streaming/offer_messages.cc`, `answer_messages.cc`; Chromium
//! (BSD-3-Clause) `components/mirroring/service/`.

use std::num::NonZeroU16;

use serde_json::{json, Value};

use crate::crypto::ring::random_array;
use crate::error::Result;
use crate::media::opus;
use crate::types::{Mode, TrackKind, VIDEO_CLOCK_RATE};
use crate::util::hex;

/// What a receiver that says nothing about itself gets: all of them decode
/// it, and it is what Chrome sends.
pub const FPS: u32 = 30;
pub const MAX_KBPS: u32 = 5_000;
/// For one that asks for more pictures a second.
const MAX_FPS: u32 = 60;
const MAX_KBPS_AT_60: u32 = 8_000;

/// The pictures that are sent. Their shape is that of a TV: not every
/// receiver puts bars around another one.
const SIZES: [(u32, u32); 4] = [(1920, 1080), (1280, 720), (854, 480), (640, 360)];
const RATES: [u32; 5] = [24, 25, 30, 50, 60];

/// High profile, level 4.0: full HD at 30 pictures a second.
const H264: &str = "avc1.640028";

/// A stream that is offered.
#[derive(Clone)]
pub struct Stream {
    pub kind: TrackKind,
    /// Its name in every packet about it.
    pub ssrc: u32,
    pub key: [u8; 16],
    pub iv_mask: [u8; 16],
}

impl Stream {
    /// With keys of its own: frames are counted from 0 in every session, so
    /// a key that is used again would give the same key stream.
    pub fn new(kind: TrackKind) -> Result<Stream> {
        let random = u32::from_be_bytes(random_array()?) % 50_000;
        Ok(Stream {
            kind,
            // As receivers expect them: the lower one is the more important.
            ssrc: match kind {
                TrackKind::Audio => 1 + random,
                TrackKind::Video => 50_001 + random,
            },
            key: random_array()?,
            iv_mask: random_array()?,
        })
    }

    /// Ticks per second in its timestamps.
    pub fn rate(&self) -> u32 {
        match self.kind {
            TrackKind::Audio => opus::SAMPLE_RATE,
            TrackKind::Video => VIDEO_CLOCK_RATE,
        }
    }

    /// Some Android TVs insist on these numbers, whatever the codec is.
    pub fn payload_type(&self) -> u8 {
        match self.kind {
            TrackKind::Audio => 127,
            TrackKind::Video => 96,
        }
    }

    fn describe(&self, index: usize, delay_ms: u32, profile: bool) -> Value {
        let mut stream = json!({
            "index": index,
            "rtpProfile": "cast",
            "rtpPayloadType": self.payload_type(),
            "ssrc": self.ssrc,
            "targetDelay": delay_ms,
            "aesKey": hex::encode(&self.key),
            "aesIvMask": hex::encode(&self.iv_mask),
            "timeBase": format!("1/{}", self.rate()),
            "receiverRtcpEventLog": false,
            "rtpExtensions": ["adaptive_playout_delay"],
        });
        let more = match self.kind {
            TrackKind::Audio => json!({
                "type": "audio_source",
                "codecName": "opus",
                "channels": 2,
                "bitRate": opus::BITRATE,
            }),
            TrackKind::Video => json!({
                "type": "video_source",
                "codecName": "h264",
                "channels": 1,
                "maxFrameRate": FPS.to_string(),
                "maxBitRate": MAX_KBPS * 1000,
                "resolutions": [{"width": SIZES[0].0, "height": SIZES[0].1}],
            }),
        };
        if let (Value::Object(stream), Value::Object(more)) = (&mut stream, more) {
            stream.extend(more);
        }
        if profile && self.kind == TrackKind::Video {
            stream["codecParameter"] = H264.into();
        }
        stream
    }
}

/// The OFFER of `streams`, to be played `delay_ms` after they were captured.
/// `profile`: says which H.264 it is.
pub fn offer(streams: &[Stream], delay_ms: u32, profile: bool) -> Value {
    let streams = streams.iter().enumerate();
    let streams: Vec<Value> = streams
        .map(|(i, s)| s.describe(i, delay_ms, profile))
        .collect();
    json!({"castMode": "mirroring", "supportedStreams": streams})
}

/// What the receiver takes of an offer.
#[derive(Debug, PartialEq, Eq)]
pub struct Answer {
    /// Where it waits for all of it.
    pub port: NonZeroU16,
    /// The streams it chose, by their place in the offer.
    pub chosen: Vec<usize>,
    /// Limits that few receivers name.
    pub max_size: (u32, u32),
    pub max_fps: u32,
    pub max_kbps: u32,
}

impl Answer {
    /// Reads the message; the error is what the receiver says is wrong.
    pub fn parse(message: &Value) -> Result<Answer, String> {
        let answer = &message["answer"];
        let port = answer["udpPort"].as_u64();
        let port = port.and_then(|p| NonZeroU16::new(u16::try_from(p).ok()?));
        let (Some(port), Some("ok")) = (port, message["result"].as_str()) else {
            let error = &message["error"];
            return Err(format!("{} {}", error["code"], error["description"]));
        };
        let chosen = answer["sendIndexes"].as_array();
        let chosen = chosen.into_iter().flatten();
        let limits = &answer["constraints"]["video"];
        let number = |v: &Value| u32::try_from(v.as_u64()?).ok();
        let size = &limits["maxDimensions"];
        let max_fps = rate(&size["frameRate"]).map_or(FPS, |fps| fps.clamp(RATES[0], MAX_FPS));
        let max_kbps = if max_fps > FPS {
            MAX_KBPS_AT_60
        } else {
            MAX_KBPS
        };
        let limit = number(&limits["maxBitRate"]).filter(|&bits| bits > 0);
        Ok(Answer {
            port,
            chosen: chosen.filter_map(|i| Some(number(i)? as usize)).collect(),
            max_size: (
                number(&size["width"]).unwrap_or(SIZES[0].0),
                number(&size["height"]).unwrap_or(SIZES[0].1),
            ),
            max_fps,
            max_kbps: limit.map_or(max_kbps, |bits| max_kbps.min(bits / 1000)),
        })
    }

    /// The pictures to send, the largest first.
    pub fn modes(&self) -> Vec<Mode> {
        modes(self.max_size, self.max_fps)
    }
}

/// The pictures of at most this size and rate, the largest first.
pub fn modes(max_size: (u32, u32), max_fps: u32) -> Vec<Mode> {
    let sizes = SIZES
        .iter()
        .filter(|(w, h)| *w <= max_size.0 && *h <= max_size.1);
    sizes
        .flat_map(|&(width, height)| {
            let rates = RATES.iter().filter(move |&&fps| fps <= max_fps);
            rates.map(move |&fps| Mode { width, height, fps })
        })
        .collect()
}

/// A frame rate: a number, or a text such as `60` or `30000/1001`.
fn rate(v: &Value) -> Option<u32> {
    let text = v.as_str().map(str::to_owned);
    let text = text.or_else(|| Some(v.as_f64()?.to_string()))?;
    let mut parts = text.splitn(2, '/').map(|p| p.trim().parse::<f64>());
    let (num, den) = (parts.next()?.ok()?, parts.next().unwrap_or(Ok(1.0)).ok()?);
    let fps = (num / den).round();
    (fps >= 1.0 && fps.is_finite()).then_some(fps as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_offer_has_what_receivers_insist_on() {
        let streams = [TrackKind::Audio, TrackKind::Video].map(|k| Stream::new(k).unwrap());
        let offer = offer(&streams, 120, true);
        assert_eq!(offer["castMode"], "mirroring");
        let (audio, video) = (&offer["supportedStreams"][0], &offer["supportedStreams"][1]);
        for (index, stream) in [audio, video].into_iter().enumerate() {
            assert_eq!(stream["index"], index);
            assert_eq!(stream["targetDelay"], 120);
            for key in ["aesKey", "aesIvMask"] {
                assert_eq!(stream[key].as_str().unwrap().len(), 32);
            }
            assert_ne!(stream["aesKey"], stream["aesIvMask"]);
        }
        assert_ne!(audio["aesKey"], video["aesKey"]);
        assert_eq!(
            (&audio["codecName"], &audio["timeBase"]),
            (&"opus".into(), &"1/48000".into())
        );
        assert_eq!(audio["channels"], 2);
        assert_eq!(
            (&video["codecName"], &video["timeBase"]),
            (&"h264".into(), &"1/90000".into())
        );
        assert_eq!(video["codecParameter"], "avc1.640028");
        assert_eq!(video["maxFrameRate"], "30");
        let plain = super::offer(&streams, 120, false);
        assert_eq!(
            plain["supportedStreams"][1].get("codecParameter"),
            None,
            "{plain}"
        );
    }

    #[test]
    fn most_answers_say_nothing_about_the_receiver() {
        let message = json!({
            "type": "ANSWER", "seqNum": 1, "result": "ok",
            "answer": {"udpPort": 2344, "sendIndexes": [1, 0], "ssrcs": [2, 1]},
        });
        let answer = Answer::parse(&message).unwrap();
        assert_eq!((answer.port.get(), &*answer.chosen), (2344, &[1, 0][..]));
        assert_eq!((answer.max_fps, answer.max_kbps), (30, 5_000));
        let modes = answer.modes();
        let (width, height) = (modes[0].width, modes[0].height);
        assert_eq!((width, height), (1920, 1080));
        assert!(modes.iter().all(|m| m.fps <= 30), "{modes:?}");
    }

    #[test]
    fn some_answers_name_limits() {
        let answer = |dimensions: Value, bits: Value| {
            let video = json!({"maxDimensions": dimensions, "maxBitRate": bits});
            let message = json!({
                "result": "ok",
                "answer": {"udpPort": 1, "constraints": {"video": video}},
            });
            let answer = Answer::parse(&message).unwrap();
            let largest = answer.modes().first().map(|m| (m.width, m.height));
            (largest, answer.max_fps, answer.max_kbps)
        };
        let size = |w, h, fps: Value| json!({"width": w, "height": h, "frameRate": fps});
        let hd = Some((1920, 1080));
        for (dimensions, bits, expected) in [
            (size(1920, 1080, "60".into()), json!(null), (hd, 60, 8_000)),
            (
                size(3840, 2160, "60000/1001".into()),
                json!(20_000_000),
                (hd, 60, 8_000),
            ),
            (
                size(1280, 800, json!(30)),
                json!(3_000_000),
                (Some((1280, 720)), 30, 3_000),
            ),
            (size(100, 100, json!("?")), json!(-1), (None, 30, 5_000)),
            (json!([]), json!("x"), (hd, 30, 5_000)),
            (size(1920, 1080, "1/0".into()), json!(0), (hd, 30, 5_000)),
        ] {
            assert_eq!(answer(dimensions.clone(), bits), expected, "{dimensions}");
        }
    }

    #[test]
    fn a_refusal_says_why() {
        let message = json!({"result": "error", "error": {"code": 10092, "description": "no"}});
        assert_eq!(Answer::parse(&message).unwrap_err(), r#"10092 "no""#);
        for message in [
            json!(null),
            json!({"result": "ok"}),
            json!({"result": "ok", "answer": {"udpPort": 0}}),
            json!({"result": "ok", "answer": {"udpPort": 65536}}),
        ] {
            assert!(Answer::parse(&message).is_err(), "{message}");
        }
    }
}
