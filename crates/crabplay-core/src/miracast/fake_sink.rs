//! A fake receiver for loop tests (test-only): it waits for an invitation,
//! connects to the sender, asks for the stream and takes it apart.

use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use super::rtp::Wire;
use super::rtsp::{take_message, Message};
use super::MiracastSink;
use crate::ctx::Ctx;
use crate::error::Result;
use crate::media::ts::PACKET;
use crate::net::direct::{DirectGroup, DirectLink};
use crate::net::http::{Request, Response};
use crate::net::target::Target;
use crate::session::contract::{Arrival, Screen};
use crate::storage::Storage;
use crate::types::{Protocol, Sink, Wish};

const TARGET: &str = "rtsp://localhost/wfd1.0";
const VIDEO: u16 = 0x1011;
const SOUND: u16 = 0x1100;

/// How the fake behaves.
#[derive(Debug, Clone)]
pub struct Behaviour {
    pub video: &'static str,
    pub audio: &'static str,
    /// Knows only the invitation of the Miracast specification, and closes
    /// that connection once it has connected.
    pub alliance: bool,
    /// Hangs up on every invitation.
    pub hangs_up: bool,
    /// Its user declines.
    pub declines: bool,
    /// Never connects.
    pub hesitates: bool,
    /// Its first connection to the sender says nothing.
    pub stumbles: bool,
    /// Sends no `Session` headers and no ports with SETUP.
    pub terse: bool,
    pub refuses_format: bool,
}

impl Default for Behaviour {
    fn default() -> Behaviour {
        Behaviour {
            video: "40 00 01 10 0001FFFF 1FFFFFFF 00000FFF 00 0000 0000 00 none none",
            audio: "LPCM 00000003 00, AAC 00000001 00",
            alliance: false,
            hangs_up: false,
            declines: false,
            hesitates: false,
            stumbles: false,
            terse: false,
            refuses_format: false,
        }
    }
}

/// A picture, or a frame of the sound.
#[derive(Debug, Clone)]
pub struct Unit {
    pub at: Instant,
    pub pts: u64,
    pub data: Vec<u8>,
}

#[derive(Debug, Default)]
pub struct Recorded {
    /// The sender's requests: `CSeq method body`.
    pub requests: Vec<String>,
    /// The transport stream.
    pub stream: Vec<u8>,
    /// The timestamps of the RTP packets.
    pub times: Vec<u32>,
    /// Packets that are missing between others.
    pub lost: u32,
    pub pictures: Vec<Unit>,
    pub sound: Vec<Unit>,
    /// The least that a time of the stream was behind our clock, in ticks:
    /// the packets that took no time to arrive.
    offset: Option<i64>,
    /// The sender said that the projection is over, or left the Wi-Fi Direct
    /// group.
    pub stopped: bool,
}

struct State {
    behaviour: Behaviour,
    recorded: Mutex<Recorded>,
    /// What to ask the sender next: `method body`, or to `hang up`.
    wishes: Mutex<VecDeque<&'static str>>,
    /// Bumped by `vanish`: older sessions say no more.
    generation: AtomicUsize,
    /// Bytes per second of the network; 0: any number.
    rate: Arc<AtomicUsize>,
    epoch: Instant,
}

pub struct FakeSink {
    pub addr: SocketAddr,
    state: Arc<State>,
}

impl FakeSink {
    pub fn start(behaviour: Behaviour) -> FakeSink {
        crate::util::timer::raise_resolution();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(State {
            behaviour,
            recorded: Mutex::default(),
            wishes: Mutex::default(),
            generation: AtomicUsize::new(0),
            rate: Arc::default(),
            epoch: Instant::now(),
        });
        let accept = state.clone();
        thread::spawn(move || {
            for invitation in listener.incoming().flatten() {
                let state = accept.clone();
                thread::spawn(move || {
                    let _ = invited(invitation, &state);
                });
            }
        });
        FakeSink { addr, state }
    }

    pub fn tv() -> FakeSink {
        FakeSink::start(Behaviour::default())
    }

    pub fn recorded(&self) -> MutexGuard<'_, Recorded> {
        self.state.recorded.lock().unwrap()
    }

    /// Has it send a request: `method body`, or `hang up`.
    pub fn ask(&self, request: &'static str) {
        self.state.wishes.lock().unwrap().push_back(request);
    }

    pub fn target(&self) -> Target {
        Target {
            protocol: Protocol::Miracast,
            addr: self.addr,
            receiver: None,
        }
    }

    /// The way to it by Wi-Fi Direct, in the fast band.
    pub fn link(&self) -> FakeLink {
        FakeLink {
            state: self.state.clone(),
            mhz: 5180,
        }
    }

    pub fn open(&self, wish: &Wish, ctx: &Ctx) -> Result<Box<dyn Sink>> {
        self.open_at(&self.target(), wish, ctx)
    }

    pub fn open_at(&self, target: &Target, wish: &Wish, ctx: &Ctx) -> Result<Box<dyn Sink>> {
        let rate = self.state.rate.clone();
        let plug = move |socket| -> Box<dyn Wire> {
            Box::new(Network {
                socket,
                rate,
                free: Mutex::new(Instant::now()),
            })
        };
        let sink = MiracastSink::connect(target, wish, ctx, Box::new(plug))?;
        Ok(Box::new(sink))
    }
}

impl Screen for FakeSink {
    fn connect(&self, wish: &Wish) -> Result<Box<dyn Sink>> {
        self.open(wish, &Ctx::new(Storage::memory()))
    }

    fn slow_down(&self, rate: usize) {
        self.state.rate.store(rate, Ordering::Relaxed);
    }

    fn vanish(&self) {
        self.state.generation.fetch_add(1, Ordering::AcqRel);
    }

    fn leave(&self) {
        self.ask("TEARDOWN");
    }

    fn pictures(&self) -> Vec<Arrival> {
        let mut recorded = self.recorded();
        let offset = recorded.offset.unwrap_or(0);
        let pictures = std::mem::take(&mut recorded.pictures);
        let arrival = |p: Unit| Arrival {
            at: p.at,
            due: self.state.epoch
                + Duration::from_micros((p.pts as i64 + offset) as u64 * 1000 / 90),
            bytes: p.data.len(),
        };
        pictures.into_iter().map(arrival).collect()
    }

    fn sound(&self) -> Duration {
        let recorded = self.recorded();
        // The sender fills gaps with silence.
        let heard = |u: &&Unit| u.data.iter().any(|b| *b != 0);
        Duration::from_millis(10) * recorded.sound.iter().filter(heard).count() as u32
    }
}

/// Joins the fake by Wi-Fi Direct.
pub struct FakeLink {
    state: Arc<State>,
    /// The channel of the connection.
    pub mhz: u32,
}

impl DirectLink for FakeLink {
    fn open(&self, mac: &str, port: u16, stopped: &dyn Fn() -> bool) -> Result<DirectGroup> {
        assert_eq!(mac, "02:00:00:00:00:01");
        if self.state.behaviour.hesitates {
            while !stopped() {
                thread::sleep(Duration::from_millis(5));
            }
            return Err(super::stopped());
        }
        // It connects before we know our address.
        let state = self.state.clone();
        thread::spawn(move || {
            if state.behaviour.stumbles {
                TcpStream::connect((Ipv4Addr::LOCALHOST, port))?;
            }
            converse(TcpStream::connect((Ipv4Addr::LOCALHOST, port))?, &state)
        });
        thread::sleep(Duration::from_millis(50));
        Ok(DirectGroup {
            address: Ipv4Addr::LOCALHOST,
            mhz: Some(self.mhz),
        })
    }

    fn close(&self) {
        self.state.recorded.lock().unwrap().stopped = true;
    }
}

/// A wireless network whose driver holds packets back when there are too
/// many.
struct Network {
    socket: UdpSocket,
    rate: Arc<AtomicUsize>,
    /// When all that it took is out.
    free: Mutex<Instant>,
}

impl Wire for Network {
    fn send(&self, packet: &[u8]) -> io::Result<()> {
        /// What the send buffer holds, at least one packet.
        const BUFFERED: Duration = Duration::from_millis(20);
        let rate = self.rate.load(Ordering::Relaxed);
        if rate > 0 {
            let mut free = self.free.lock().unwrap();
            let room = |free: Instant| free.checked_duration_since(Instant::now() + BUFFERED);
            if let Some(wait) = room(*free) {
                thread::sleep(wait.min(Duration::from_millis(20)));
            }
            if room(*free).is_some() {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            let now = Instant::now();
            *free = (*free).max(now) + Duration::from_secs_f64(packet.len() as f64 / rate as f64);
        }
        UdpSocket::send(&self.socket, packet).map(drop)
    }
}

/// Reads the invitation and follows it.
fn invited(mut invitation: TcpStream, state: &Arc<State>) -> io::Result<()> {
    let behaviour = &state.behaviour;
    let mut head = [0; 4];
    invitation.read_exact(&mut head)?;
    let theirs = head[..2] == [0, 2];
    if behaviour.hangs_up || behaviour.alliance != theirs {
        return Ok(());
    }
    let port = if theirs {
        u16::from_be_bytes([head[2], head[3]])
    } else {
        assert_eq!(head[2..], [1, 1], "not SOURCE_READY");
        let len = usize::from(u16::from_be_bytes([head[0], head[1]]));
        let mut fields = vec![0; len - 4];
        invitation.read_exact(&mut fields)?;
        let at = fields.windows(3).position(|w| w == [2, 0, 2]).unwrap();
        u16::from_be_bytes([fields[at + 3], fields[at + 4]])
    };
    if behaviour.declines {
        invitation.write_all(&[0, 4, 1, 2])?;
    }
    if !behaviour.declines && !behaviour.hesitates {
        let sender = SocketAddr::new(invitation.peer_addr()?.ip(), port);
        if behaviour.stumbles {
            TcpStream::connect(sender)?;
        }
        let socket = TcpStream::connect(sender)?;
        if theirs {
            drop(invitation);
            return converse(socket, state);
        }
        converse(socket, state)?;
    }
    // Until the sender says that it is over.
    let mut rest = Vec::new();
    let _ = invitation.read_to_end(&mut rest);
    state.recorded.lock().unwrap().stopped = rest.get(2..4) == Some(&[1, 2]);
    Ok(())
}

/// The receiver's side of the control connection.
struct Talk {
    socket: TcpStream,
    /// Where it wants the stream.
    port: u16,
    terse: bool,
    cseq: u32,
    /// The methods it waits for an answer to, by number.
    asked: HashMap<String, String>,
    url: String,
    session: Option<String>,
}

impl Talk {
    /// Sends a request: `method body`.
    fn ask(&mut self, request: &str) -> io::Result<()> {
        let (method, body) = request.split_once(' ').unwrap_or((request, ""));
        let target = match method {
            "SETUP" | "PLAY" | "PAUSE" | "TEARDOWN" => &self.url,
            _ => TARGET,
        };
        self.cseq += 1;
        let mut message = format!("{method} {target} RTSP/1.0\r\nCSeq: {}\r\n", self.cseq);
        if let Some(session) = &self.session {
            message += &format!("Session: {session}\r\n");
        }
        if method == "SETUP" {
            message += "Transport: RTP/AVP/UDP;unicast";
            if !self.terse {
                message += &format!(";client_port={}-{}", self.port, self.port + 1);
            }
            message += "\r\n";
        }
        if !body.is_empty() {
            message += &format!("Content-Length: {}\r\n", body.len());
        }
        self.asked.insert(self.cseq.to_string(), method.to_owned());
        let message = format!("{message}\r\n{body}");
        self.socket.write_all(message.as_bytes())
    }

    /// Goes on after an answer of the sender; false: it was the last one.
    fn proceed(&mut self, answer: &Response) -> io::Result<bool> {
        assert_eq!(answer.status, 200, "{answer:?}");
        let number = answer.headers.get("cseq").unwrap();
        let method = self.asked.remove(number).unwrap();
        if method == "SETUP" {
            let id = answer.headers.get("session").unwrap();
            let id = id.split(';').next().unwrap();
            assert!(id.len() <= 10, "some receivers cut {id}");
            self.session = (!self.terse).then(|| id.to_owned());
            let transport = answer.headers.get("transport").unwrap();
            assert!(transport.contains(";server_port="));
            self.ask("PLAY")?;
        }
        Ok(method != "TEARDOWN")
    }

    /// Answers a request of the sender, and does what it wants.
    fn answer(&mut self, request: &Request, state: &State) -> io::Result<()> {
        let behaviour = &state.behaviour;
        let body = String::from_utf8(request.body.clone()).unwrap();
        let method = request.method.as_str();
        let number = request.headers.get("cseq").unwrap();
        let mut recorded = state.recorded.lock().unwrap();
        let line = format!("{number} {method} {body}");
        recorded.requests.push(line);
        drop(recorded);
        let refused = behaviour.refuses_format && body.contains("wfd_video_formats: ");
        let status = match refused {
            true => "303 See Other",
            false => "200 OK",
        };
        let abilities = match method {
            "GET_PARAMETER" if !body.is_empty() => format!(
                "wfd_video_formats: {}\r\nwfd_audio_codecs: {}\r\n\
                 wfd_client_rtp_ports: RTP/AVP/UDP;unicast {} 0 mode=play\r\n",
                behaviour.video, behaviour.audio, self.port
            ),
            _ => String::new(),
        };
        let answer = format!(
            "RTSP/1.0 {status}\r\nCSeq: {number}\r\nContent-Length: {}\r\n\r\n{abilities}",
            abilities.len()
        );
        self.socket.write_all(answer.as_bytes())?;
        if method == "OPTIONS" {
            self.ask("OPTIONS")?;
        }
        for line in body.lines() {
            if let Some(value) = line.strip_prefix("wfd_presentation_URL: ") {
                self.url = value.split(' ').next().unwrap().to_owned();
            }
            if let Some(method) = line.strip_prefix("wfd_trigger_method: ") {
                self.ask(method)?;
            }
        }
        Ok(())
    }
}

fn converse(socket: TcpStream, state: &Arc<State>) -> io::Result<()> {
    let generation = state.generation.load(Ordering::Acquire);
    let media = UdpSocket::bind("127.0.0.1:0")?;
    let over = Arc::new(AtomicBool::new(false));
    let (s, stream, o) = (state.clone(), media.try_clone()?, over.clone());
    thread::spawn(move || receive(&stream, &s, &o));
    socket.set_nodelay(true)?;
    socket.set_read_timeout(Some(Duration::from_millis(5)))?;
    let mut talk = Talk {
        socket,
        port: media.local_addr()?.port(),
        terse: state.behaviour.terse,
        cseq: 100,
        asked: HashMap::new(),
        url: String::new(),
        session: None,
    };
    let mut buffer = Vec::new();
    loop {
        if state.generation.load(Ordering::Acquire) != generation {
            // Nobody hears that it is gone.
            over.store(true, Ordering::Release);
            std::mem::forget((talk, media));
            return Ok(());
        }
        if let Some(request) = state.wishes.lock().unwrap().pop_front() {
            if request == "hang up" {
                break;
            }
            talk.ask(request)?;
        }
        let mut chunk = [0; 4096];
        match talk.socket.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => buffer.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) if e.kind() == io::ErrorKind::TimedOut => {}
            Err(e) => return Err(e),
        }
        match take_message(&mut buffer).unwrap() {
            Some(Message::Request(request)) => talk.answer(&request, state)?,
            Some(Message::Response(answer)) if !talk.proceed(&answer)? => break,
            _ => {}
        }
    }
    over.store(true, Ordering::Release);
    Ok(())
}

/// Takes the RTP packets until the session is over.
fn receive(socket: &UdpSocket, state: &State, over: &AtomicBool) {
    let timeout = Some(Duration::from_millis(100));
    socket.set_read_timeout(timeout).unwrap();
    let mut demuxer = Demuxer::default();
    let mut expected = None;
    let mut packet = [0; 2048];
    while !over.load(Ordering::Acquire) {
        let Ok(n) = socket.recv(&mut packet) else {
            continue;
        };
        let at = Instant::now();
        let (head, payload) = packet[..n].split_at(12);
        assert_eq!(head[..2], [0x80, 33]);
        assert!(payload.len() <= 7 * PACKET && payload.len().is_multiple_of(PACKET));
        let sequence = u16::from_be_bytes([head[2], head[3]]);
        let mut recorded = state.recorded.lock().unwrap();
        if expected.is_some_and(|e| e != sequence) {
            recorded.lost += 1;
        }
        expected = Some(sequence.wrapping_add(1));
        let time = [head[4], head[5], head[6], head[7]];
        recorded.times.push(u32::from_be_bytes(time));
        recorded.stream.extend_from_slice(payload);
        for packet in payload.chunks(PACKET) {
            if let Some(pcr) = demuxer.take(packet, at) {
                let now = at.duration_since(state.epoch).as_micros() * 90 / 1000;
                let offset = now as i64 - pcr as i64;
                recorded.offset = Some(recorded.offset.map_or(offset, |o| o.min(offset)));
            }
        }
        recorded.pictures.append(&mut demuxer.pictures);
        recorded.sound.append(&mut demuxer.sound);
    }
}

/// Takes the transport stream apart.
#[derive(Default)]
struct Demuxer {
    /// The next continuity counter and what there is of a PES packet, by PID.
    streams: HashMap<u16, (u8, Vec<u8>)>,
    pictures: Vec<Unit>,
    sound: Vec<Unit>,
    /// The first program map: it must not change, and nothing may come before
    /// it.
    map: Option<Vec<u8>>,
}

impl Demuxer {
    /// Returns the clock, if the packet has it.
    fn take(&mut self, packet: &[u8], at: Instant) -> Option<u64> {
        assert_eq!(packet[0], 0x47);
        let pid = u16::from_be_bytes([packet[1], packet[2]]) & 0x1fff;
        let begins = packet[1] & 0x40 != 0;
        let payload = match packet[3] >> 4 {
            1 => &packet[4..],
            2 => {
                assert_eq!((pid, packet[5]), (0x1000, 0x10), "the clock");
                let base = u32::from_be_bytes([packet[6], packet[7], packet[8], packet[9]]);
                return Some(u64::from(base) << 1 | u64::from(packet[10] >> 7));
            }
            _ => &packet[5 + usize::from(packet[4])..],
        };
        match pid {
            0 => return None,
            0x100 => {
                let first = self.map.get_or_insert_with(|| payload.to_vec());
                assert_eq!(first, payload, "the program map changed");
                return None;
            }
            VIDEO | SOUND => assert!(self.map.is_some()),
            other => panic!("nobody announced {other:#x}"),
        }
        let counter = packet[3] & 0x0f;
        let (next, unit) = self.streams.entry(pid).or_default();
        let gap = *next != counter;
        *next = (counter + 1) & 0x0f;
        if begins {
            // A large one ends where the next one begins.
            if unit.starts_with(&[0, 0, 1, 0xe0, 0, 0]) && !gap {
                let unit = std::mem::take(unit);
                self.finish(pid, &unit, at);
            }
            let (_, unit) = self.streams.get_mut(&pid)?;
            *unit = payload.to_vec();
        } else if gap {
            unit.clear();
        } else if !unit.is_empty() {
            unit.extend_from_slice(payload);
        }
        let (_, unit) = self.streams.get_mut(&pid)?;
        if let [_, _, _, _, high, low, ..] = unit[..] {
            let len = usize::from(u16::from_be_bytes([high, low]));
            if len > 0 && unit.len() == len + 6 {
                let unit = std::mem::take(unit);
                self.finish(pid, &unit, at);
            }
        }
        None
    }

    fn finish(&mut self, pid: u16, pes: &[u8], at: Instant) {
        let t = &pes[9..14];
        let pts = u64::from(t[0] >> 1 & 7) << 30
            | u64::from(u16::from_be_bytes([t[1], t[2]]) >> 1) << 15
            | u64::from(u16::from_be_bytes([t[3], t[4]]) >> 1);
        let data = pes[9 + usize::from(pes[8])..].to_vec();
        match (pid, pes[3]) {
            (VIDEO, 0xe0) => self.pictures.push(Unit { at, pts, data }),
            // Behind the header of LPCM.
            (SOUND, 0xbd) => {
                assert_eq!(data[..4], [0xa0, 6, 0, 0x11]);
                let data = data[4..].to_vec();
                self.sound.push(Unit { at, pts, data });
            }
            (SOUND, 0xc0) => self.sound.push(Unit { at, pts, data }),
            other => panic!("not a stream: {other:?}"),
        }
    }
}
