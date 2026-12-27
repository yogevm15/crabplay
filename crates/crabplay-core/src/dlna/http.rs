//! Talking HTTP to a device: one connection for each request.

use std::fmt;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use crate::error::{Error, Result};
use crate::net::http::{Conn, Limits, Request, Response, Version};
use crate::net::target::UNREACHABLE;
use crate::util::stop::Stop;

/// A device on the same network connects at once, if it is there.
const CONNECT: Duration = Duration::from_secs(2);
/// The longest pause before a socket is tried again.
const MAX_PAUSE: Duration = Duration::from_millis(20);
/// Descriptions have a few KB; long lists of formats get to 20.
const MAX_BODY: usize = 256 * 1024;
const MAX_PATH: usize = 1024;

/// What we call ourselves, to devices.
pub const AGENT: &str = concat!("UPnP/1.0 CrabPlay/", env!("CARGO_PKG_VERSION"));

/// A URL on a device, with its address instead of a name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Url {
    pub addr: SocketAddr,
    path: String,
}

impl Url {
    /// `http://192.168.1.20:9197/dmr`.
    pub fn parse(url: &str) -> Option<Url> {
        let (host, path) = split(url)?;
        let addr = match host.parse() {
            Ok(addr) => addr,
            Err(_) => SocketAddr::new(host.parse().ok()?, 80),
        };
        Url::new(addr, path)
    }

    fn new(addr: SocketAddr, path: &str) -> Option<Url> {
        // Some devices write their addresses into names with spaces.
        let path = path.split('#').next()?.replace(' ', "%20");
        let printable = path.bytes().all(|b| b.is_ascii_graphic());
        (printable && path.len() <= MAX_PATH).then(|| Url {
            addr,
            path: if path.is_empty() { "/".into() } else { path },
        })
    }

    /// What `reference` in the document at this URL means. Whatever host it
    /// names, it stays on this one: a device does not get to say whom else we
    /// send requests to, and some write a name that nobody can resolve.
    pub fn join(&self, reference: &str) -> Option<Url> {
        let reference = reference.trim();
        if let Some((host, path)) = split(reference) {
            let port = host.rsplit_once(':').map_or(Ok(80), |(_, p)| p.parse());
            return Url::new(SocketAddr::new(self.addr.ip(), port.ok()?), path);
        }
        match reference.starts_with('/') {
            true => Url::new(self.addr, reference),
            false => {
                let path = self.path.split('?').next()?;
                let folder = &path[..=path.rfind('/')?];
                Url::new(self.addr, &format!("{folder}{reference}"))
            }
        }
    }

    pub fn request(&self, method: &str) -> Request {
        let mut request = Request::new(method, &self.path, Version::Http11);
        request
            .headers
            .set("Host", self.addr.to_string())
            .set("Connection", "close")
            .set("User-Agent", AGENT);
        request
    }
}

impl fmt::Display for Url {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "http://{}{}", self.addr, self.path)
    }
}

/// The host and the path of an absolute URL.
fn split(url: &str) -> Option<(&str, &str)> {
    let scheme = url.get(..7)?;
    let rest = &url[7..];
    let at = rest.find(['/', '?']).unwrap_or(rest.len());
    scheme
        .eq_ignore_ascii_case("http://")
        .then(|| rest.split_at(at))
}

/// Sends `request` to the server of `url` and returns the answer, all within
/// `limit`. Gives up when `stop` is requested.
pub fn exchange(url: &Url, request: &Request, limit: Duration, stop: &Stop) -> Result<Response> {
    let until = Instant::now() + limit;
    let failed = |e| Error::io(format!("connect to {}", url.addr), e).with_code(UNREACHABLE);
    let socket = TcpStream::connect_timeout(&url.addr, CONNECT.min(limit)).map_err(failed)?;
    socket.set_nonblocking(true).map_err(failed)?;
    let device = Device {
        socket,
        until,
        stop: stop.clone(),
    };
    let limits = Limits {
        max_body: MAX_BODY,
        ..Limits::default()
    };
    let mut conn = Conn::with_limits(device, limits);
    conn.send_request(request)?;
    loop {
        let response = conn.read_last_response()?;
        if response.status >= 200 {
            return Ok(response);
        }
    }
}

/// A connection that ends in time, also when the device sends one byte after
/// the other.
struct Device {
    socket: TcpStream,
    until: Instant,
    stop: Stop,
}

impl Device {
    /// Repeats `io` until the socket is ready for it.
    fn wait(&self, mut io: impl FnMut(&TcpStream) -> io::Result<usize>) -> io::Result<usize> {
        let mut pause = Duration::from_millis(1);
        loop {
            if self.stop.requested() {
                return Err(io::ErrorKind::ConnectionAborted.into());
            }
            if Instant::now() >= self.until {
                return Err(io::ErrorKind::TimedOut.into());
            }
            match io(&self.socket) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                result => return result,
            }
            std::thread::sleep(pause);
            pause = (pause * 2).min(MAX_PAUSE);
        }
    }
}

impl Read for Device {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.wait(|mut socket| socket.read(buf))
    }
}

impl Write for Device {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.wait(|mut socket| socket.write(buf))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorKind;
    use std::net::TcpListener;

    #[test]
    fn urls() {
        let parse = |url: &str| Url::parse(url).map(|u| u.to_string());
        let url = "http://10.0.0.5:9197/dmr?x";
        assert_eq!(parse(url).as_deref(), Some(url));
        assert_eq!(parse("HTTP://10.0.0.5").unwrap(), "http://10.0.0.5:80/");
        for bad in [
            "https://10.0.0.5/",
            "http://tv.local/",
            "http://10.0.0.5:99999/",
            "http://user@10.0.0.5/",
            "http://10.0.0.5/\r\nX: y",
            "http:",
            "ümlaut",
            "",
        ] {
            assert_eq!(parse(bad), None, "{bad}");
        }
        assert_eq!(
            parse(&format!("http://10.0.0.5/{}", "a".repeat(2000))),
            None
        );
    }

    #[test]
    fn references_stay_on_the_device() {
        let base = Url::parse("http://10.0.0.5:9197/tv/desc.xml?a=/b").unwrap();
        for (reference, addr, path) in [
            ("/control", "10.0.0.5:9197", "/control"),
            ("control", "10.0.0.5:9197", "/tv/control"),
            (" control one\n", "10.0.0.5:9197", "/tv/control%20one"),
            ("http://10.0.0.5:80/x", "10.0.0.5:80", "/x"),
            ("http://192.168.7.7:22/x", "10.0.0.5:22", "/x"),
            ("http://tv.local/x", "10.0.0.5:80", "/x"),
            ("", "10.0.0.5:9197", "/tv/"),
        ] {
            let url = base.join(reference).unwrap();
            assert_eq!(url.to_string(), format!("http://{addr}{path}"));
        }
        assert_eq!(base.join("http://10.0.0.5:x/"), None);
    }

    /// A device that never stops sending, or never begins.
    #[test]
    fn waits_no_longer_than_allowed() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let device = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            while socket.write_all(b"H").is_ok() {
                std::thread::sleep(Duration::from_millis(20));
            }
            let _silent = listener.accept().unwrap();
            std::thread::sleep(Duration::from_millis(500));
        });
        let stop = Stop::new();
        let limit = Duration::from_millis(300);
        let before = Instant::now();
        let e = exchange(&url, &url.request("GET"), limit, &stop).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Timeout, "{e:?}");
        stop.request();
        let limit = Duration::from_secs(60);
        let e = exchange(&url, &url.request("GET"), limit, &stop).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Closed, "{e:?}");
        assert!(before.elapsed() < Duration::from_secs(10));
        device.join().unwrap();
    }
}
