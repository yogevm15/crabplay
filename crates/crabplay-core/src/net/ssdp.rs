//! Finding UPnP media renderers (SSDP: UPnP Device Architecture 1.1, §1.3).
//!
//! We ask the group `239.255.255.250:1900` from a port of our own, on every
//! interface, and whoever is a renderer answers to that port with the URL of
//! its description. That is where its name is, so it has to be fetched before
//! anything can be shown. [`Renderers`] keeps what the descriptions said from
//! one search to the next.
//!
//! Anyone on the network can answer, so a URL is only followed back to the
//! device that sent it, and there is a limit to everything.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use socket2::SockRef;

use crate::dlna::{self, Url};
use crate::error::{Error, Result};
use crate::net::receiver::Dlna;
use crate::util::stop::Stop;

/// Where renderers listen.
pub const SSDP: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(239, 255, 255, 250), 1900);

/// What we ask for. Some answer only to one of them. Those with a newer version
/// answer, too.
const TARGETS: [&str; 2] = [
    "urn:schemas-upnp-org:device:MediaRenderer:1",
    "urn:schemas-upnp-org:service:AVTransport:1",
];
/// When to ask, after the start: packets get lost.
const ASK: [Duration; 3] = [
    Duration::ZERO,
    Duration::from_millis(400),
    Duration::from_millis(1200),
];
/// Between two packets.
const GAP: Duration = Duration::from_millis(50);
/// How long a description holds. A renderer may be renamed.
const FRESH: Duration = Duration::from_secs(60);
/// When to ask again for one that did not come: a TV that was just switched on
/// answers here before it has one.
const RETRY: Duration = Duration::from_secs(6);
/// Descriptions to keep, and of one address.
const MAX_LOCATIONS: usize = 128;
const MAX_OF_ONE: usize = 16;
/// Longer than any answer.
const MAX_PACKET: usize = 4096;

/// The renderers that were heard of, by the URL of their description.
#[derive(Clone, Default)]
pub struct Renderers(Arc<Mutex<BTreeMap<String, Entry>>>);

struct Entry {
    from: Ipv4Addr,
    /// When the description was asked for.
    asked: Instant,
    /// What it said; empty until it is there.
    found: Vec<Dlna>,
}

impl Renderers {
    fn lock(&self) -> MutexGuard<'_, BTreeMap<String, Entry>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Fetches the description at `location`, on a thread of its own, unless
    /// it is known.
    fn fetch(&self, url: Url, from: Ipv4Addr) {
        let location = url.to_string();
        let mut all = self.lock();
        let old = |e: &Entry| match e.found.is_empty() {
            true => e.asked.elapsed() > RETRY,
            false => e.asked.elapsed() > FRESH,
        };
        if all.get(&location).is_some_and(|e| !old(e)) {
            return;
        }
        // The port, and so the location, changes with every start.
        all.retain(|l, e| *l == location || e.asked.elapsed() < 2 * FRESH);
        let of_one = all.values().filter(|e| e.from == from).count();
        if !all.contains_key(&location) && (all.len() >= MAX_LOCATIONS || of_one >= MAX_OF_ONE) {
            return;
        }
        let entry = all.entry(location.clone()).or_insert(Entry {
            from,
            asked: Instant::now(),
            found: Vec::new(),
        });
        entry.asked = Instant::now();
        let renderers = self.clone();
        let spawned = std::thread::Builder::new()
            .name("describe-renderer".into())
            .spawn(move || {
                let found = dlna::describe(&url).unwrap_or_else(|e| {
                    debug!("ssdp: {location}: {e}");
                    Vec::new()
                });
                if let Some(entry) = renderers.lock().get_mut(&location) {
                    entry.found = found;
                }
            });
        if let Err(e) = spawned {
            debug!("ssdp: {e}");
        }
    }
}

/// A search that runs until it is dropped.
pub struct Search {
    /// The locations that answered.
    heard: Arc<Mutex<BTreeSet<String>>>,
    renderers: Renderers,
    stop: Stop,
}

impl Search {
    /// Asks `target`, which is [`SSDP`] except in tests, from each of
    /// `interfaces`.
    pub fn start(interfaces: &[Ipv4Addr], target: SocketAddrV4, renderers: &Renderers) -> Search {
        let search = Search {
            heard: Arc::default(),
            renderers: renderers.clone(),
            stop: Stop::new(),
        };
        for &local in interfaces {
            let (heard, renderers) = (search.heard.clone(), search.renderers.clone());
            let (own, stop) = (interfaces.to_vec(), search.stop.clone());
            let hear = move |answer: &[u8], from: Ipv4Addr| {
                // A renderer on this computer is none that anybody looks for.
                let Some(url) = location(answer, from).filter(|_| !own.contains(&from)) else {
                    return;
                };
                let location = url.to_string();
                renderers.fetch(url, from);
                let mut heard = heard.lock().unwrap_or_else(|e| e.into_inner());
                if heard.len() < MAX_LOCATIONS {
                    heard.insert(location);
                }
            };
            let spawned = std::thread::Builder::new()
                .name("ssdp-search".into())
                .spawn(move || {
                    if let Err(e) = search_from(local, target, &stop, hear) {
                        debug!("ssdp: from {local}: {e}");
                    }
                });
            if let Err(e) = spawned {
                debug!("ssdp: {e}");
            }
        }
        search
    }

    /// The renderers that answered so far and whose description is there, each
    /// once: one that is on several networks answers on each.
    pub fn found(&self) -> Vec<Dlna> {
        let heard = self.heard.lock().unwrap_or_else(|e| e.into_inner());
        let renderers = self.renderers.lock();
        let mut found: Vec<Dlna> = Vec::new();
        for entry in heard.iter().filter_map(|l| renderers.get(l)) {
            for renderer in &entry.found {
                if found.iter().all(|f| f.udn != renderer.udn) {
                    found.push(renderer.clone());
                }
            }
        }
        found
    }
}

impl Drop for Search {
    fn drop(&mut self) {
        // The threads end soon after; nobody has to wait for them.
        self.stop.request();
    }
}

/// Asks from `local` and passes on what comes back, until `stop`.
fn search_from(
    local: Ipv4Addr,
    target: SocketAddrV4,
    stop: &Stop,
    mut hear: impl FnMut(&[u8], Ipv4Addr),
) -> Result<()> {
    #[cfg(test)]
    if target.ip().is_multicast() && !super::mdns::live_network_allowed() {
        return Err(Error::unsupported("unit tests do not search the network"));
    }
    let failed = |e| Error::io("ssdp: socket", e);
    let socket = UdpSocket::bind((local, 0)).map_err(failed)?;
    socket.set_multicast_ttl_v4(2).map_err(failed)?;
    if !local.is_unspecified() {
        SockRef::from(&socket)
            .set_multicast_if_v4(&local)
            .map_err(failed)?;
    }
    socket
        .set_read_timeout(Some(Duration::from_millis(50)))
        .map_err(failed)?;
    let start = Instant::now();
    let packets = ASK.iter().flat_map(|at| {
        let targets = TARGETS.iter().zip([Duration::ZERO, GAP]);
        targets.map(move |(st, gap)| (*at + gap, st))
    });
    let mut packets = packets.peekable();
    let mut buf = [0; MAX_PACKET];
    while !stop.requested() {
        while let Some((_, st)) = packets.next_if(|(at, _)| start.elapsed() >= *at) {
            // Answers come within a second (`MX`), not all at once. Devices
            // with libupnp answer nobody who names another host than this,
            // also when they are asked directly.
            let ask = format!(
                "M-SEARCH * HTTP/1.1\r\nHOST: {SSDP}\r\nMAN: \"ssdp:discover\"\r\n\
                 MX: 1\r\nST: {st}\r\n\r\n"
            );
            if let Err(e) = socket.send_to(ask.as_bytes(), target) {
                debug!("ssdp: from {local}: {e}");
            }
        }
        match socket.recv_from(&mut buf) {
            Ok((n, SocketAddr::V4(from))) => hear(&buf[..n], *from.ip()),
            Ok(_) => {}
            // Nothing came; or, on Windows, somebody did not want our packet.
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                        | std::io::ErrorKind::ConnectionReset
                ) => {}
            Err(e) => return Err(failed(e)),
        }
    }
    Ok(())
}

/// Where the sender of `answer` has its description. A URL that leads
/// elsewhere is none: a device must not have us send requests to others.
fn location(answer: &[u8], from: Ipv4Addr) -> Option<Url> {
    let answer = std::str::from_utf8(answer).ok()?;
    let mut lines = answer.lines();
    let status = lines.next()?;
    if !status.starts_with("HTTP/1.") || !status.contains(" 200") {
        return None;
    }
    let location = lines.find_map(|line| {
        let (name, value) = line.split_once(':')?;
        let is_location = name.trim().eq_ignore_ascii_case("location");
        is_location.then(|| value.trim())
    })?;
    let url = Url::parse(location)?;
    (url.addr.ip() == IpAddr::V4(from)).then_some(url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::fuzz::Rng;
    use crate::dlna::fake::{FakeRenderer, Habits, UDN};
    use crate::util::vectors::fixture;

    #[test]
    fn real_answers() {
        let tv = Ipv4Addr::new(192, 168, 1, 50);
        for (name, url) in [
            ("kodi", "http://192.168.1.50:1096/"),
            ("gmediarender", "http://192.168.1.50:49494/description.xml"),
            (
                "rygel",
                "http://192.168.1.50:35844/9ef1c9b6-0000-4000-8000-0000000000a3.xml",
            ),
        ] {
            let answer = fixture(&format!("dlna/{name}.ssdp"));
            assert_eq!(location(&answer, tv).unwrap().to_string(), url);
            // Somebody else says so.
            assert_eq!(location(&answer, Ipv4Addr::new(192, 168, 1, 51)), None);
            let mut rng = Rng::new(4);
            for _ in 0..1_000 {
                if let Some(url) = location(&rng.mutate(&answer), tv) {
                    assert_eq!(url.addr.ip(), tv);
                }
            }
        }
        for other in [
            "NOTIFY * HTTP/1.1\r\nLOCATION: http://192.168.1.50/\r\n\r\n",
            "HTTP/1.1 404 No\r\nLOCATION: http://192.168.1.50/\r\n\r\n",
            "HTTP/1.1 200 OK\r\nST: x\r\n\r\n",
        ] {
            assert_eq!(location(other.as_bytes(), tv), None);
        }
    }

    /// A renderer at `127.0.0.2` that loses the first packet.
    #[cfg(target_os = "linux")]
    #[test]
    fn finds_a_renderer_and_asks_it_once() {
        let ip = Ipv4Addr::new(127, 0, 0, 2);
        let socket = UdpSocket::bind((ip, 0)).unwrap();
        let SocketAddr::V4(target) = socket.local_addr().unwrap() else {
            panic!()
        };
        let habits = Habits {
            sink: "http-get:*:audio/mpeg:*",
            ..Habits::default()
        };
        let fake = FakeRenderer::start_at(ip, habits);
        let url = fake.url();
        let device = std::thread::spawn(move || {
            let mut buf = [0; 1000];
            let mut asked = Vec::new();
            socket
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            while let Ok((n, from)) = socket.recv_from(&mut buf) {
                asked.push(String::from_utf8(buf[..n].to_vec()).unwrap());
                if asked.len() > 1 {
                    let answer = format!("HTTP/1.1 200 OK\r\nlocation:{url}\r\n\r\n");
                    socket.send_to(answer.as_bytes(), from).unwrap();
                }
            }
            asked
        });

        let renderers = Renderers::default();
        let here = [Ipv4Addr::LOCALHOST];
        let find = || {
            let search = Search::start(&here, target, &renderers);
            let since = Instant::now();
            while search.found().is_empty() {
                assert!(since.elapsed() < Duration::from_secs(10));
                std::thread::sleep(Duration::from_millis(5));
            }
            (search.found(), since.elapsed())
        };
        let (found, _) = find();
        let [speaker] = &found[..] else { panic!() };
        assert_eq!((&*speaker.udn, &*speaker.name), (UDN, "Fake TV"));
        assert!(speaker.audio && !speaker.video);
        assert_eq!(speaker.location, fake.url().to_string());

        // Its description is known now, so that even one that is gone since
        // then is found.
        drop(fake);
        assert_eq!(find().0, found);
        let asked = device.join().unwrap();
        let first = &asked[0];
        assert!(first.starts_with("M-SEARCH * HTTP/1.1\r\n"), "{first}");
        assert!(first.contains("MAN: \"ssdp:discover\"\r\n"), "{first}");
        assert!(first.ends_with("MediaRenderer:1\r\n\r\n"), "{first}");
        assert!(asked[1].ends_with("AVTransport:1\r\n\r\n"));
    }

    #[test]
    fn a_flood_of_locations_ends() {
        let renderers = Renderers::default();
        for port in 1..200 {
            // Nobody listens there.
            let url = Url::parse(&format!("http://127.0.0.1:{port}/x")).unwrap();
            renderers.fetch(url, Ipv4Addr::LOCALHOST);
        }
        assert_eq!(renderers.lock().len(), MAX_OF_ONE);
    }
}
