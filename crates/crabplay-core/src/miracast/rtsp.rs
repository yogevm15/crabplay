//! The control connection. Miracast speaks RTSP over it, but both sides ask
//! and answer: the receiver connects to us, we begin with the questions, and
//! once the terms are agreed on, it asks for the stream.
//!
//! Real receivers are picky. Some go by fixed `CSeq` numbers, or read one
//! message at a time and lose a second one that comes with it; others hang up
//! when a session id is long or a keepalive has another URL. So the order, the
//! numbers and the spelling here are those that everybody uses.
//!
//! Source: Miracast Specification 2.3, §6.4 (the messages M1 to M16) and §6.5
//! (timeouts).

use std::io::{Cursor, ErrorKind as IoError, Read, Write};
use std::net::{IpAddr, TcpStream};
use std::time::{Duration, Instant};

use crate::crypto::ring::random_array;
use crate::error::{Error, Result};
use crate::net::http::{Conn, Limits, Request, Response, Version};
use crate::util::stop::Stop;

/// How long the receiver may take for an answer (5 s in the specification)
/// or for its next request (6 s).
const PATIENCE: Duration = Duration::from_secs(6);
/// How often waits look at the stop request.
const POLL: Duration = Duration::from_millis(50);
const WRITE_TIMEOUT: Duration = Duration::from_secs(1);
/// Between two messages of ours in a row: some receivers take what they read
/// at once for one message.
const APART: Duration = Duration::from_millis(50);

/// The feature that both sides require of each other.
const WFD: &str = "org.wfa.wfd1.0";
/// The target of all our requests but the first.
const TARGET: &str = "rtsp://localhost/wfd1.0";

const LIMITS: Limits = Limits {
    max_line: 4 << 10,
    max_head: 16 << 10,
    max_headers: 64,
    max_body: 16 << 10,
};

/// What came in. Requests are answered already.
#[derive(Debug, PartialEq, Eq)]
pub enum Said {
    Play,
    Pause,
    /// It lost a picture and wants a keyframe.
    WantsKeyframe,
    /// It ended the session.
    Teardown,
    Something,
}

/// The connection to a receiver.
pub struct Control {
    socket: TcpStream,
    /// Received, but not a whole message yet.
    buffer: Vec<u8>,
    cseq: u32,
    /// The answer to our latest request.
    answer: Option<Response>,
    /// It asked what we can do (M2).
    curious: bool,
    /// It set the stream up (M6), and asked for it (M7).
    set_up: bool,
    playing: bool,
    session: String,
    /// Where it wants the stream, by its SETUP.
    client_port: Option<u16>,
    server_port: u16,
    /// When the last message came.
    heard: Instant,
    stop: Stop,
}

impl Control {
    /// Takes the connection of a receiver, whose stream will come from
    /// `server_port`, and asks it `questions`; also returns its answers.
    pub fn open(
        socket: TcpStream,
        server_port: u16,
        questions: &str,
        stop: &Stop,
    ) -> Result<(Control, String)> {
        socket
            .set_nonblocking(false)
            .and_then(|()| socket.set_nodelay(true))
            .and_then(|()| socket.set_read_timeout(Some(POLL)))
            .and_then(|()| socket.set_write_timeout(Some(WRITE_TIMEOUT)))
            .map_err(|e| Error::io("miracast: socket options", e))?;
        // Eight digits: some receivers cut longer ones.
        let session = 10_000_000 + u32::from_le_bytes(random_array()?) % 90_000_000;
        let mut control = Control {
            socket,
            buffer: Vec::new(),
            cseq: 0,
            answer: None,
            curious: false,
            set_up: false,
            playing: false,
            session: session.to_string(),
            client_port: None,
            server_port,
            heard: Instant::now(),
            stop: stop.clone(),
        };
        let mut hello = control.request("OPTIONS", "*");
        hello.headers.add("Require", WFD);
        control.ask(&hello, "OPTIONS")?;
        control.wait("its OPTIONS", |c| c.curious)?;
        std::thread::sleep(APART);
        let answer = control.ask_with_body("GET_PARAMETER", questions, "its abilities")?;
        let answer = answer.error_for_status("GET_PARAMETER")?;
        let abilities = String::from_utf8_lossy(&answer.body).into_owned();
        Ok((control, abilities))
    }

    /// Our address, by which the receiver knows us.
    pub fn local_ip(&self) -> Result<IpAddr> {
        let addr = self.socket.local_addr();
        Ok(addr.map_err(|e| Error::io("miracast: address", e))?.ip())
    }

    /// Sets the terms and has the receiver ask for the stream. Returns once it
    /// did: with the port to send to, if it named one.
    pub fn start(&mut self, terms: &str) -> Result<Option<u16>> {
        let answer = self.ask_with_body("SET_PARAMETER", terms, "the format")?;
        if !answer.is_success() {
            return Err(Error::unsupported(format!(
                "the receiver refused the picture format that it offered ({} {}); \
                 a lower resolution may work",
                answer.status, answer.reason
            )));
        }
        let trigger = self.ask_with_body("SET_PARAMETER", &trigger("SETUP"), "SETUP")?;
        trigger.error_for_status("wfd_trigger_method: SETUP")?;
        self.wait("SETUP", |c| c.set_up)?;
        self.wait("PLAY", |c| c.playing)?;
        Ok(self.client_port)
    }

    /// Asks whether it is still there. [`heard`](Self::heard) tells whether it
    /// answered; what, does not matter.
    pub fn keep_alive(&mut self) -> Result<()> {
        let request = self.request("GET_PARAMETER", TARGET);
        self.send(&request.to_bytes()?)
    }

    /// Has it end the session: a TEARDOWN follows.
    pub fn trigger_teardown(&mut self) -> Result<()> {
        let request = self.request("SET_PARAMETER", TARGET);
        let request = request.body("text/parameters", trigger("TEARDOWN").into());
        self.send(&request.to_bytes()?)
    }

    /// When it last said anything.
    pub fn heard(&self) -> Instant {
        self.heard
    }

    fn request(&mut self, method: &str, target: &str) -> Request {
        self.cseq += 1;
        let mut request = Request::new(method, target, Version::Rtsp10);
        request.headers.add("CSeq", self.cseq.to_string());
        if self.playing {
            request.headers.add("Session", self.session.clone());
        }
        request
    }

    fn ask_with_body(&mut self, method: &str, body: &str, what: &str) -> Result<Response> {
        let request = self.request(method, TARGET);
        self.ask(&request.body("text/parameters", body.into()), what)
    }

    /// Sends `request` and waits for the answer.
    fn ask(&mut self, request: &Request, what: &str) -> Result<Response> {
        self.answer = None;
        self.send(&request.to_bytes()?)?;
        let what = format!("an answer about {what}");
        self.wait(&what, |c| c.answer.is_some())?;
        self.answer
            .take()
            .ok_or_else(|| Error::protocol("miracast: no answer"))
    }

    /// Reads messages until `done`.
    fn wait(&mut self, what: &str, done: impl Fn(&Control) -> bool) -> Result<()> {
        let until = Instant::now() + PATIENCE;
        while !done(self) {
            if self.stop.requested() {
                return Err(super::stopped());
            }
            if Instant::now() >= until {
                return Err(Error::timeout(format!(
                    "miracast: the receiver did not send {what}"
                )));
            }
            if self.receive()? == Some(Said::Teardown) {
                return Err(super::ended());
            }
        }
        Ok(())
    }

    fn send(&mut self, bytes: &[u8]) -> Result<()> {
        trace!("miracast: > {}", String::from_utf8_lossy(bytes));
        let sent = self.socket.write_all(bytes);
        sent.map_err(|e| Error::io("miracast: write", e))
    }

    /// Takes the next message and answers it. Waits a moment for one; then
    /// `None`. A connection that is closed gives an error of the kind
    /// [`Closed`](crate::ErrorKind::Closed).
    pub fn receive(&mut self) -> Result<Option<Said>> {
        let message = match take_message(&mut self.buffer)? {
            Some(message) => message,
            None => {
                let mut chunk = [0; 4096];
                match self.socket.read(&mut chunk) {
                    Ok(0) => return Err(Error::closed("miracast: the receiver hung up")),
                    Ok(n) => self.buffer.extend_from_slice(&chunk[..n]),
                    Err(e)
                        if matches!(
                            e.kind(),
                            IoError::WouldBlock | IoError::TimedOut | IoError::Interrupted
                        ) => {}
                    Err(e) if e.kind() == IoError::ConnectionReset => {
                        return Err(Error::closed("miracast: the receiver hung up"))
                    }
                    Err(e) => return Err(Error::io("miracast: read", e)),
                }
                match take_message(&mut self.buffer)? {
                    Some(message) => message,
                    None => return Ok(None),
                }
            }
        };
        self.heard = Instant::now();
        match message {
            Message::Request(request) => self.answer(&request).map(Some),
            Message::Response(response) => {
                trace!("miracast: < {} {}", response.status, response.reason);
                let cseq = response.headers.get("cseq").map(str::trim);
                if cseq == Some(self.cseq.to_string().as_str()) {
                    self.answer = Some(response);
                }
                Ok(Some(Said::Something))
            }
        }
    }

    /// Answers a request of the receiver.
    fn answer(&mut self, request: &Request) -> Result<Said> {
        let body = String::from_utf8_lossy(&request.body).to_ascii_lowercase();
        trace!("miracast: < {} {body}", request.method);
        let mut answer = Response::new(Version::Rtsp10, 200, "OK");
        if let Some(cseq) = request.headers.get("cseq") {
            answer.headers.add("CSeq", cseq);
        }
        let session = format!("{};timeout=30", self.session);
        let said = match request.method.as_str() {
            "OPTIONS" => {
                let methods =
                    format!("{WFD}, SETUP, TEARDOWN, PLAY, PAUSE, GET_PARAMETER, SET_PARAMETER");
                answer.headers.add("Public", methods);
                self.curious = true;
                Said::Something
            }
            "SETUP" => {
                let transport = request.headers.get("transport").unwrap_or_default();
                let transport = self.transport(transport);
                answer.headers.add("Session", session);
                answer.headers.add("Transport", transport);
                self.set_up = true;
                Said::Something
            }
            "PLAY" => {
                answer.headers.add("Session", session);
                answer.headers.add("Range", "npt=now-");
                self.playing = true;
                Said::Play
            }
            "PAUSE" => {
                answer.headers.add("Session", session);
                Said::Pause
            }
            "TEARDOWN" => {
                answer.headers.add("Session", session);
                answer.headers.add("Connection", "close");
                Said::Teardown
            }
            "SET_PARAMETER" if body.contains("wfd_idr_request") => Said::WantsKeyframe,
            // Whatever they set or ask, it changes nothing for us.
            "SET_PARAMETER" | "GET_PARAMETER" => Said::Something,
            _ => {
                (answer.status, answer.reason) = (501, "Not Implemented".into());
                Said::Something
            }
        };
        // Without a `Content-Length`, which not every receiver expects.
        self.send(&answer.head()?)?;
        Ok(said)
    }

    /// Our side of the receiver's `Transport`: its ports as it wrote them, and
    /// one or two of ours to match.
    fn transport(&mut self, theirs: &str) -> String {
        let ports = theirs
            .split(';')
            .find_map(|part| part.trim().strip_prefix("client_port="));
        let first = ports.map(|p| p.split_once('-').map_or(p, |(first, _)| first));
        self.client_port = first.and_then(|p| p.parse().ok()).filter(|&p| p != 0);
        let mut ours = "RTP/AVP/UDP;unicast".to_owned();
        if let (Some(_), Some(ports)) = (self.client_port, ports) {
            ours += &format!(";client_port={ports}");
        }
        ours += &format!(";server_port={}", self.server_port);
        if ports.is_some_and(|p| p.contains('-')) {
            ours += &format!("-{}", self.server_port.saturating_add(1));
        }
        ours
    }
}

fn trigger(method: &str) -> String {
    format!("wfd_trigger_method: {method}\r\n")
}

pub(super) enum Message {
    Request(Request),
    Response(Response),
}

/// Takes the first message out of `buffer`, if all of it is there. What is
/// longer than the [`LIMITS`] is an error, so the buffer stays small.
pub(super) fn take_message(buffer: &mut Vec<u8>) -> Result<Option<Message>> {
    // Some put an empty line behind each message.
    let blank = buffer.iter().take_while(|b| b"\r\n".contains(b)).count();
    buffer.drain(..blank);
    let is_response = buffer.starts_with(b"RTSP/");
    let mut conn = Conn::with_limits(Cursor::new(&mut buffer[..]), LIMITS);
    let message = match is_response {
        true => conn.read_response().map(Message::Response),
        false => conn.read_request().map(Message::Request),
    };
    match message {
        Ok(message) => {
            let read = conn.get_ref().position() as usize - conn.buffered().len();
            buffer.drain(..read);
            Ok(Some(message))
        }
        Err(e) if e.kind() == crate::ErrorKind::Closed => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOTH: &[u8] = b"RTSP/1.0 200 OK\r\nCSeq: 2\r\nContent-Length: 4\r\n\r\nbody\r\n\
        SET_PARAMETER rtsp://localhost/wfd1.0 RTSP/1.0\r\ncseq: 7\r\n\r\n";

    fn take_both(buffer: &mut Vec<u8>) -> Vec<String> {
        let mut out = Vec::new();
        while let Some(message) = take_message(buffer).unwrap() {
            out.push(match message {
                Message::Request(r) => r.method,
                Message::Response(r) => String::from_utf8(r.body).unwrap(),
            });
        }
        out
    }

    #[test]
    fn messages_come_in_any_pieces() {
        assert_eq!(take_both(&mut BOTH.to_vec()), ["body", "SET_PARAMETER"]);
        let mut buffer = Vec::new();
        let mut seen = Vec::new();
        for byte in BOTH {
            buffer.push(*byte);
            seen.extend(take_both(&mut buffer));
        }
        assert_eq!(seen, ["body", "SET_PARAMETER"]);
        assert!(buffer.is_empty());
    }

    #[test]
    fn nobody_can_fill_the_memory() {
        let long = |line: &str| line.repeat(1000).into_bytes();
        let huge = b"OPTIONS * RTSP/1.0\r\nContent-Length: 999999999\r\n\r\n";
        for mut endless in [
            vec![b'x'; 5 << 10],
            [b"OPTIONS * RTSP/1.0\r\n".to_vec(), long("a: b\r\n")].concat(),
            [b"RTSP/1.0 200 OK\r\n".to_vec(), long("x")].concat(),
            huge.to_vec(),
        ] {
            endless.resize(endless.len().max(5 << 10), b'x');
            assert!(take_message(&mut endless).is_err());
        }
        // Garbage of any kind is no panic.
        let mut rng = crate::codec::fuzz::Rng::new(3);
        for _ in 0..2000 {
            let mut message = BOTH.to_vec();
            for _ in 0..3 {
                let at = rng.byte() as usize % message.len();
                message[at] = rng.byte();
            }
            while let Ok(Some(_)) = take_message(&mut message) {}
        }
    }
}
