//! How [`FakeCast`](super::fake::FakeCast) shows a screen, over a network that
//! tests can make as bad as they like. Its mirroring app takes both streams as
//! openscreen's receiver does, and its player an MP4 file without an end.

use std::collections::{BTreeMap, VecDeque};
use std::io::{Read, Write};
use std::net::{TcpStream, UdpSocket};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::fake::Shared;
use super::offer::Stream;
use super::{rtcp, rtp};
use crate::media::h264::is_idr;
use crate::media::opus;
use crate::session::contract::Arrival;
use crate::types::TrackKind;
use crate::util::hex;

/// The queue of a slow network: what would wait longer is lost.
const NETWORK_QUEUE: Duration = Duration::from_millis(250);
/// How often it asks for what is missing, and says something at all.
const ASK: Duration = Duration::from_millis(30);
const TALK: Duration = Duration::from_millis(500);
/// How many frames it keeps.
const FRAMES: u32 = 120;

/// The network to the receiver. Tests change it while it is used.
#[derive(Default)]
pub struct Network {
    /// Bytes a second; 0: any number.
    pub rate: usize,
    /// Loses one of so many packets; 0: none.
    pub loses: u32,
    pub down: bool,
    /// Nothing comes back.
    pub mute: bool,
}

/// What the app showed and played.
#[derive(Default)]
pub struct Shown {
    pub pictures: Vec<Arrival>,
    /// The H.264 and the PCM, if a test wants them.
    pub recorded: Option<(Vec<u8>, Vec<i16>)>,
    pub sound: Duration,
    /// The packets that came more than once.
    pub repeated: u32,
    pub keyframes: u32,
    /// It says that it needs a key frame until it gets one.
    pub picture_lost: bool,
    /// When the first sound that is not silence is due.
    pub onset: Option<Instant>,
}

/// Agrees to an OFFER: returns the answer, and shows what comes.
pub fn answer(shared: &Arc<Shared>, message: &Value) -> Value {
    let refuse = |code: u32, why: &str| {
        json!({
            "type": "ANSWER",
            "seqNum": message["seqNum"],
            "result": "error",
            "error": {"code": code, "description": why},
        })
    };
    let offered = message["offer"]["supportedStreams"].as_array().unwrap();
    let mut state = shared.lock();
    state.log.push("OFFER".into());
    let mut streams = Vec::new();
    for (index, offer) in offered.iter().enumerate() {
        assert_eq!(offer["index"], index);
        assert_eq!(offer["rtpProfile"], "cast");
        let video = offer["type"] == "video_source";
        let profile = offer["codecParameter"].as_str();
        if profile.is_some_and(|p| !p.starts_with("avc1.") || state.refuses_profile) {
            return refuse(2, "codecParameter");
        }
        let expected = match video {
            true => ("h264", "1/90000", 96, 50_001..=100_000),
            false => ("opus", "1/48000", 127, 1..=50_000),
        };
        let (codec, base, payload_type, ssrcs) = expected;
        assert_eq!(offer["codecName"], codec);
        assert_eq!(offer["timeBase"], base);
        assert_eq!(offer["rtpPayloadType"], payload_type);
        let ssrc = offer["ssrc"].as_u64().unwrap() as u32;
        assert!(ssrcs.contains(&ssrc), "{ssrc}");
        let key = |name: &str| {
            let text = offer[name].as_str().unwrap();
            <[u8; 16]>::try_from(hex::decode(text).unwrap()).unwrap()
        };
        let stream = Stream {
            kind: if video {
                TrackKind::Video
            } else {
                TrackKind::Audio
            },
            ssrc,
            key: key("aesKey"),
            iv_mask: key("aesIvMask"),
        };
        if state.keys.contains(&stream.key) {
            state.complaints.push("a key was used before".into());
        }
        state.keys.push(stream.key);
        let taken = if video {
            !state.refuses_picture
        } else {
            !state.refuses_sound
        };
        if taken {
            let delay = Duration::from_millis(offer["targetDelay"].as_u64().unwrap());
            streams.push((index, Incoming::new(stream, delay)));
        }
    }
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    socket.set_nonblocking(true).unwrap();
    let port = socket.local_addr().unwrap().port();
    // Its own order.
    let indexes: Vec<usize> = streams.iter().rev().map(|(i, _)| *i).collect();
    let ssrcs: Vec<u32> = streams
        .iter()
        .rev()
        .map(|(_, s)| s.stream.ssrc + 1)
        .collect();
    let mut answer = json!({"udpPort": port, "sendIndexes": indexes, "ssrcs": ssrcs});
    if let Some(limits) = &state.limits {
        answer["constraints"] = limits.clone();
    }
    let app = state.session();
    drop(state);
    let shared = shared.clone();
    let streams = streams.into_iter().map(|(_, s)| s).collect();
    std::thread::spawn(move || {
        let watched = shared.clone();
        let run = std::thread::spawn(move || run(&shared, &socket, streams, app));
        if run.join().is_err() {
            watched.complain("see the panic above".into());
        }
    });
    json!({"type": "ANSWER", "seqNum": message["seqNum"], "result": "ok", "answer": answer})
}

fn run(shared: &Arc<Shared>, socket: &UdpSocket, mut streams: Vec<Incoming>, app: Option<String>) {
    let mut buf = [0; 2048];
    // What the network carries, and when each packet comes out of it.
    let mut queue = VecDeque::<(Instant, Vec<u8>)>::new();
    let mut free = Instant::now();
    let mut count = 0;
    while !shared.stop.requested() {
        {
            let state = shared.lock();
            if state.vanished || state.session() != app {
                return;
            }
        }
        while let Ok((n, from)) = socket.recv_from(&mut buf) {
            socket.connect(from).unwrap();
            assert!(n <= 1472);
            let state = shared.lock();
            let network = &state.network;
            count += 1;
            if network.down || (network.loses > 0 && count % network.loses == 0) {
                continue;
            }
            let now = Instant::now();
            let mut at = now;
            if let Some(rate) = u32::try_from(network.rate).ok().filter(|&rate| rate > 0) {
                at = free.max(now) + Duration::from_secs(1) * n as u32 / rate;
                if at - now > NETWORK_QUEUE {
                    continue;
                }
                free = at;
            }
            queue.push_back((at, buf[..n].to_vec()));
        }
        while queue.front().is_some_and(|(at, _)| *at <= Instant::now()) {
            let (_, packet) = queue.pop_front().unwrap();
            for stream in &mut streams {
                stream.receive(&packet, shared);
            }
        }
        for stream in &mut streams {
            let said = stream.talk(shared);
            let state = shared.lock();
            if let Some(packet) = said.filter(|_| !state.network.mute && !state.network.down) {
                let _ = socket.send(&packet);
            }
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// A frame that comes in.
#[derive(Default)]
struct Partial {
    keyframe: bool,
    timestamp: u32,
    packets: Vec<Option<Vec<u8>>>,
}

impl Partial {
    fn is_complete(&self) -> bool {
        self.packets.iter().all(Option::is_some)
    }
}

struct Incoming {
    stream: Stream,
    delay: Duration,
    frames: BTreeMap<u32, Partial>,
    /// How many frames were shown or skipped.
    done: u32,
    /// The last report: its NTP time and timestamp, and when it came.
    report: Option<(u64, u32, Instant)>,
    /// It has something to say.
    news: bool,
    talked: Instant,
    last: Option<u32>,
    decoder: opus::tests::Decoder,
}

impl Incoming {
    fn new(stream: Stream, delay: Duration) -> Incoming {
        Incoming {
            stream,
            delay,
            frames: BTreeMap::new(),
            done: 0,
            report: None,
            news: false,
            talked: Instant::now(),
            last: None,
            decoder: opus::tests::Decoder::new(),
        }
    }

    fn receive(&mut self, packet: &[u8], shared: &Shared) {
        let word = |at: usize| u32::from_be_bytes(packet[at..at + 4].try_into().unwrap());
        assert_eq!(packet[0], 0x80);
        if packet[1] == 200 {
            if word(4) == self.stream.ssrc {
                assert_eq!(packet.len(), 28);
                let ntp = u64::from(word(8)) << 32 | u64::from(word(12));
                self.report = Some((ntp, word(16), Instant::now()));
                self.news = true;
            }
            return;
        }
        if word(8) != self.stream.ssrc {
            return;
        }
        if self.report.is_none() {
            // It could not say when to show it.
            let state = shared.lock();
            let perfect = state.network.loses == 0 && state.network.rate == 0;
            drop(state);
            if perfect {
                shared.complain("a frame before the first report".into());
            }
            return;
        }
        assert_eq!(packet[1] & 0x7f, self.stream.payload_type());
        // It says what it builds on, and has no extensions.
        assert_eq!(packet[12] & 0x7f, 0x40);
        let keyframe = packet[12] & 0x80 != 0;
        let ahead = packet[13].wrapping_sub(self.done as u8);
        if u32::from(ahead) >= FRAMES {
            shared.lock().shown.repeated += 1;
            return;
        }
        let id = self.done + u32::from(ahead);
        let number = usize::from(u16::from_be_bytes([packet[14], packet[15]]));
        let count = usize::from(u16::from_be_bytes([packet[16], packet[17]])) + 1;
        assert_eq!(packet[1] & 0x80 != 0, number + 1 == count);
        assert_eq!(
            packet[18],
            if keyframe { id } else { id.wrapping_sub(1) } as u8
        );
        let frame = self.frames.entry(id).or_insert_with(|| Partial {
            keyframe,
            timestamp: word(4),
            packets: vec![None; count],
        });
        assert_eq!((frame.packets.len(), frame.timestamp), (count, word(4)));
        if frame.packets[number]
            .replace(packet[19..].to_vec())
            .is_some()
        {
            shared.lock().shown.repeated += 1;
        }
        self.advance(shared);
    }

    /// Our time for a timestamp, and the delay.
    fn due(&self, timestamp: u32) -> Instant {
        let (ntp, reported, _) = self.report.unwrap();
        let secs =
            f64::from(timestamp.wrapping_sub(reported) as i32) / f64::from(self.stream.rate());
        let now = Instant::now();
        let ahead = secs + (ntp as i64 - rtcp::ntp(now) as i64) as f64 / 2f64.powi(32);
        let ahead = ahead + self.delay.as_secs_f64();
        match ahead {
            0.0.. => now + Duration::from_secs_f64(ahead),
            _ => now - Duration::from_secs_f64(-ahead),
        }
    }

    /// Shows what is complete, and skips to a key frame when it is too late
    /// for what is not.
    fn advance(&mut self, shared: &Shared) {
        loop {
            let Some((&id, frame)) = self.frames.iter().find(|(_, f)| f.is_complete()) else {
                return;
            };
            if id != self.done {
                let mut later = self.frames.iter();
                let key = later.find(|(_, f)| f.is_complete() && f.keyframe);
                let Some((&key, frame)) = key else { return };
                let late = Instant::now() + ASK > self.due(frame.timestamp);
                let first = self.frames.first_key_value().map(|(_, f)| f.timestamp);
                let late = late || first.is_some_and(|t| Instant::now() > self.due(t));
                if !late {
                    return;
                }
                self.frames = self.frames.split_off(&key);
                self.done = key;
                continue;
            }
            assert!(id > 0 || frame.keyframe);
            let frame = self.frames.remove(&id).unwrap();
            self.done += 1;
            self.news = true;
            self.show(id, frame, shared);
        }
    }

    fn show(&mut self, id: u32, frame: Partial, shared: &Shared) {
        let mut data: Vec<u8> = frame.packets.into_iter().flatten().flatten().collect();
        rtp::crypt(&self.stream, id, &mut data);
        let due = self.due(frame.timestamp);
        let mut state = shared.lock();
        let shown = &mut state.shown;
        match self.stream.kind {
            TrackKind::Video => {
                assert!(data.starts_with(&[0, 0, 0, 1, 9]), "{:?}", &data[..5]);
                assert!(!frame.keyframe || data[10] == 0x67, "no SPS");
                assert!(self.last.is_none_or(|last| frame.timestamp > last));
                shown.keyframes += u32::from(frame.keyframe);
                shown.picture_lost &= !frame.keyframe;
                shown.pictures.push(Arrival {
                    at: Instant::now(),
                    due,
                    bytes: data.len(),
                });
                if let Some((video, _)) = &mut shown.recorded {
                    video.extend(&data);
                }
            }
            TrackKind::Audio => {
                let pcm = self.decoder.decode(&data);
                if let Some((_, sound)) = &mut shown.recorded {
                    sound.extend(&pcm);
                }
                // Not the silence that the sink makes up.
                if pcm.iter().any(|&s| s != 0) {
                    shown.sound += Duration::from_millis(10);
                    shown.onset.get_or_insert(due);
                }
                // Without a gap, but for what it skipped.
                let step = self.last.map(|last| frame.timestamp - last);
                assert!(step.is_none_or(|step| step.is_multiple_of(480)), "{step:?}");
            }
        }
        self.last = Some(frame.timestamp);
    }

    /// What it says about the stream, if it is time to.
    fn talk(&mut self, shared: &Shared) -> Option<Vec<u8>> {
        self.advance(shared);
        let missing = !self.frames.is_empty();
        let since = self.talked.elapsed();
        let due = self.news || since > TALK || (missing && since > ASK);
        let (ntp, _, came) = self.report.filter(|_| due)?;
        self.news = false;
        self.talked = Instant::now();
        let (mut lost, mut complete) = (Vec::new(), Vec::new());
        let last = self
            .frames
            .last_key_value()
            .map_or(self.done, |(id, _)| *id);
        for id in (self.done..last + u32::from(missing)).take(60) {
            let Some(frame) = self.frames.get(&id) else {
                lost.push((id as u8, rtp::ALL, 0));
                continue;
            };
            if frame.is_complete() {
                complete.push(id + 1 - self.done);
            }
            for (number, packet) in frame.packets.iter().enumerate() {
                if packet.is_none() && lost.len() < 200 {
                    lost.push((id as u8, number as u16, 0));
                }
            }
        }
        let since = (came.elapsed().as_secs_f64() * 65536.0) as u32;
        let video = self.stream.kind == TrackKind::Video;
        Some(rtcp::tests::write(
            self.stream.ssrc,
            Instant::now(),
            Some(((ntp >> 16) as u32, since)),
            (self.done as u8).wrapping_sub(1),
            &lost,
            &complete,
            video && shared.lock().shown.picture_lost,
        ))
    }
}

/// Plays the film without an end that a LOAD is about, as long as it is the
/// one to play.
pub fn play_film(shared: &Arc<Shared>, media: &Value) {
    let url = media["contentId"].as_str().unwrap().to_owned();
    assert_eq!(media["contentType"], "video/mp4");
    let shared = shared.clone();
    std::thread::spawn(move || {
        let watched = shared.clone();
        if std::thread::spawn(move || film(&shared, &url))
            .join()
            .is_err()
        {
            watched.complain("see the panic above".into());
        }
    });
}

fn film(shared: &Shared, url: &str) {
    let (host, path) = url
        .strip_prefix("http://")
        .unwrap()
        .split_once('/')
        .unwrap();
    let app = shared.lock().session();
    let mut socket = TcpStream::connect(host).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_millis(20)))
        .unwrap();
    let small = socket2::SockRef::from(&socket).set_recv_buffer_size(32 << 10);
    small.unwrap();
    write!(socket, "GET /{path} HTTP/1.1\r\n\r\n").unwrap();
    let mut data = Vec::new();
    let mut head = None;
    // The track and time of the fragment that comes, and when 0 was.
    let mut fragment = (0, 0);
    let mut zero = None;
    // When the sound goes on.
    let mut next_sound = None;
    let mut buf = [0; 16 << 10];
    loop {
        let rate = {
            let state = shared.lock();
            if shared.stop.requested() || state.vanished || state.session() != app {
                return;
            }
            state.network.rate
        };
        let room = if rate > 0 {
            (rate / 50).clamp(1, buf.len())
        } else {
            buf.len()
        };
        match socket.read(&mut buf[..room]) {
            Ok(0) => return,
            Ok(n) => data.extend(&buf[..n]),
            Err(e) if super::channel::is_timeout(&e) => {}
            Err(_) => return,
        }
        if rate > 0 {
            std::thread::sleep(Duration::from_millis(20));
        }
        if head.is_none() {
            let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") else {
                continue;
            };
            let text = String::from_utf8(data.drain(..end + 4).collect()).unwrap();
            assert!(text.starts_with("HTTP/1.1 200 "), "{text}");
            assert!(text.contains("Content-Type: video/mp4\r\n"), "{text}");
            assert!(!text.contains("\nContent-Length:"), "{text}");
            head = Some(text);
        }
        while let Some(size) = data
            .first_chunk()
            .map(|len| u32::from_be_bytes(*len) as usize)
        {
            let Some(part) = data.get(..size) else { break };
            let after = |name: &[u8; 4]| {
                let at = part.windows(4).position(|w| w == name).unwrap() + 8;
                &part[at..]
            };
            match &part[4..8] {
                b"moof" => {
                    let time = u64::from_be_bytes(after(b"tfdt")[..8].try_into().unwrap());
                    fragment = (after(b"tfhd")[3], time);
                }
                b"mdat" => {
                    let mut state = shared.lock();
                    let first = zero.is_none();
                    let (track, time) = fragment;
                    if track == 2 && next_sound.replace(time + 1024).is_some_and(|n| n != time) {
                        state
                            .complaints
                            .push(format!("a hole in the sound before {time}"));
                    }
                    let time = match track {
                        1 => crate::util::time::ticks_to_duration(time, 90_000),
                        _ => crate::util::time::ticks_to_duration(time, 48_000),
                    };
                    let now = Instant::now();
                    let zero = *zero.get_or_insert(now - time);
                    match track {
                        1 => {
                            let keyframe = is_idr(&part[8..], 4).unwrap();
                            assert!(!first || keyframe, "no key frame");
                            state.shown.pictures.push(Arrival {
                                at: now,
                                // A second or so later.
                                due: zero + time + Duration::from_secs(1),
                                bytes: size,
                            });
                        }
                        // Silence takes next to nothing.
                        2 if size > 40 => {
                            state.shown.sound += Duration::from_secs(1024) / 48_000;
                        }
                        _ => {}
                    }
                    if first {
                        // It collects a little before it begins.
                        state.play_live(time.saturating_sub(Duration::from_secs(2)));
                    }
                }
                _ => {}
            }
            if let Some((file, _)) = &mut shared.lock().shown.recorded {
                file.extend(part);
            }
            data.drain(..size);
        }
    }
}
