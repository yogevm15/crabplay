//! A small HTTP server for one session: a receiver that plays files fetches
//! them from here.
//!
//! It listens on the address that reaches the receiver and answers nobody
//! else. Its URLs cannot be guessed and do not say what the file is called.
//!
//! Players open several connections at a time, read the end of a file before
//! its start, and hang up in the middle. One that is paused stops reading for
//! as long as the user likes. So each connection has a thread that waits for
//! its receiver without a limit, but never longer than the server lives.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use socket2::{SockRef, TcpKeepalive};

use crate::crypto::ring::random_array;
use crate::error::{Error, Result};
use crate::net::http::{Conn, Headers, Request, Response, Version};
use crate::net::iface;
use crate::net::target::Target;
use crate::types::Protocol;
use crate::util::hex;
use crate::util::stop::Stop;
use crate::util::thread::join_until;

/// Players open two to four; the rest is for those they forget to close.
const MAX_CONNECTIONS: usize = 16;
/// How long a connection may stay open without a request.
const IDLE: Duration = Duration::from_secs(30);
/// When to ask a receiver that reads nothing whether it is still there: it
/// may have been switched off while it was paused.
const KEEPALIVE: Duration = Duration::from_secs(30);
/// The longest pause before a socket is tried again.
const MAX_PAUSE: Duration = Duration::from_millis(50);
/// How long the server waits for its connections when it stops. They need
/// longer only when reading the file itself hangs.
const STOP_WAIT: Duration = Duration::from_secs(1);
const CHUNK: usize = 64 * 1024;
/// The kernel's send buffer for a body that is made while it is sent. Left to
/// itself it grows to megabytes, and what waits in there can no longer be left
/// out when the network is slow.
const LIVE_BUFFER: usize = 128 * 1024;

/// The receiver may be a web page (Google Cast), which can read only what
/// these allow.
const CORS: [(&str, &str); 4] = [
    ("Access-Control-Allow-Origin", "*"),
    ("Access-Control-Allow-Methods", "GET, HEAD, OPTIONS"),
    (
        "Access-Control-Allow-Headers",
        "Content-Type, Range, Accept-Encoding",
    ),
    (
        "Access-Control-Expose-Headers",
        "Content-Length, Content-Range, Accept-Ranges",
    ),
];

/// What can be fetched.
pub trait Body: Send + Sync {
    /// Its bytes; `None` for one that is made while it is sent.
    fn size(&self) -> Option<u64>;

    /// Reads it from `from` on, which is 0 without a [size](Self::size). Each
    /// connection has a reader of its own and drops it when it is done.
    fn open(&self, from: u64) -> Result<Box<dyn Read + Send>>;
}

/// A file as it is.
pub struct FileBody {
    file: Arc<File>,
    size: u64,
}

impl FileBody {
    /// Fails for what cannot be read at any position, such as a pipe.
    pub fn new(mut file: File) -> Result<FileBody> {
        let size = file
            .seek(SeekFrom::End(0))
            .map_err(|e| Error::io("the file cannot be read from any position", e))?;
        Ok(FileBody {
            file: Arc::new(file),
            size,
        })
    }
}

impl Body for FileBody {
    fn size(&self) -> Option<u64> {
        Some(self.size)
    }

    fn open(&self, from: u64) -> Result<Box<dyn Read + Send>> {
        Ok(Box::new(FileReader {
            file: self.file.clone(),
            position: from,
        }))
    }
}

/// Reads at a position of its own: several read the file at once.
struct FileReader {
    file: Arc<File>,
    position: u64,
}

impl Read for FileReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        #[cfg(unix)]
        let n = std::os::unix::fs::FileExt::read_at(&*self.file, buf, self.position)?;
        #[cfg(windows)]
        let n = std::os::windows::fs::FileExt::seek_read(&*self.file, buf, self.position)?;
        self.position += n as u64;
        Ok(n)
    }
}

/// Something to fetch, and the headers it comes with: `Content-Type` and what
/// the protocol adds. With `Connection: close`, a body without a size ends
/// with the connection instead of being chunked.
pub struct Resource {
    pub body: Arc<dyn Body>,
    pub headers: Headers,
}

struct Shared {
    /// The receiver, and where it reaches the server.
    receiver: Target,
    addr: SocketAddr,
    resources: Mutex<HashMap<String, Arc<Resource>>>,
    asked: AtomicBool,
    stop: Stop,
}

impl Shared {
    /// Whether `from` is the receiver, or belongs to it. The speakers of a
    /// Google Cast group may fetch on their own; nobody says which they are,
    /// only that they are on the same network.
    fn knows(&self, from: IpAddr) -> bool {
        let found = self.receiver.receiver.as_ref();
        let group = self.receiver.protocol == Protocol::Cast
            && found.is_some_and(|r| r.cast.as_ref().is_some_and(|c| c.group));
        self.receiver.is_at(from) || group && iface::is_neighbour(self.addr.ip(), from)
    }

    fn resources(&self) -> MutexGuard<'_, HashMap<String, Arc<Resource>>> {
        self.resources.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The server. Dropping it ends the responses under way.
pub struct MediaServer {
    shared: Arc<Shared>,
    listener: Option<JoinHandle<()>>,
}

impl MediaServer {
    /// Listens where `receiver` can reach it.
    pub fn start(receiver: &Target) -> Result<MediaServer> {
        let failed = |e| Error::io("listen for the receiver", e);
        let local = iface::local_addr_for(receiver.addr.ip())?;
        let listener = TcpListener::bind((local, iface::PORT))
            .or_else(|_| TcpListener::bind((local, 0)))
            .map_err(failed)?;
        listener.set_nonblocking(true).map_err(failed)?;
        let addr = listener.local_addr().map_err(failed)?;
        let shared = Arc::new(Shared {
            receiver: receiver.clone(),
            addr,
            resources: Mutex::default(),
            asked: AtomicBool::new(false),
            stop: Stop::new(),
        });
        let s = shared.clone();
        let thread = std::thread::Builder::new()
            .name("media-server".into())
            .spawn(move || listen(&listener, &s))
            .map_err(failed)?;
        Ok(MediaServer {
            shared,
            listener: Some(thread),
        })
    }

    /// See [`Shelf::add`].
    pub fn add(&self, resource: Resource, extension: &str) -> Result<String> {
        self.shelf().add(resource, extension)
    }

    /// Offers nothing any more, until something is added again. That is then at
    /// the address which this computer has by now.
    pub fn renew(&mut self) -> Result<()> {
        let receiver = &self.shared.receiver;
        if iface::local_addr_for(receiver.addr.ip())? == self.shared.addr.ip() {
            self.shared.resources().clear();
        } else {
            *self = MediaServer::start(&receiver.clone())?;
        }
        Ok(())
    }

    /// See [`Shelf::asked`].
    pub fn asked(&self) -> bool {
        self.shelf().asked()
    }

    /// For a player that adds more while the file plays.
    pub fn shelf(&self) -> Shelf {
        Shelf(self.shared.clone())
    }
}

/// What the URLs of all servers of this process have in common. Their
/// addresses do not: the computer may get another one while it is offline.
fn mark() -> Result<&'static str> {
    static MARK: OnceLock<String> = OnceLock::new();
    let new = hex::encode(&random_array::<8>()?);
    Ok(MARK.get_or_init(|| new))
}

/// Whether `url`, in the words of a receiver, was one of ours at any time.
pub fn is_ours(url: &str) -> bool {
    mark().is_ok_and(|mark| url.contains(mark))
}

/// What a server has to offer. It does not keep the server running.
#[derive(Clone)]
pub struct Shelf(Arc<Shared>);

impl Shelf {
    /// Serves `resource` and returns its URL, a new one each time: players
    /// keep what they fetched by URL. It ends in `.extension`, which some
    /// players go by.
    pub fn add(&self, resource: Resource, extension: &str) -> Result<String> {
        let name = hex::encode(&random_array::<8>()?);
        let path = format!("/{}{name}.{extension}", mark()?);
        let url = format!("http://{}{path}", self.0.addr);
        self.0.resources().insert(path, Arc::new(resource));
        Ok(url)
    }

    /// Whether the receiver asked for anything yet. If not, something between
    /// the two, such as a firewall, may be in the way.
    pub fn asked(&self) -> bool {
        self.0.asked.load(Ordering::Relaxed)
    }

    /// The error for a receiver that never [asked](Self::asked).
    pub fn blocked(&self) -> Error {
        let port = self.0.addr.port();
        Error::unsupported(format!(
            "the receiver cannot fetch anything from this computer: if there is a firewall, \
             allow CrabPlay in it (TCP port {port})"
        ))
        .with_code("blocked")
    }

    /// Whether `url` leads here, also in the words of a receiver.
    pub fn has(&self, url: &str) -> bool {
        url.contains(&format!("//{}/", self.0.addr))
    }
}

impl Drop for MediaServer {
    fn drop(&mut self) {
        self.shared.stop.request();
        if let Some(t) = self.listener.take() {
            let _ = t.join();
        }
    }
}

/// Accepts connections until the server stops, then waits for them to end.
fn listen(listener: &TcpListener, shared: &Arc<Shared>) {
    let mut connections: Vec<JoinHandle<()>> = Vec::new();
    while !shared.stop.requested() {
        let (socket, from) = match listener.accept() {
            Ok(accepted) => accepted,
            Err(e) => {
                if e.kind() != io::ErrorKind::WouldBlock {
                    debug!("media server: {e}");
                }
                std::thread::sleep(MAX_PAUSE);
                continue;
            }
        };
        connections.retain(|c| !c.is_finished());
        if !shared.knows(from.ip()) {
            debug!("media server: {} is not the receiver", from.ip());
            continue;
        }
        if connections.len() >= MAX_CONNECTIONS {
            debug!("media server: too many connections");
            continue;
        }
        let s = shared.clone();
        let spawned = std::thread::Builder::new()
            .name("media-connection".into())
            .spawn(move || {
                // Players hang up whenever they like.
                if let Err(e) = converse(socket, &s) {
                    debug!("media server: {e}");
                }
            });
        match spawned {
            Ok(c) => connections.push(c),
            Err(e) => warn!("media server: {e}"),
        }
    }
    let deadline = Instant::now() + STOP_WAIT;
    for c in connections {
        join_until(c, deadline);
    }
}

/// A connection whose waits end when the server stops. It polls: closing a
/// socket from another thread does not wake a blocked one on Windows.
struct Client {
    socket: TcpStream,
    stop: Stop,
}

impl Client {
    /// Repeats `io` until the socket is ready for it, for at most `limit`.
    fn wait(
        &self,
        limit: Option<Duration>,
        mut io: impl FnMut(&TcpStream) -> io::Result<usize>,
    ) -> io::Result<usize> {
        let since = Instant::now();
        let mut pause = Duration::from_millis(1);
        loop {
            if self.stop.requested() {
                return Err(io::Error::other("the server stopped"));
            }
            match io(&self.socket) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                result => return result,
            }
            if limit.is_some_and(|l| since.elapsed() >= l) {
                return Err(io::ErrorKind::TimedOut.into());
            }
            std::thread::sleep(pause);
            pause = (pause * 2).min(MAX_PAUSE);
        }
    }
}

impl Read for Client {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.wait(Some(IDLE), |mut socket| socket.read(buf))
    }
}

impl Write for Client {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.wait(None, |mut socket| socket.write(buf))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Answers the requests of one connection.
fn converse(socket: TcpStream, shared: &Shared) -> Result<()> {
    socket
        .set_nonblocking(true)
        .and_then(|()| socket.set_nodelay(true))
        .and_then(|()| {
            let keepalive = TcpKeepalive::new().with_time(KEEPALIVE);
            SockRef::from(&socket).set_tcp_keepalive(&keepalive)
        })
        .map_err(|e| Error::io("socket options", e))?;
    let mut conn = Conn::new(Client {
        socket,
        stop: shared.stop.clone(),
    });
    loop {
        let request = conn.read_request()?;
        shared.asked.store(true, Ordering::Relaxed);
        let resource = shared.resources().get(&request.target).cloned();
        let (mut response, part) = answer(&request, resource.as_deref());
        debug!(
            "media server: {} {:?}: {}",
            request.method,
            request.headers.get("Range"),
            response.status
        );
        if request.version == Version::Http10 || closes(&request.headers) {
            response.headers.set("Connection", "close");
        }
        let last = closes(&response.headers);
        match part {
            None => conn.send_response(&response)?,
            Some(part) => {
                let chunked = part.len.is_none() && !last;
                if chunked {
                    response.headers.set("Transfer-Encoding", "chunked");
                }
                if part.len.is_none() {
                    let socket = SockRef::from(&conn.get_mut().socket);
                    let limited = socket.set_send_buffer_size(LIVE_BUFFER);
                    limited.map_err(|e| Error::io("socket options", e))?;
                }
                let data = (request.method != "HEAD").then(|| part.body.open(part.from));
                let data = data.transpose()?;
                conn.get_mut().write_all(&response.head()?)?;
                if let Some(data) = data {
                    send(conn.get_mut(), data, part.len, chunked)?;
                }
            }
        }
        if last {
            return Ok(());
        }
    }
}

/// Whether the connection ends with this message.
fn closes(headers: &Headers) -> bool {
    headers
        .get("Connection")
        .is_some_and(|c| c.split(',').any(|c| c.trim().eq_ignore_ascii_case("close")))
}

/// The bytes that go with a response.
struct Part<'a> {
    body: &'a dyn Body,
    from: u64,
    /// `None`: until it ends.
    len: Option<u64>,
}

/// The response to `request` for the `resource` it names.
fn answer<'a>(request: &Request, resource: Option<&'a Resource>) -> (Response, Option<Part<'a>>) {
    let respond = |status, reason| {
        let mut r = Response::new(Version::Http11, status, reason);
        for (name, value) in CORS {
            r.headers.set(name, value);
        }
        r
    };
    let resource = match (request.method.as_str(), resource) {
        ("GET" | "HEAD", Some(resource)) => resource,
        ("GET" | "HEAD", None) => return (respond(404, "Not Found"), None),
        ("OPTIONS", _) => return (respond(204, "No Content"), None),
        _ => return (respond(405, "Method Not Allowed"), None),
    };
    let body = &*resource.body;
    let (mut response, part) = match body.size() {
        None => {
            let mut r = respond(200, "OK");
            r.headers.set("Accept-Ranges", "none");
            let len = None;
            (r, Part { body, from: 0, len })
        }
        Some(size) => {
            let (mut r, from, len) = match range(request.headers.get("Range"), size) {
                Range::Whole => (respond(200, "OK"), 0, size),
                Range::Part(first, last) => {
                    let mut r = respond(206, "Partial Content");
                    let part = format!("bytes {first}-{last}/{size}");
                    r.headers.set("Content-Range", part);
                    (r, first, last - first + 1)
                }
                Range::Outside => {
                    let mut r = respond(416, "Range Not Satisfiable");
                    r.headers.set("Content-Range", format!("bytes */{size}"));
                    return (r, None);
                }
            };
            r.headers.set("Accept-Ranges", "bytes");
            r.headers.set("Content-Length", len.to_string());
            let len = Some(len);
            (r, Part { body, from, len })
        }
    };
    for (name, value) in resource.headers.iter() {
        response.headers.set(name, value);
    }
    (response, Some(part))
}

/// What a request asks for of a body.
#[derive(Debug, PartialEq, Eq)]
enum Range {
    Whole,
    /// The first and the last byte.
    Part(u64, u64),
    /// Nothing that is there.
    Outside,
}

/// Reads a `Range` header: `bytes=a-b`, `bytes=a-`, or `bytes=-n` for the
/// last `n` bytes. What makes no sense, or asks for several parts, gets the
/// whole.
fn range(header: Option<&str>, size: u64) -> Range {
    let Some((first, last)) = header
        .and_then(|h| h.trim().strip_prefix("bytes="))
        .and_then(|h| h.split_once('-'))
    else {
        return Range::Whole;
    };
    let (first, last) = (first.trim(), last.trim());
    let end = match last {
        "" => Ok(u64::MAX),
        last => last.parse(),
    };
    let part = match first {
        "" => last.parse().map(|n| (size.saturating_sub(n), u64::MAX)),
        first => first.parse().and_then(|first| Ok((first, end?))),
    };
    match part {
        Ok((first, last)) if first <= last && first < size => {
            Range::Part(first, last.min(size - 1))
        }
        Ok((first, last)) if first <= last => Range::Outside,
        _ => Range::Whole,
    }
}

/// Sends `len` bytes of `data`, or all there are. What there is goes out at
/// once: a stream made on the fly is not held back to fill a block.
fn send(
    client: &mut Client,
    mut data: Box<dyn Read + Send>,
    mut len: Option<u64>,
    chunked: bool,
) -> Result<()> {
    let mut buf = vec![0; CHUNK];
    let mut chunk = Vec::new();
    loop {
        let want = len.map_or(CHUNK, |len| len.min(CHUNK as u64) as usize);
        if want == 0 {
            return Ok(());
        }
        let n = data.read(&mut buf[..want])?;
        if n == 0 && len.is_some() {
            // Hanging up is how the receiver learns of it.
            return Err(Error::closed("the file ended early"));
        }
        if chunked {
            chunk.clear();
            chunk.extend_from_slice(format!("{n:x}\r\n").as_bytes());
            chunk.extend_from_slice(&buf[..n]);
            chunk.extend_from_slice(b"\r\n");
            client.write_all(&chunk)?;
        } else {
            client.write_all(&buf[..n])?;
        }
        if n == 0 {
            return Ok(());
        }
        len = len.map(|len| len - n as u64);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::receiver::{tests::cast, Receiver};
    use crate::net::target::Place;
    use std::sync::mpsc;

    /// A receiver at this address, whose record lists `others`, too.
    fn receiver(ip: [u8; 4], others: &[[u8; 4]]) -> Target {
        let mut cast = cast("TV", &IpAddr::from(ip).to_string());
        cast.endpoint
            .addrs
            .extend(others.iter().map(|ip| IpAddr::from(*ip)));
        let found = Receiver {
            cast: Some(cast),
            ..Receiver::default()
        };
        Place::Found(Box::new(found))
            .target(Protocol::Cast)
            .unwrap()
    }

    /// A server for the tests' own address with `body` on it, and the path.
    fn serve(body: impl Body + 'static, headers: &[(&str, &str)]) -> (MediaServer, String) {
        let server = MediaServer::start(&receiver([127, 0, 0, 1], &[])).unwrap();
        let mut resource = Resource {
            body: Arc::new(body),
            headers: Headers::new(),
        };
        for (name, value) in headers {
            resource.headers.set(*name, *value);
        }
        let url = server.add(resource, "mp4").unwrap();
        let host = format!("http://{}", server.shared.addr);
        let path = url.strip_prefix(&host).unwrap().to_owned();
        (server, path)
    }

    fn connect(server: &MediaServer) -> Conn<TcpStream> {
        let socket = TcpStream::connect(server.shared.addr).unwrap();
        let timeout = Some(Duration::from_secs(20));
        socket.set_read_timeout(timeout).unwrap();
        Conn::new(socket)
    }

    fn get(conn: &mut Conn<TcpStream>, path: &str, range: Option<&str>) -> Response {
        let mut request = Request::new("GET", path, Version::Http11);
        if let Some(range) = range {
            request = request.header("Range", range);
        }
        conn.request(&request).unwrap()
    }

    /// Sends `request` and reads all that comes until the connection ends.
    fn raw(server: &MediaServer, request: &str) -> String {
        let mut socket = connect(server).into_parts().0;
        socket.write_all(request.as_bytes()).unwrap();
        let mut answer = String::new();
        socket.read_to_string(&mut answer).unwrap();
        answer
    }

    /// `text`, without telling its size, and then nothing or without an end.
    struct Stream {
        text: &'static str,
        endless: bool,
        /// Hears when a reader is dropped.
        dropped: mpsc::Sender<()>,
    }

    impl Stream {
        fn new(text: &'static str, endless: bool) -> (Stream, mpsc::Receiver<()>) {
            let (dropped, heard) = mpsc::channel();
            let stream = Stream {
                text,
                endless,
                dropped,
            };
            (stream, heard)
        }
    }

    struct StreamReader(Box<dyn Read + Send>, mpsc::Sender<()>);

    impl Read for StreamReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.0.read(buf)
        }
    }

    impl Drop for StreamReader {
        fn drop(&mut self) {
            let _ = self.1.send(());
        }
    }

    impl Body for Stream {
        fn size(&self) -> Option<u64> {
            None
        }

        fn open(&self, _: u64) -> Result<Box<dyn Read + Send>> {
            let data: Box<dyn Read + Send> = match self.endless {
                true => Box::new(io::repeat(0)),
                false => Box::new(self.text.as_bytes()),
            };
            Ok(Box::new(StreamReader(data, self.dropped.clone())))
        }
    }

    #[test]
    fn a_file_in_parts_over_one_connection() {
        let data: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let dir = crate::storage::tests::temp_dir("serve");
        let path = dir.join("My holiday.mp4");
        std::fs::write(&path, &data).unwrap();
        let body = FileBody::new(File::open(&path).unwrap()).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        let (server, path) = serve(body, &[("Content-Type", "video/mp4")]);
        assert!(!server.asked());

        let mut conn = connect(&server);
        let whole = get(&mut conn, &path, None);
        assert!(server.asked());
        assert_eq!((whole.status, &whole.body), (200, &data));
        assert_eq!(whole.headers.get("Content-Type"), Some("video/mp4"));
        assert_eq!(whole.headers.get("Accept-Ranges"), Some("bytes"));
        let part = get(&mut conn, &path, Some("bytes=199990-"));
        assert_eq!((part.status, &part.body[..]), (206, &data[199_990..]));
        assert_eq!(
            part.headers.get("Content-Range"),
            Some("bytes 199990-199999/200000")
        );
        let outside = get(&mut conn, &path, Some("bytes=200000-"));
        assert_eq!(outside.status, 416);
        assert_eq!(outside.headers.get("Content-Range"), Some("bytes */200000"));
        // A web page has to be allowed to see even that.
        for r in [&whole, &part, &outside] {
            assert_eq!(r.headers.get("Access-Control-Allow-Origin"), Some("*"));
        }
        // The other connection reads on its own.
        assert_eq!(get(&mut connect(&server), &path, None).body, data);
    }

    #[test]
    fn a_new_one_offers_nothing_and_is_where_this_computer_is() {
        let (mut server, path) = serve(Stream::new("film", false).0, &[]);
        let get = |server: &MediaServer| raw(server, &format!("GET {path} HTTP/1.0\r\n\r\n"));
        assert!(get(&server).starts_with("HTTP/1.1 200 "));
        let before = server.shared.addr;
        server.renew().unwrap();
        assert_eq!(server.shared.addr, before);
        assert!(get(&server).starts_with("HTTP/1.1 404 "));

        // It had another address when that one began.
        let mut old = MediaServer {
            shared: Arc::new(Shared {
                receiver: receiver([127, 0, 0, 1], &[]),
                addr: ([127, 0, 0, 9], 1).into(),
                resources: Mutex::default(),
                asked: AtomicBool::new(false),
                stop: Stop::new(),
            }),
            listener: None,
        };
        old.renew().unwrap();
        assert!(get(&old).starts_with("HTTP/1.1 404 "));
    }

    #[test]
    fn urls_cannot_be_guessed_and_tell_nothing() {
        let (server, path) = serve(Stream::new("x", false).0, &[]);
        let (token, extension) = path[1..].split_once('.').unwrap();
        assert_eq!((token.len(), extension), (32, "mp4"));
        let mut conn = connect(&server);
        for wrong in ["/", "/x", "/../../etc/passwd", &path[..path.len() - 1]] {
            let r = get(&mut conn, wrong, None);
            assert_eq!((r.status, r.body.len()), (404, 0), "{wrong}");
        }
        assert_eq!(get(&mut conn, &path, None).status, 200);
    }

    #[test]
    fn only_the_receiver_is_answered() {
        let (server, _) = serve(Stream::new("x", false).0, &[]);
        let other = MediaServer::start(&receiver([127, 0, 0, 2], &[])).unwrap();
        assert_ne!(raw(&server, "GET / HTTP/1.0\r\n\r\n"), "");
        let mut stranger = connect(&other).into_parts().0;
        // It may be gone before it could ask.
        let _ = stranger.write_all(b"GET / HTTP/1.0\r\n\r\n");
        let mut answer = Vec::new();
        let _ = stranger.read_to_end(&mut answer);
        assert_eq!(answer, b"");
        assert!(!other.asked());
    }

    #[test]
    fn a_firewall_can_have_a_rule_for_it() {
        let servers = [(); 2].map(|()| MediaServer::start(&receiver([127, 0, 0, 1], &[])).unwrap());
        // One has it, or somebody else on this computer.
        assert!(TcpListener::bind(("127.0.0.1", iface::PORT)).is_err());
        let ports = servers.each_ref().map(|s| s.shared.addr.port());
        assert_ne!(ports[0], ports[1]);
        for (server, port) in servers.iter().zip(ports) {
            assert_ne!(raw(server, "GET / HTTP/1.0\r\n\r\n"), "");
            let e = server.shelf().blocked();
            assert!(e.to_string().contains(&port.to_string()), "{e}");
        }
    }

    #[test]
    fn a_receiver_may_have_several_addresses() {
        let tv = receiver([127, 0, 0, 2], &[[127, 0, 0, 1]]);
        let mut group = receiver([127, 0, 0, 2], &[]);
        let found = group.receiver.as_mut().unwrap();
        found.cast.as_mut().unwrap().group = true;
        for receiver in [tv, group] {
            let server = MediaServer::start(&receiver).unwrap();
            assert_ne!(raw(&server, "GET / HTTP/1.0\r\n\r\n"), "");
            assert!(server.asked());
        }
    }

    #[test]
    fn head_and_options_send_no_body() {
        let (body, opened) = Stream::new("x", false);
        let (server, path) = serve(body, &[]);
        let request = |method| format!("{method} {path} HTTP/1.1\r\nConnection: close\r\n\r\n");
        let head = raw(&server, &request("HEAD"));
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
        assert!(head.ends_with("\r\n\r\n"), "{head}");
        let options = raw(&server, &request("OPTIONS"));
        assert!(options.starts_with("HTTP/1.1 204 No Content\r\n"));
        assert!(options.contains("Access-Control-Allow-Headers: Content-Type, Range"));
        assert!(raw(&server, &request("POST")).starts_with("HTTP/1.1 405 "));
        // An encoder behind it would not have been started.
        drop(server);
        assert!(opened.recv().is_err());
    }

    #[test]
    fn a_stream_is_chunked_or_ends_with_the_connection() {
        let close = [("Connection", "close")];
        for (version, headers, chunked) in [
            ("1.1", &[][..], true),
            ("1.1", &close, false),
            ("1.0", &[], false),
        ] {
            let (server, path) = serve(Stream::new("hello", false).0, headers);
            let mut conn = connect(&server).into_parts().0;
            // Without a length, there are no parts either.
            let request = format!("GET {path} HTTP/{version}\r\nRange: bytes=2-\r\n\r\n");
            conn.write_all(request.as_bytes()).unwrap();
            if chunked {
                // The connection stays: this answers after the stream.
                conn.write_all(b"GET /x HTTP/1.0\r\n\r\n").unwrap();
            }
            let mut answer = String::new();
            conn.read_to_string(&mut answer).unwrap();
            assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");
            assert!(answer.contains("Accept-Ranges: none\r\n"), "{answer}");
            assert!(!answer.contains("Content-Length: 5"), "{answer}");
            let (head, body) = answer.split_once("\r\n\r\n").unwrap();
            assert_eq!(head.contains("Transfer-Encoding: chunked"), chunked);
            if chunked {
                let end = "5\r\nhello\r\n0\r\n\r\nHTTP/1.1 404 ";
                assert!(body.starts_with(end), "{body}");
            } else {
                assert_eq!(body, "hello");
            }
        }
    }

    /// Says it is larger than it is.
    struct Cut;

    impl Body for Cut {
        fn size(&self) -> Option<u64> {
            Some(5 << 30)
        }

        fn open(&self, from: u64) -> Result<Box<dyn Read + Send>> {
            assert_eq!(from, (5 << 30) - 10);
            Ok(Box::new(&b"hello"[..]))
        }
    }

    #[test]
    fn a_file_that_ends_early_ends_the_connection() {
        let (server, path) = serve(Cut, &[]);
        let request = format!("GET {path} HTTP/1.1\r\nRange: bytes=-10\r\n\r\n");
        let answer = raw(&server, &request);
        assert!(answer.contains("Content-Range: bytes 5368709110-5368709119/5368709120\r\n"));
        assert!(answer.contains("Content-Length: 10\r\n"));
        assert!(answer.ends_with("\r\n\r\nhello"));
    }

    #[test]
    fn dropping_the_server_ends_what_it_sends() {
        let (body, dropped) = Stream::new("", true);
        let (server, path) = serve(body, &[]);
        // As a TV that is paused: it asks, and then reads nothing.
        let mut paused = connect(&server).into_parts().0;
        let request = format!("GET {path} HTTP/1.1\r\n\r\n");
        paused.write_all(request.as_bytes()).unwrap();
        paused.read_exact(&mut [0; 100]).unwrap();
        let _silent = connect(&server);
        std::thread::sleep(Duration::from_millis(200));
        assert!(dropped.try_recv().is_err());
        let addr = server.shared.addr;
        let start = Instant::now();
        drop(server);
        assert!(start.elapsed() < STOP_WAIT, "{:?}", start.elapsed());
        dropped.try_recv().unwrap();
        // Nobody has the file any more, not even if another test got the port
        // by now.
        if let Ok(mut other) = TcpStream::connect(addr) {
            let _ = other.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = other.write_all(request.as_bytes());
            let mut answer = Vec::new();
            let _ = other.read_to_end(&mut answer);
            assert!(!answer.starts_with(b"HTTP/1.1 200"));
        }
    }

    #[test]
    fn connections_are_limited() {
        let (server, path) = serve(Stream::new("x", false).0, &[]);
        let mut all: Vec<_> = (0..MAX_CONNECTIONS).map(|_| connect(&server)).collect();
        // They are served in the order they came: all are taken by now.
        assert_eq!(get(&mut all[MAX_CONNECTIONS - 1], &path, None).status, 200);
        let mut refused = connect(&server);
        let request = Request::new("GET", &path, Version::Http11);
        assert!(refused.request(&request).is_err());
        // One that ends makes room.
        all.pop();
        let start = Instant::now();
        while connect(&server).request(&request).is_err() {
            assert!(start.elapsed() < Duration::from_secs(10));
        }
    }

    #[test]
    fn ranges() {
        for (header, want) in [
            ("bytes=0-", Range::Part(0, 99)),
            ("bytes=0-0", Range::Part(0, 0)),
            ("bytes=10-19", Range::Part(10, 19)),
            (" bytes=90-1000 ", Range::Part(90, 99)),
            ("bytes=-5", Range::Part(95, 99)),
            ("bytes=-500", Range::Part(0, 99)),
            ("bytes=100-", Range::Outside),
            ("bytes=100-200", Range::Outside),
            ("bytes=-0", Range::Outside),
            ("bytes=20-10", Range::Whole),
            ("bytes=0-1,5-6", Range::Whole),
            ("bytes=a-b", Range::Whole),
            ("bytes=-", Range::Whole),
            ("lines=1-2", Range::Whole),
        ] {
            assert_eq!(range(Some(header), 100), want, "{header}");
        }
        assert_eq!(range(None, 100), Range::Whole);
        assert_eq!(range(None, 0), Range::Whole);
        assert_eq!(range(Some("bytes=0-"), 0), Range::Outside);
    }

    #[cfg(unix)]
    #[test]
    fn a_pipe_is_no_file() {
        let (reader, _writer) = io::pipe().unwrap();
        let file = File::from(std::os::fd::OwnedFd::from(reader));
        assert!(FileBody::new(file).is_err());
    }
}
