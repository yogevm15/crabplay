//! A renderer on this computer, for tests. It does what the real ones do that
//! this was written with (Kodi, Rygel and gmediarender), and what others are
//! known for ([`Habits`]).

use std::io::{BufRead, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use super::formats::{clock, time};
use super::http::Url;
use super::xml::{escape, Tag, Tags};
use crate::net::http::{Conn, Request, Response, Version};
use crate::session::contract::Arrival;
use crate::util::stop::Stop;

mod viewer;

pub use viewer::Memory;
use viewer::Viewer;

pub const UDN: &str = "uuid:9ef1c9b6-0000-4000-8000-000000000001";

/// What it is told to play, and how that comes over the network.
#[derive(Debug, Clone, Default)]
pub struct Offered {
    /// The third and the fourth field of `protocolInfo`.
    pub mime: String,
    pub features: String,
    /// Of the response to `GET`.
    pub chunked: bool,
    pub length: Option<u64>,
}

/// How a renderer differs from what the specification has in mind.
pub struct Habits {
    pub name: &'static str,
    /// The version of its services.
    pub version: u32,
    /// The answer to `GetProtocolInfo`.
    pub sink: &'static str,
    /// It refuses an URL whose metadata do not suit it, with this code.
    pub refuses: fn(&Offered) -> Option<u16>,
    /// It takes an URL, but does not play what it finds there.
    pub plays: fn(&Offered) -> bool,
    /// It starts by itself and then refuses `Play`.
    pub starts_itself: bool,
    /// It refuses the first command to load something, until it is stopped.
    pub is_stuck: bool,
    /// It cannot seek.
    pub no_seek: bool,
    /// It says that it paused, but plays on.
    pub no_pause: bool,
    /// Its clock counts whole seconds.
    pub whole_seconds: bool,
    /// How many bytes it reads before it plays.
    pub reads: u64,
    /// It plays live streams, and has so much memory.
    pub live: Option<Memory>,
}

impl Default for Habits {
    fn default() -> Habits {
        Habits {
            name: "Fake TV",
            version: 1,
            sink: "http-get:*:video/mp4:*,http-get:*:video/mpeg:*,http-get:*:audio/mpeg:*",
            refuses: |_| None,
            plays: |_| true,
            starts_itself: false,
            is_stuck: false,
            no_seek: false,
            no_pause: false,
            whole_seconds: true,
            reads: 4,
            live: None,
        }
    }
}

/// What is wrong with it at the moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Trouble {
    #[default]
    None,
    /// It is not on the network.
    Gone,
    /// It does not answer.
    Deaf,
    /// It refuses every file.
    Refuses,
    /// It cannot reach this computer.
    Blocked,
    /// It answers nothing about a file.
    Hesitates,
}

#[derive(Default)]
struct State {
    transport: Transport,
    url: String,
    offered: Offered,
    /// Where it is in the file, and since when it plays from there.
    position: Duration,
    since: Option<Instant>,
    length: Option<Duration>,
    trouble: Trouble,
    stopped_once: bool,
    /// What it does with a live stream.
    viewer: Option<Viewer>,
    /// Somebody will stop it once it has played for so long.
    leaves_at: Option<Duration>,
    /// Bytes a second that the network carries; 0: any number.
    rate: usize,
    pictures: Vec<Arrival>,
    sound: Duration,
    /// The commands that it got.
    log: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Transport {
    #[default]
    Stopped,
    Transitioning,
    Playing,
    Paused,
}

struct Shared {
    addr: SocketAddr,
    habits: Habits,
    state: Mutex<State>,
    stop: Stop,
}

/// Dropping it switches it off.
pub struct FakeRenderer(Arc<Shared>);

impl Drop for FakeRenderer {
    fn drop(&mut self) {
        self.0.stop.request();
    }
}

impl FakeRenderer {
    pub fn start(habits: Habits) -> FakeRenderer {
        FakeRenderer::start_at(Ipv4Addr::LOCALHOST, habits)
    }

    pub fn start_at(ip: Ipv4Addr, habits: Habits) -> FakeRenderer {
        let listener = TcpListener::bind((ip, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let shared = Arc::new(Shared {
            addr: listener.local_addr().unwrap(),
            habits,
            state: Mutex::default(),
            stop: Stop::new(),
        });
        let s = shared.clone();
        std::thread::spawn(move || {
            while !s.stop.requested() {
                match listener.accept() {
                    Ok((socket, _)) => {
                        let s = s.clone();
                        std::thread::spawn(move || s.converse(socket));
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(5)),
                }
            }
        });
        FakeRenderer(shared)
    }

    /// A TV that shows live pictures once it has so much of them in its
    /// memory.
    pub fn tv(memory: Duration) -> FakeRenderer {
        FakeRenderer::start(Habits {
            live: Some(Memory {
                start: memory,
                again: memory,
                ..Memory::default()
            }),
            ..Habits::default()
        })
    }

    /// The URL of its description.
    pub fn url(&self) -> Url {
        Url::parse(&format!("http://{}/dev/desc.xml", self.0.addr)).unwrap()
    }

    pub fn set_trouble(&self, trouble: Trouble) {
        self.0.lock().trouble = trouble;
    }

    pub fn is_playing(&self) -> bool {
        self.0.state_now().transport == Transport::Playing
    }

    /// What it plays now.
    pub fn offered(&self) -> Offered {
        self.0.lock().offered.clone()
    }

    /// Somebody moves it there.
    pub fn move_to(&self, position: Duration) {
        let mut state = self.0.state_now();
        state.position = position;
        state.since = state.since.map(|_| Instant::now());
    }

    /// Somebody has it play something else, or nothing (`None`).
    pub fn take(&self, url: Option<&str>) {
        let mut state = self.0.lock();
        match url {
            Some(url) => {
                state.url = url.into();
                state.start(Duration::ZERO);
            }
            None => state.halt(),
        }
    }

    /// Somebody will stop it, once it has played for this long.
    pub fn leave_at(&self, position: Duration) {
        self.0.lock().leaves_at = Some(position);
    }

    /// From now on the network carries this many bytes a second (0: any
    /// number).
    pub fn slow_down(&self, rate: usize) {
        self.0.lock().rate = rate;
    }

    /// The live pictures since the last call, and all the sound so far.
    pub fn seen(&self) -> (Vec<Arrival>, Duration) {
        let mut state = self.0.lock();
        state.collect();
        (std::mem::take(&mut state.pictures), state.sound)
    }

    /// What its clock shows.
    pub fn position(&self) -> Duration {
        self.0.state_now().position_now()
    }

    /// The commands that changed something since the last call.
    pub fn log(&self) -> Vec<String> {
        std::mem::take(&mut self.0.lock().log)
    }
}

impl State {
    fn start(&mut self, at: Duration) {
        self.transport = Transport::Playing;
        (self.position, self.since) = (at, Some(Instant::now()));
    }

    fn hold(&mut self, transport: Transport) {
        self.position += self.since.take().map_or(Duration::ZERO, |s| s.elapsed());
        self.transport = transport;
    }

    fn halt(&mut self) {
        self.hold(Transport::Stopped);
        self.position = Duration::ZERO;
        self.collect();
        self.viewer = None;
    }

    /// Keeps what was seen of a live stream.
    fn collect(&mut self) {
        if let Some(viewer) = &mut self.viewer {
            self.pictures.extend(viewer.take_pictures());
            self.sound += viewer.take_sound();
        }
    }

    /// What its clock shows.
    fn clock_now(&mut self) -> Duration {
        match &mut self.viewer {
            Some(viewer) => viewer.clock(),
            None => self.position_now(),
        }
    }

    fn position_now(&mut self) -> Duration {
        match &mut self.viewer {
            Some(viewer) => viewer.position(),
            None => self.position + self.since.map_or(Duration::ZERO, |s| s.elapsed()),
        }
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The state, after the file ended if it is time.
    fn state_now(&self) -> MutexGuard<'_, State> {
        let mut state = self.lock();
        if let Some(viewer) = &mut state.viewer {
            if viewer.plays() {
                state.transport = Transport::Playing;
            }
            let position = state.position_now();
            if state.leaves_at.is_some_and(|at| position >= at) {
                state.halt();
            }
            return state;
        }
        let played = state.since.map_or(Duration::ZERO, |s| s.elapsed());
        if state.length.is_some_and(|l| state.position + played >= l) {
            state.halt();
        }
        state
    }

    fn converse(self: &Arc<Shared>, socket: TcpStream) {
        socket.set_nonblocking(false).unwrap();
        if self.lock().trouble == Trouble::Gone {
            return;
        }
        let mut conn = Conn::new(socket);
        let Ok(request) = conn.read_request() else {
            return;
        };
        if self.lock().trouble == Trouble::Deaf {
            // Until the other side hangs up.
            let _ = conn.read_request();
            return;
        }
        let (status, body) = match &*request.target {
            "/dev/desc.xml" => (200, self.description()),
            "/dev/cm" => (200, protocol_info(self.habits.sink)),
            "/av" => match self.act(&request) {
                Ok(values) => (200, values),
                Err(code) => (500, format!("<Fault><errorCode>{code}</errorCode></Fault>")),
            },
            _ => (404, String::new()),
        };
        // As some do, without a length.
        let mut response = Response::new(Version::Http11, status, "OK");
        response.headers.set("Transfer-Encoding", "chunked");
        let _ = conn.get_mut().write_all(&response.head().unwrap());
        for chunk in body.as_bytes().chunks(1000) {
            let _ = write!(conn.get_mut(), "{:x}\r\n", chunk.len());
            let _ = conn.get_mut().write_all(chunk);
            let _ = conn.get_mut().write_all(b"\r\n");
        }
        let _ = conn.get_mut().write_all(b"0\r\n\r\n");
    }

    fn description(&self) -> String {
        let service = |name, url| {
            let version = self.habits.version;
            format!(
                "<service><serviceType>urn:schemas-upnp-org:service:{name}:{version}</serviceType>\
                 <controlURL>{url}</controlURL></service>"
            )
        };
        format!(
            "<root><device><friendlyName>{}</friendlyName><modelName>Fake</modelName>\
             <UDN>{UDN}</UDN><serviceList>{}{}</serviceList></device></root>",
            self.habits.name,
            service("AVTransport", "/av"),
            service("ConnectionManager", "cm"),
        )
    }

    /// Carries out a command to the transport.
    fn act(self: &Arc<Shared>, request: &Request) -> Result<String, u16> {
        let action = request.headers.get("SOAPAction").unwrap();
        let (service, action) = action.trim_matches('"').split_once('#').unwrap();
        // Rygel refuses calls to another version than its own.
        assert!(service.ends_with(&format!(":{}", self.habits.version)));
        let body = String::from_utf8(request.body.clone()).unwrap();
        let arguments: Vec<(String, String)> = Tags::new(&body)
            .filter_map(|tag| match tag {
                Tag::Close(name, text) => Some((name.to_owned(), text)),
                Tag::Open(_) => None,
            })
            .collect();
        let argument = |name: &str| {
            let argument = arguments.iter().find(|(n, _)| n == name);
            &*argument
                .unwrap_or_else(|| panic!("{action} without {name}"))
                .1
        };
        assert_eq!(argument("InstanceID"), "0");
        let habits = &self.habits;
        let mut state = self.state_now();
        if !action.starts_with("Get") {
            state.log.push(action.to_owned());
        }
        match action {
            "GetTransportInfo" => {
                let transport = match state.transport {
                    Transport::Stopped => "STOPPED",
                    Transport::Transitioning => "TRANSITIONING",
                    Transport::Playing => "PLAYING",
                    Transport::Paused => "PAUSED_PLAYBACK",
                };
                return Ok(format!(
                    "<CurrentTransportState>{transport}</CurrentTransportState>\
                     <CurrentTransportStatus>OK</CurrentTransportStatus>"
                ));
            }
            "GetPositionInfo" => {
                let position = state.clock_now();
                let mut position_text = clock(position);
                if !habits.whole_seconds {
                    position_text += &format!(".{:03}", position.subsec_millis());
                }
                return Ok(format!(
                    "<TrackURI>{}</TrackURI><RelTime>{position_text}</RelTime>",
                    escape(&state.url)
                ));
            }
            "SetAVTransportURI" => {
                let metadata = argument("CurrentURIMetaData");
                let info = metadata.split("protocolInfo=\"http-get:*:").nth(1);
                let info = info.and_then(|i| i.split_once('"')).unwrap_or_default().0;
                let (mime, features) = info.split_once(':').unwrap_or_default();
                let offered = Offered {
                    mime: mime.into(),
                    features: features.into(),
                    ..Offered::default()
                };
                if state.trouble == Trouble::Refuses {
                    return Err(714);
                }
                if state.trouble == Trouble::Hesitates {
                    drop(state);
                    while !self.stop.requested() {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    return Err(501);
                }
                if habits.is_stuck && !state.stopped_once {
                    return Err(705);
                }
                if let Some(code) = (habits.refuses)(&offered) {
                    return Err(code);
                }
                state.halt();
                state.url = argument("CurrentURI").into();
                state.offered = offered;
                state.length = metadata
                    .split_once("duration=\"")
                    .and_then(|(_, d)| time(d.split_once('"')?.0));
                if habits.starts_itself {
                    self.begin(&mut state);
                }
            }
            "Play" if habits.starts_itself && state.transport != Transport::Paused => {
                return Err(701)
            }
            "Play" => match state.transport {
                Transport::Paused => {
                    let position = state.position;
                    state.start(position);
                }
                Transport::Stopped => self.begin(&mut state),
                _ => {}
            },
            "Pause" if habits.no_pause => {}
            "Pause" => match state.transport {
                Transport::Playing => state.hold(Transport::Paused),
                _ => return Err(701),
            },
            "Seek" if habits.no_seek => return Err(710),
            "Seek" => {
                assert_eq!(argument("Unit"), "REL_TIME");
                state.position = time(argument("Target")).ok_or(711_u16)?;
                state.since = state.since.map(|_| Instant::now());
                let at = argument("Target");
                state.log.push(at.to_owned());
            }
            "Stop" => {
                state.stopped_once = true;
                state.halt();
            }
            other => panic!("unknown command {other}"),
        }
        Ok(String::new())
    }

    /// Fetches what it was given, and plays it.
    fn begin(self: &Arc<Shared>, state: &mut State) {
        state.transport = Transport::Transitioning;
        if state.trouble == Trouble::Blocked {
            return;
        }
        let (shared, url) = (self.clone(), state.url.clone());
        std::thread::spawn(move || {
            let mut stream = None;
            let answer = shared.fetch(&url, &mut stream);
            let mut state = shared.lock();
            if state.url != url || state.transport != Transport::Transitioning {
                return;
            }
            let Some((chunked, length)) = answer else {
                return state.halt();
            };
            (state.offered.chunked, state.offered.length) = (chunked, length);
            match (shared.habits.plays)(&state.offered) {
                true if stream.is_some() => {
                    state.viewer = shared.habits.live.map(Viewer::new);
                }
                true => state.start(Duration::ZERO),
                false => state.halt(),
            }
            drop(state);
            if let Some(stream) = stream {
                shared.watch(&url, stream);
            }
        });
    }

    /// Reads on, as fast as the network is, as long as it plays `url`.
    fn watch(&self, url: &str, mut stream: Box<dyn Read>) {
        let mut buf = [0; 4096];
        loop {
            let read = stream.read(&mut buf);
            let mut state = self.lock();
            // Without a goodbye.
            while state.trouble == Trouble::Gone && !self.stop.requested() {
                drop(state);
                std::thread::sleep(Duration::from_millis(20));
                state = self.lock();
            }
            let Some(viewer) = state.viewer.as_mut().filter(|_| !self.stop.requested()) else {
                return;
            };
            match read {
                Ok(n) if n > 0 => viewer.read(&buf[..n]),
                _ if state.url == url => return state.halt(),
                _ => return,
            }
            if state.url != url {
                return;
            }
            drop(state);
            let (since, bytes) = (Instant::now(), read.unwrap_or(0));
            while since.elapsed().as_secs_f64() * (self.lock().rate as f64) < bytes as f64
                && self.lock().rate > 0
            {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }

    /// Reads the beginning of what is at `url`, or leaves the `stream` to be
    /// read on. Says whether it is chunked, and how long it is.
    fn fetch(&self, url: &str, stream: &mut Option<Box<dyn Read>>) -> Option<(bool, Option<u64>)> {
        let url = Url::parse(url)?;
        let mut answer = (false, None);
        for method in ["HEAD", "GET"] {
            let socket = TcpStream::connect(url.addr).ok()?;
            socket
                .set_read_timeout(Some(Duration::from_secs(20)))
                .ok()?;
            let mut request = url.request(method);
            request.headers.set("Range", "bytes=0-");
            let mut conn = Conn::new(socket);
            conn.send_request(&request).ok()?;
            let socket = conn.get_mut().try_clone().ok()?;
            let mut reader = std::io::BufReader::new(socket);
            let mut head = String::new();
            while !head.ends_with("\r\n\r\n") {
                reader.read_line(&mut head).ok()?;
            }
            assert!(head.starts_with("HTTP/1.1 20"), "{head}");
            let header = |name: &str| {
                let value =
                    |l: &str| Some(l.strip_prefix(name)?.trim_start_matches(": ").to_owned());
                head.lines().find_map(value)
            };
            let offered = self.lock().offered.clone();
            assert_eq!(header("Content-Type").unwrap(), offered.mime);
            assert_eq!(header("transferMode.dlna.org").unwrap(), "Streaming");
            if offered.features != "*" {
                assert_eq!(
                    header("contentFeatures.dlna.org").unwrap(),
                    offered.features
                );
            }
            let length = header("Content-Length").and_then(|l| l.parse().ok());
            answer = (header("Transfer-Encoding").is_some(), length);
            if method == "GET" && self.habits.live.is_some() {
                // What the kernel takes ahead does not count as arrived.
                let socket = socket2::SockRef::from(reader.get_ref());
                socket.set_recv_buffer_size(128 * 1024).ok()?;
                let body: Box<dyn Read> = match answer.0 {
                    true => Box::new(Chunks::new(reader)),
                    false => Box::new(reader),
                };
                *stream = Some(body);
            } else if method == "GET" {
                let mut read = Vec::new();
                reader.take(self.habits.reads).read_to_end(&mut read).ok()?;
            }
        }
        Some(answer)
    }
}

fn protocol_info(sink: &str) -> String {
    format!("<Source></Source><Sink>{sink}</Sink>")
}

/// The data of a chunked response.
struct Chunks<R> {
    reader: R,
    /// Of this chunk.
    left: usize,
}

impl<R: BufRead> Chunks<R> {
    fn new(reader: R) -> Chunks<R> {
        Chunks { reader, left: 0 }
    }
}

impl<R: BufRead> Read for Chunks<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        while self.left == 0 {
            // The end of the chunk before, then the size of this one.
            let mut line = String::new();
            self.reader.read_line(&mut line)?;
            if line == "\r\n" {
                continue;
            }
            self.left = usize::from_str_radix(line.trim(), 16).unwrap_or(0);
            if self.left == 0 {
                return Ok(0);
            }
        }
        let len = buf.len().min(self.left);
        let n = self.reader.read(&mut buf[..len])?;
        self.left -= n;
        Ok(n)
    }
}
