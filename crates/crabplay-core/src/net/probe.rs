//! What a receiver speaks of which the user gave the address: discovery does
//! not find those that multicast does not get to.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use super::device::{Device, Endpoint};
use super::receiver::{Dlna, Miracast, Receiver};
use super::ssdp::{Renderers, Search};
use crate::airplay::{info, pair};
use crate::cast;
use crate::error::{Error, Result};
use crate::net::target::UNREACHABLE;
use crate::types::Protocol;

/// Longer than a receiver takes for its first answer.
const LIMIT: Duration = Duration::from_secs(2);
/// How long the others may take after that: renderers wait for up to a second
/// before they answer.
const GRACE: Duration = Duration::from_millis(1200);

/// Where receivers listen: with TCP, renderers with UDP.
struct Ports {
    airplay: u16,
    cast: u16,
    miracast: u16,
    dlna: u16,
}

const PORTS: Ports = Ports {
    airplay: 7000,
    cast: 8009,
    miracast: 7250,
    dlna: 1900,
};

/// Asks `ip` for all protocols at once. Takes up to two seconds.
pub fn probe(ip: IpAddr) -> Result<Receiver> {
    probe_at(ip, &PORTS)
}

fn probe_at(ip: IpAddr, ports: &Ports) -> Result<Receiver> {
    let (found, answers) = mpsc::channel();
    let addr = |port| SocketAddr::new(ip, port);
    for (protocol, addr) in [
        (Protocol::AirPlay, addr(ports.airplay)),
        (Protocol::Cast, addr(ports.cast)),
        (Protocol::Miracast, addr(ports.miracast)),
        (Protocol::Dlna, addr(ports.dlna)),
    ] {
        let found = found.clone();
        // Those that take too long end by themselves.
        std::thread::Builder::new()
            .name(format!("probe-{}", protocol.as_str()))
            .spawn(move || match ask(protocol, addr) {
                Ok(receiver) => drop(found.send(receiver)),
                Err(e) => debug!("{ip} does not speak {protocol}: {e}"),
            })
            .map_err(|e| Error::io("spawn a probe", e))?;
    }
    drop(found);
    let mut until = Instant::now() + LIMIT;
    let mut receiver: Option<Receiver> = None;
    while let Ok(answer) = answers.recv_timeout(until.saturating_duration_since(Instant::now())) {
        until = until.min(Instant::now() + GRACE);
        receiver = Some(match receiver {
            Some(known) => known.or(&answer),
            None => answer,
        });
    }
    receiver.ok_or_else(|| {
        Error::not_found(format!("{ip} does not answer"))
            .with_code(UNREACHABLE)
            .with_device(ip.to_string())
    })
}

/// Finds out where the renderer at `ip` is by now.
pub fn ask_renderer(ip: IpAddr) -> Result<Receiver> {
    ask(Protocol::Dlna, SocketAddr::new(ip, PORTS.dlna))
}

/// The side of the receiver that speaks `protocol` at `addr`.
pub fn ask(protocol: Protocol, addr: SocketAddr) -> Result<Receiver> {
    let mut receiver = Receiver::default();
    match protocol {
        Protocol::AirPlay => {
            let info = info::get_info(&mut pair::open(addr)?)?;
            receiver.airplay = Some(Device::at(addr, info));
        }
        Protocol::Cast => receiver.cast = Some(cast::describe(addr)?),
        Protocol::Miracast => {
            TcpStream::connect_timeout(&addr, LIMIT)
                .map_err(|e| Error::io(format!("connect to {addr}"), e))?;
            // It says nothing about itself.
            let name = addr.ip().to_string();
            receiver.miracast = Some(Miracast {
                name: name.clone(),
                mac: None,
                endpoint: Some(Endpoint::at(addr, name)),
            });
        }
        Protocol::Dlna => {
            let SocketAddr::V4(addr) = addr else {
                return Err(Error::unsupported("renderers are asked by IPv4"));
            };
            receiver.dlna = Some(renderer(addr)?);
        }
    }
    Ok(receiver)
}

fn renderer(addr: SocketAddrV4) -> Result<Dlna> {
    let search = Search::start(&[Ipv4Addr::UNSPECIFIED], addr, &Renderers::default());
    let since = Instant::now();
    while since.elapsed() < LIMIT {
        if let Some(renderer) = search.found().pop() {
            return Ok(renderer);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Err(Error::timeout("no answer"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::airplay::fake_mirror::{Behaviour, FakeMirror};
    use crate::cast::fake::FakeCast;
    use crate::dlna::fake::{FakeRenderer, Habits, UDN};
    use crate::net::discover::DeviceInfo;
    use crate::net::receiver::{Kind, Need};
    use crate::storage::Memory;
    use std::net::{TcpListener, UdpSocket};

    const HERE: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
    /// Nobody listens there.
    const CLOSED: Ports = Ports {
        airplay: 9,
        cast: 9,
        miracast: 9,
        dlna: 9,
    };

    /// Answers one search with the URL of a description.
    fn answer_search(location: String) -> u16 {
        let socket = UdpSocket::bind((HERE, 0)).unwrap();
        let port = socket.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (_, from) = socket.recv_from(&mut [0; 1000]).unwrap();
            let answer = format!("HTTP/1.1 200 OK\r\nLOCATION: {location}\r\n\r\n");
            socket.send_to(answer.as_bytes(), from).unwrap();
        });
        port
    }

    #[test]
    fn asks_an_address_for_every_protocol() {
        let airplay = FakeMirror::start(Behaviour::default());
        let cast = FakeCast::tv();
        let miracast = TcpListener::bind((HERE, 0)).unwrap();
        let dlna = FakeRenderer::start(Habits::default());
        let tv = probe_at(
            HERE,
            &Ports {
                airplay: airplay.addr.port(),
                cast: cast.target().addr.port(),
                miracast: miracast.local_addr().unwrap().port(),
                dlna: answer_search(dlna.url().to_string()),
            },
        )
        .unwrap();
        assert_eq!(tv.name(), "Fake TV");
        assert_eq!(tv.addr(Protocol::AirPlay), Some(airplay.addr));
        assert_eq!(tv.addr(Protocol::Cast), Some(cast.target().addr));
        assert_eq!(tv.addr(Protocol::Miracast), miracast.local_addr().ok());
        assert_eq!(tv.dlna.as_ref().unwrap().udn, UDN);
        // The same as discovery says.
        let device = tv.airplay.as_ref().unwrap();
        assert!(device.is_complete());
        assert_eq!(tv.cast.as_ref().unwrap().id, "id of Fake TV");
        let info = DeviceInfo::new(tv, None, &Memory::default());
        assert_eq!(info.protocols(Kind::Screen).len(), 4);
    }

    /// What it says of itself decides how it is used, as in its TXT record.
    #[test]
    fn an_airplay_receiver_says_that_it_wants_a_pin() {
        let answer = crate::util::vectors::fixture("airplay/appletv-info-verified.bplist");
        let info = info::Info::parse(&answer).unwrap();
        let receiver = Receiver {
            airplay: Some(Device::at((HERE, 7000).into(), info)),
            ..Receiver::default()
        };
        assert_eq!(receiver.needs(Protocol::AirPlay, false), Some(Need::Pin));
        assert_eq!(receiver.protocols(Kind::Screen, true), [Protocol::AirPlay]);
    }

    #[test]
    fn nobody_answers() {
        let since = Instant::now();
        let e = probe_at(HERE, &CLOSED).unwrap_err();
        assert_eq!(
            (e.code(), e.device()),
            (Some(UNREACHABLE), Some("127.0.0.1"))
        );
        assert!(since.elapsed() < LIMIT + Duration::from_secs(1));
    }
}
