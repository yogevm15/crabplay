//! A Google Cast receiver for the tests: the control connection, launching
//! apps, and a Default Media Receiver that fetches what it is told to play as
//! a player does. The mirroring app is in [`fake_mirror`]. Whatever a real
//! receiver would hold against the sender ends up in a list that has to be
//! empty when it is dropped.

use std::collections::HashSet;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use rustls::pki_types::PrivateKeyDer;
use rustls::{ServerConfig, ServerConnection, StreamOwned, SupportedProtocolVersion};
use serde_json::{json, Value};

use super::fake_mirror::{self, Network, Shown};
use super::proto::{namespace, Framer, Message};
use crate::ctx::Ctx;
use crate::error::Result;
use crate::net::receiver::{tests::cast, Receiver};
use crate::net::target::Target;
use crate::session::contract::{Arrival, Renderer, Screen};
use crate::storage::Storage;
use crate::types::{Player, Protocol, Sink, Wish};
use crate::util::stop::Stop;

/// How long a sender may be silent, and take for a PONG.
const SILENCE: Duration = Duration::from_secs(10);
const PING: Duration = Duration::from_secs(5);
const TICK: Duration = Duration::from_millis(10);
/// The app that shows another device's screen.
const MIRRORING: &str = "0F5096E8";
/// The one that plays files.
const PLAYER: &str = "CC1AD845";
/// How long an app runs that [closes](State::closes).
const CLOSES_AFTER: Duration = Duration::from_millis(100);

/// What the receiver is and does. Tests change it while it runs.
#[derive(Default)]
pub struct State {
    // How it behaves from now on.
    /// It fetches no files, or refuses those of these types.
    pub blocked: bool,
    pub refuses: Vec<&'static str>,
    pub hesitates: bool,
    /// It takes this long to launch an app.
    pub launch_time: Duration,
    /// And this long to end one.
    pub stop_time: Duration,
    /// What it says when it is asked to launch one.
    pub launch_says: Option<Value>,
    /// The app closes this many times when it was just launched.
    pub closes: u32,
    /// Somebody starts this app, or uses it if it is the player, just when it
    /// is told what to show.
    pub taken_by: Option<&'static str>,
    pub vanished: bool,
    pub standby: bool,
    /// It lacks one of its apps.
    pub no_mirroring: bool,
    pub no_player: bool,
    /// What it does not take when a screen is offered.
    pub refuses_profile: bool,
    pub refuses_picture: bool,
    pub refuses_sound: bool,
    /// What it says about the pictures it takes.
    pub limits: Option<Value>,
    pub network: Network,

    // What it runs.
    app: Option<App>,
    /// The sessions of those that are over.
    past: Vec<String>,
    launching: Option<(String, Instant)>,
    closing: Option<Instant>,
    stopping: Option<Instant>,
    media: Option<Media>,
    loads: i64,
    /// Counts what everybody is told about.
    receiver_news: u32,
    media_news: u32,
    /// Something for every sender, as it is.
    pub announces: Vec<Value>,

    // What happened.
    /// What it was told to do.
    pub log: Vec<String>,
    /// What the player was told to load.
    pub loaded: Vec<Value>,
    pub shown: Shown,
    /// Of every stream so far.
    pub keys: Vec<[u8; 16]>,
    pub complaints: Vec<String>,
}

#[derive(Clone, PartialEq)]
struct App {
    id: String,
    session: String,
}

impl App {
    fn transport(&self) -> String {
        format!("web-{}", self.session)
    }
}

struct Media {
    id: i64,
    state: &'static str,
    reason: Option<&'static str>,
    position: Duration,
    at: Instant,
    duration: Duration,
    rate: f64,
}

impl Media {
    fn position(&self) -> Duration {
        let since = match self.state {
            "PLAYING" => self.at.elapsed().mul_f64(self.rate),
            _ => Duration::ZERO,
        };
        (self.position + since).min(self.duration)
    }

    fn set(&mut self, state: &'static str) {
        (self.position, self.at) = (self.position(), Instant::now());
        self.state = state;
    }
}

impl State {
    /// Runs an app, whoever wants it.
    pub fn run(&mut self, id: &str) {
        // They are unique everywhere.
        static SESSIONS: AtomicU32 = AtomicU32::new(1);
        self.end();
        self.app = Some(App {
            id: id.into(),
            session: format!("session-{}", SESSIONS.fetch_add(1, Ordering::Relaxed)),
        });
        self.media = None;
    }

    /// The film that has no end begins to play, at this position.
    pub fn play_live(&mut self, position: Duration) {
        if let Some(media) = &mut self.media {
            (media.position, media.at) = (position, Instant::now());
            media.state = "PLAYING";
            self.media_news += 1;
        }
    }

    /// It cannot go on with the film: it `says` so, or forgets about it.
    pub fn break_off(&mut self, says: bool) {
        match &mut self.media {
            Some(media) if says => {
                (media.state, media.reason) = ("IDLE", Some("ERROR"));
                media.position = Duration::ZERO;
                self.media_news += 1;
            }
            _ => self.media = None,
        }
    }

    /// Another sender has the app play something.
    pub fn play_other(&mut self) {
        self.loads += 1;
        self.media = Some(Media {
            id: self.loads,
            state: "PLAYING",
            reason: None,
            position: Duration::from_secs(1000),
            at: Instant::now(),
            duration: Duration::from_secs(5000),
            rate: 1.0,
        });
        self.media_news += 1;
    }

    /// The run of the app.
    pub fn session(&self) -> Option<String> {
        self.app.as_ref().map(|a| a.session.clone())
    }

    /// Its user ends whatever runs.
    pub fn end(&mut self) {
        self.past.extend(self.app.take().map(|a| a.session));
        self.stopping = None;
        self.receiver_news += 1;
    }

    pub fn runs(&self) -> Option<&str> {
        self.app.as_ref().map(|a| &*a.id)
    }

    fn receiver_status(&self, request: u64) -> Value {
        let mut status = json!({
            "volume": {"level": 0.5, "muted": false},
            "isStandBy": self.standby,
        });
        if let Some(app) = &self.app {
            let namespace = match &*app.id {
                MIRRORING => namespace::WEBRTC,
                _ => namespace::MEDIA,
            };
            status["applications"] = json!([{
                "appId": app.id,
                "sessionId": app.session,
                "transportId": app.transport(),
                "displayName": "An app",
                "isIdleScreen": app.id == "E8C28D3C",
                "namespaces": [{"name": namespace}],
            }]);
        }
        json!({"type": "RECEIVER_STATUS", "requestId": request, "status": status})
    }

    fn media_status(&self, request: u64) -> Value {
        let mut all = Vec::new();
        if let Some(media) = &self.media {
            let mut status = json!({
                "mediaSessionId": media.id,
                "playerState": media.state,
                "currentTime": media.position().as_secs_f64(),
                "supportedMediaCommands": 274_447,
                "playbackRate": media.rate,
            });
            if let Some(reason) = media.reason {
                status["idleReason"] = reason.into();
            }
            all.push(status);
        }
        json!({"type": "MEDIA_STATUS", "requestId": request, "status": all})
    }

    /// What happens by itself as time passes.
    fn tick(&mut self) {
        if let Some((id, since)) = self.launching.take() {
            if since.elapsed() < self.launch_time {
                self.launching = Some((id, since));
            } else {
                self.run(&id);
                if self.closes > 0 {
                    self.closes -= 1;
                    self.closing = Some(Instant::now());
                }
            }
        }
        if self.closing.is_some_and(|t| t.elapsed() > CLOSES_AFTER) {
            self.closing = None;
            self.end();
        }
        if self.stopping.is_some_and(|t| t.elapsed() >= self.stop_time) {
            self.media = None;
            self.end();
        }
        if let Some(media) = &mut self.media {
            if media.state == "PLAYING" && media.position() == media.duration {
                media.set("IDLE");
                media.reason = Some("FINISHED");
                self.media_news += 1;
            }
        }
    }
}

pub struct Shared {
    addr: SocketAddr,
    tls: Arc<ServerConfig>,
    state: Mutex<State>,
    pub stop: Stop,
}

impl Shared {
    pub fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn complain(&self, what: String) {
        self.lock().complaints.push(what);
    }
}

pub struct FakeCast(Arc<Shared>);

impl Default for FakeCast {
    fn default() -> FakeCast {
        FakeCast::new(rustls::ALL_VERSIONS)
    }
}

impl FakeCast {
    /// One that speaks these versions of TLS.
    pub fn new(versions: &[&'static SupportedProtocolVersion]) -> FakeCast {
        let own = rcgen::generate_simple_self_signed(vec!["cast".into()]).unwrap();
        let key = PrivateKeyDer::Pkcs8(own.signing_key.serialize_der().into());
        #[expect(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls = ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(versions)
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![own.cert.into()], key)
            .unwrap();
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let shared = Arc::new(Shared {
            addr: listener.local_addr().unwrap(),
            tls: Arc::new(tls),
            state: Mutex::default(),
            stop: Stop::new(),
        });
        let s = shared.clone();
        std::thread::spawn(move || {
            while !s.stop.requested() {
                std::thread::sleep(TICK);
                if s.lock().vanished {
                    continue;
                }
                s.lock().tick();
                if let Ok((socket, _)) = listener.accept() {
                    let (s, watched) = (s.clone(), s.clone());
                    let serve = std::thread::spawn(move || Connection::new(socket, s).serve());
                    std::thread::spawn(move || {
                        if serve.join().is_err() {
                            watched.complain("see the panic above".into());
                        }
                    });
                }
            }
        });
        FakeCast(shared)
    }

    /// One that says that it shows 60 pictures a second.
    pub fn tv() -> FakeCast {
        let tv = FakeCast::default();
        let size = json!({"width": 1920, "height": 1080, "frameRate": "60"});
        tv.state().limits = Some(json!({"video": {"maxDimensions": size}}));
        tv
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock()
    }

    /// As discovery finds it.
    pub fn receiver(&self) -> Receiver {
        let mut cast = cast("Fake TV", "127.0.0.1");
        cast.endpoint.port = self.0.addr.port();
        Receiver {
            cast: Some(cast),
            ..Receiver::default()
        }
    }

    pub fn target(&self) -> Target {
        Target {
            receiver: Some(Box::new(self.receiver())),
            ..Target::at(Protocol::Cast, self.0.addr)
        }
    }
}

impl Drop for FakeCast {
    fn drop(&mut self) {
        self.0.stop.request();
        let complaints = std::mem::take(&mut self.state().complaints);
        if !std::thread::panicking() {
            assert!(complaints.is_empty(), "{complaints:#?}");
        }
    }
}

impl Renderer for FakeCast {
    fn connect(&self, ctx: &Ctx) -> Result<Box<dyn Player>> {
        super::connect_player(&self.target(), ctx)
    }

    fn is_playing(&self) -> bool {
        self.state()
            .media
            .as_ref()
            .is_some_and(|m| m.state == "PLAYING")
    }

    fn finish(&self) {
        if let Some(media) = &mut self.state().media {
            media.position = media.duration;
        }
    }

    fn take(&self) {
        self.state().play_other();
    }

    fn vanish(&self) {
        self.state().vanished = true;
    }

    fn come_back(&self) {
        self.state().vanished = false;
    }

    fn refuse(&self) {
        self.state().refuses = vec!["video/mp4"];
    }

    fn block(&self) {
        self.state().blocked = true;
    }

    fn hesitate(&self) {
        self.state().hesitates = true;
    }
}

impl Screen for FakeCast {
    fn connect(&self, wish: &Wish) -> Result<Box<dyn Sink>> {
        super::connect(&self.target(), wish, &Ctx::new(Storage::memory()))
    }

    fn slow_down(&self, rate: usize) {
        self.state().network.rate = rate;
    }

    fn vanish(&self) {
        self.state().vanished = true;
    }

    fn leave(&self) {
        self.state().end();
    }

    fn pictures(&self) -> Vec<Arrival> {
        std::mem::take(&mut self.state().shown.pictures)
    }

    fn sound(&self) -> Duration {
        self.state().shown.sound
    }
}

/// A sender that is connected.
struct Connection {
    shared: Arc<Shared>,
    stream: StreamOwned<ServerConnection, TcpStream>,
    /// The destinations that it said hello to.
    greeted: HashSet<String>,
    /// What it was told.
    receiver_news: u32,
    media_news: u32,
    announced: usize,
    /// When it last sent a PING, and was sent one that it did not answer.
    pinged: Instant,
    ping_sent: Instant,
    unanswered: Option<Instant>,
}

impl Connection {
    fn new(socket: TcpStream, shared: Arc<Shared>) -> Connection {
        socket.set_nonblocking(false).unwrap();
        socket.set_read_timeout(Some(TICK)).unwrap();
        let tls = ServerConnection::new(shared.tls.clone()).unwrap();
        let now = Instant::now();
        Connection {
            shared,
            stream: StreamOwned::new(tls, socket),
            greeted: HashSet::new(),
            receiver_news: 0,
            media_news: 0,
            announced: 0,
            pinged: now,
            ping_sent: now,
            unanswered: None,
        }
    }

    fn serve(mut self) {
        let mut framer = Framer::default();
        let mut buf = [0; 5000];
        while !self.shared.stop.requested() {
            if self.shared.lock().vanished {
                // What was said meanwhile is lost, and the connection, too.
                while self.shared.lock().vanished && !self.shared.stop.requested() {
                    std::thread::sleep(TICK);
                }
                return;
            }
            match self.stream.read(&mut buf) {
                Ok(0) => return,
                Ok(n) => framer.push(&buf[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => return,
            }
            while let Some(message) = framer.next().unwrap() {
                if self.answer(&message).is_err() {
                    return;
                }
            }
            if self.tell_news().is_err() {
                return;
            }
        }
    }

    fn send(&mut self, source: &str, namespace: &str, payload: &Value) -> std::io::Result<()> {
        let message = Message {
            source: source.into(),
            // To every sender.
            destination: "*".into(),
            namespace: namespace.into(),
            payload: payload.to_string(),
        };
        self.stream.write_all(&message.to_bytes().unwrap())
    }

    fn tell_news(&mut self) -> std::io::Result<()> {
        let state = self.shared.lock();
        let mut news = Vec::new();
        let transport = state.app.as_ref().map(App::transport).unwrap_or_default();
        if self.greeted.contains("receiver-0") {
            if self.receiver_news != state.receiver_news {
                self.receiver_news = state.receiver_news;
                news.push(("receiver-0", namespace::RECEIVER, state.receiver_status(0)));
            }
            for said in &state.announces[self.announced..] {
                news.push(("receiver-0", namespace::RECEIVER, said.clone()));
            }
            self.announced = state.announces.len();
        }
        if self.greeted.contains(&transport) && self.media_news != state.media_news {
            self.media_news = state.media_news;
            news.push((&*transport, namespace::MEDIA, state.media_status(0)));
        }
        drop(state);
        if self.ping_sent.elapsed() > PING {
            self.ping_sent = Instant::now();
            self.unanswered.get_or_insert(self.ping_sent);
            news.push(("receiver-0", namespace::HEARTBEAT, json!({"type": "PING"})));
        }
        if self.pinged.elapsed() > SILENCE {
            self.shared.complain("no PING".into());
            self.pinged = Instant::now();
        }
        if self.unanswered.is_some_and(|t| t.elapsed() > SILENCE) {
            self.shared.complain("no PONG".into());
            self.unanswered = None;
        }
        for (source, namespace, payload) in news {
            self.send(source, namespace, &payload)?;
        }
        Ok(())
    }

    fn answer(&mut self, message: &Message) -> std::io::Result<()> {
        let payload: Value = serde_json::from_str(&message.payload).unwrap();
        let kind = payload["type"].as_str().unwrap();
        let request = payload["requestId"].as_u64().unwrap_or(0);
        let to = &*message.destination;
        let app = self.shared.lock().app.clone();
        if app.is_some_and(|a| a.transport() == to && payload["sessionId"] != a.session)
            && ![namespace::CONNECTION, namespace::WEBRTC].contains(&&*message.namespace)
        {
            let complaint = format!("not for this session: {payload}");
            self.shared.complain(complaint);
        }
        if message.namespace != namespace::CONNECTION && !self.greeted.contains(to) {
            let complaint = format!("{kind} to {to} before CONNECT");
            self.shared.complain(complaint);
        }
        match (&*message.namespace, kind) {
            (namespace::HEARTBEAT, "PING") => {
                self.pinged = Instant::now();
                self.send(to, namespace::HEARTBEAT, &json!({"type": "PONG"}))
            }
            (namespace::HEARTBEAT, "PONG") => {
                self.unanswered = None;
                Ok(())
            }
            (namespace::CONNECTION, "CONNECT") => {
                if !self.greeted.insert(to.into()) {
                    self.shared.complain(format!("CONNECT to {to} again"));
                }
                Ok(())
            }
            (namespace::CONNECTION, "CLOSE") => Ok(()),
            (namespace::RECEIVER, _) => {
                assert!(request > 0, "{payload}");
                self.answer_receiver(kind, request, &payload)
            }
            // Real ones do put this type into the answer.
            (namespace::DISCOVERY, "GET_DEVICE_INFO") => {
                let tv = cast("Fake TV", "127.0.0.1");
                let info = json!({
                    "type": "GET_DEVICE_INFO",
                    "requestId": request,
                    "deviceCapabilities": 5,
                    "deviceId": tv.id,
                    "deviceModel": "",
                    "friendlyName": tv.name,
                });
                self.send(to, namespace::DISCOVERY, &info)
            }
            (namespace::MEDIA, _) => {
                assert!(request > 0, "{payload}");
                self.answer_media(kind, request, &payload)
            }
            (namespace::WEBRTC, "OFFER") => {
                let mut state = self.shared.lock();
                if let Some(other) = state.taken_by {
                    state.run(other);
                    return Ok(());
                }
                drop(state);
                if self.shared.lock().closing.is_some() {
                    return Ok(());
                }
                let answer = fake_mirror::answer(&self.shared, &payload);
                self.send(to, namespace::WEBRTC, &answer)
            }
            other => {
                self.shared.complain(format!("unknown: {other:?}"));
                Ok(())
            }
        }
    }

    fn answer_receiver(
        &mut self,
        kind: &str,
        request: u64,
        payload: &Value,
    ) -> std::io::Result<()> {
        let mut state = self.shared.lock();
        match kind {
            "GET_STATUS" => {}
            "LAUNCH" => {
                let id = payload["appId"].as_str().unwrap();
                state.log.push(format!("LAUNCH {id}"));
                if (id == MIRRORING && state.no_mirroring) || (id == PLAYER && state.no_player) {
                    let error = json!({
                        "type": "LAUNCH_ERROR",
                        "requestId": request,
                        "reason": "NOT_FOUND",
                    });
                    drop(state);
                    return self.send("receiver-0", namespace::RECEIVER, &error);
                }
                if let Some(mut says) = state.launch_says.clone() {
                    says["launchRequestId"] = request.into();
                    says["requestId"] = request.into();
                    if says["type"] != "LAUNCH_ERROR" {
                        state.launching = Some((id.into(), Instant::now()));
                    }
                    drop(state);
                    return self.send("receiver-0", namespace::RECEIVER, &says);
                }
                state.launching = Some((id.into(), Instant::now()));
                // The status follows as news.
                return Ok(());
            }
            "STOP" => {
                state.log.push("STOP".into());
                let session = payload["sessionId"].as_str().unwrap();
                if state.session().as_deref() == Some(session) {
                    state.stopping.get_or_insert_with(Instant::now);
                    state.tick();
                } else if !state.past.iter().any(|past| past == session) {
                    // It may not have heard yet that its own is over.
                    let complaint = format!("STOP of another session: {payload}");
                    state.complaints.push(complaint);
                }
            }
            _ => state.complaints.push(format!("unknown: {payload}")),
        }
        let status = state.receiver_status(request);
        drop(state);
        self.send("receiver-0", namespace::RECEIVER, &status)
    }

    fn answer_media(&mut self, kind: &str, request: u64, payload: &Value) -> std::io::Result<()> {
        let shared = self.shared.clone();
        let mut state = shared.lock();
        let transport = state.app.as_ref().map(App::transport).unwrap_or_default();
        if kind == "LOAD" {
            state.log.push(format!("LOAD {}", payload["currentTime"]));
            state.loaded.push(payload["media"].clone());
            match state.taken_by {
                Some(PLAYER) => {
                    state.play_other();
                    drop(state);
                    let answer = json!({"type": "LOAD_CANCELLED", "requestId": request});
                    return self.send(&transport, namespace::MEDIA, &answer);
                }
                Some(other) => state.run(other),
                None => {}
            }
            if state.hesitates || state.closing.is_some() || state.taken_by.is_some() {
                return Ok(());
            }
            if payload["media"]["streamType"] == "LIVE" {
                let refused = state.blocked || state.refuses.contains(&"video/mp4");
                state.loads += 1;
                state.media = Some(Media {
                    id: state.loads,
                    state: if refused { "IDLE" } else { "BUFFERING" },
                    reason: refused.then_some("ERROR"),
                    position: Duration::ZERO,
                    at: Instant::now(),
                    duration: Duration::from_secs(1 << 30),
                    rate: 1.0,
                });
                let answer = match refused {
                    true => json!({"type": "LOAD_FAILED", "requestId": request}),
                    false => state.media_status(request),
                };
                drop(state);
                if !refused {
                    fake_mirror::play_film(&shared, &payload["media"]);
                }
                return self.send(&transport, namespace::MEDIA, &answer);
            }
            drop(state);
            let answer = load(&shared, request, payload);
            return self.send(&transport, namespace::MEDIA, &answer);
        }
        if kind != "GET_STATUS" {
            let rate = payload["playbackRate"].as_f64();
            state.log.push(match rate {
                Some(rate) => format!("{kind} {rate}"),
                None => kind.into(),
            });
            let session = payload["mediaSessionId"].as_i64();
            let ours = state.media.as_mut().filter(|m| Some(m.id) == session);
            let Some(media) = ours.filter(|m| m.state != "IDLE") else {
                drop(state);
                let e = json!({"type": "INVALID_PLAYER_STATE", "requestId": request});
                return self.send(&transport, namespace::MEDIA, &e);
            };
            match kind {
                "PLAY" => media.set("PLAYING"),
                "PAUSE" => media.set("PAUSED"),
                "SET_PLAYBACK_RATE" => {
                    media.set("PLAYING");
                    media.rate = rate.unwrap();
                }
                "SEEK" => {
                    media.position = secs(&payload["currentTime"]);
                    media.at = Instant::now();
                    media.state = match payload["resumeState"].as_str() {
                        Some("PLAYBACK_PAUSE") => "PAUSED",
                        _ => "PLAYING",
                    };
                }
                _ => panic!("{payload}"),
            }
            state.media_news += 1;
        }
        let status = state.media_status(request);
        drop(state);
        self.send(&transport, namespace::MEDIA, &status)
    }
}

fn secs(v: &Value) -> Duration {
    Duration::from_secs_f64(v.as_f64().unwrap())
}

/// Loads a file, as the player does; returns the answer.
fn load(shared: &Shared, request: u64, payload: &Value) -> Value {
    let media = &payload["media"];
    let url = media["contentId"].as_str().unwrap();
    let mime = media["contentType"].as_str().unwrap();
    let (blocked, refused) = {
        let state = shared.lock();
        (state.blocked, state.refuses.contains(&mime))
    };
    if !blocked {
        // It looks at the size first, and at the beginning.
        let (head, _) = fetch(url, "HEAD", None);
        assert!(
            head.contains(&format!("Content-Type: {mime}\r\n")),
            "{head}"
        );
        let (_, first) = fetch(url, "GET", Some("bytes=0-3"));
        if mime == "application/x-mpegurl" {
            assert_eq!(first, b"#EXT");
            assert_eq!(media["hlsSegmentFormat"], "fmp4");
            assert_eq!(media["hlsVideoSegmentFormat"], "fmp4");
        }
    }
    let mut state = shared.lock();
    state.loads += 1;
    if blocked || refused {
        return json!({
            "type": "LOAD_FAILED",
            "requestId": request,
            "itemId": 1,
            "detailedErrorCode": 104,
        });
    }
    state.media = Some(Media {
        id: state.loads,
        state: "PLAYING",
        reason: None,
        position: secs(&payload["currentTime"]),
        at: Instant::now(),
        duration: secs(&media["duration"]),
        rate: 1.0,
    });
    state.media_news += 1;
    state.media_status(request)
}

/// Fetches `url`: the head of the response, and its body.
pub fn fetch(url: &str, method: &str, range: Option<&str>) -> (String, Vec<u8>) {
    let rest = url.strip_prefix("http://").unwrap();
    let (host, path) = rest.split_once('/').unwrap();
    let mut socket = TcpStream::connect(host).unwrap();
    // Ends with the connection, without chunks.
    let mut request = format!("{method} /{path} HTTP/1.0\r\n");
    if let Some(range) = range {
        request += &format!("Range: {range}\r\n");
    }
    socket.write_all(request.as_bytes()).unwrap();
    socket.write_all(b"\r\n").unwrap();
    let mut response = Vec::new();
    socket.read_to_end(&mut response).unwrap();
    let end = response.windows(4).position(|w| w == b"\r\n\r\n");
    let body = response.split_off(end.expect("no response") + 4);
    let head = String::from_utf8(response).unwrap();
    let ok = head.starts_with("HTTP/1.1 200") || head.starts_with("HTTP/1.1 206");
    assert!(ok, "{head}");
    // The player is a web page.
    assert!(
        head.contains("Access-Control-Allow-Origin: *\r\n"),
        "{head}"
    );
    (head, body)
}
