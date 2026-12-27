//! Finding a receiver: from what the user named to the address and the
//! protocol a session connects to.

use std::fmt;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use crate::error::{Error, Result};
use crate::net::device::Device;
use crate::net::discover;
use crate::net::probe::{ask_renderer, probe};
use crate::net::receiver::Receiver;
use crate::types::Protocol;

/// The AirPlay control port when only an address is given.
const DEFAULT_PORT: u16 = 7000;
const DISCOVER_TIMEOUT: Duration = Duration::from_secs(4);

/// The error code when the TCP connection to a receiver fails.
pub const UNREACHABLE: &str = "unreachable";

/// A receiver as the program names it.
#[derive(Debug, Clone)]
pub enum Wanted {
    /// A name, a part of one, an id, or an address.
    Name(String),
    /// One that discovery found.
    Device(Box<Receiver>),
}

impl fmt::Display for Wanted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Wanted::Name(name) => name,
            Wanted::Device(r) => r.name(),
        })
    }
}

/// Where a receiver is, whatever is used to talk to it.
#[derive(Debug, Clone)]
pub enum Place {
    /// The user gave the address. The port says what it speaks.
    Address(SocketAddr),
    /// The user gave the address, and this is what answered there.
    Asked(Box<Receiver>),
    /// It was found on the network.
    Found(Box<Receiver>),
}

impl Place {
    /// Where `protocol` connects to it.
    pub fn target(&self, protocol: Protocol) -> Result<Target> {
        match self {
            Place::Address(addr) => Ok(Target::at(protocol, *addr)),
            Place::Asked(r) | Place::Found(r) => {
                let direct = protocol == Protocol::Miracast && r.only_direct();
                let nowhere = || direct.then_some((Ipv4Addr::UNSPECIFIED, 0).into());
                let addr = r.addr(protocol).or_else(nowhere).ok_or_else(|| {
                    Error::unsupported(format!("{} does not speak {protocol}", r.name()))
                })?;
                Ok(Target {
                    protocol,
                    addr,
                    receiver: Some(r.clone()),
                    asked: matches!(self, Place::Asked(_)),
                })
            }
        }
    }

    /// The name to show, else the address.
    pub fn label(&self) -> String {
        match self {
            Place::Address(addr) => addr.to_string(),
            Place::Asked(r) | Place::Found(r) => r.name().to_owned(),
        }
    }
}

/// A receiver and where a session connects to it.
#[derive(Debug, Clone)]
pub struct Target {
    /// What `addr` speaks.
    pub protocol: Protocol,
    /// Unspecified if it has none before it is joined by Wi-Fi Direct.
    pub addr: SocketAddr,
    /// All that is known about it, unless the user gave an address with a
    /// port.
    pub receiver: Option<Box<Receiver>>,
    /// The user gave the address: discovery may not find it.
    pub asked: bool,
}

impl Target {
    /// What speaks `protocol` at `addr`, of which nothing else is known.
    pub fn at(protocol: Protocol, addr: SocketAddr) -> Target {
        Target {
            protocol,
            addr,
            receiver: None,
            asked: false,
        }
    }

    /// A receiver whose AirPlay control port is at `addr`.
    #[cfg(test)]
    pub fn airplay(addr: SocketAddr, device: Option<Device>) -> Target {
        let receiver = device.map(|d| {
            Box::new(Receiver {
                airplay: Some(d),
                ..Receiver::default()
            })
        });
        Target {
            receiver,
            ..Target::at(Protocol::AirPlay, addr)
        }
    }

    /// Its AirPlay side.
    pub fn device(&self) -> Option<&Device> {
        self.receiver.as_ref()?.airplay.as_ref()
    }

    /// The same with the port of its RAOP service, if it has another. UxPlay
    /// 1.68 and older announce an AirPlay port at which nobody listens.
    fn other_port(&self) -> Option<Target> {
        let device = self
            .device()
            .filter(|_| self.protocol == Protocol::AirPlay)?;
        let port = device.raop.as_ref()?.endpoint.port;
        (port != self.addr.port()).then(|| Target {
            addr: SocketAddr::new(self.addr.ip(), port),
            ..self.clone()
        })
    }

    /// Whether `ip` is an address of the receiver. A TV may have several, for
    /// Ethernet and Wi-Fi, and connect to us from another than it was found
    /// at.
    pub fn is_at(&self, ip: IpAddr) -> bool {
        let found = self.receiver.as_ref();
        self.addr.ip() == ip || found.is_some_and(|r| r.addrs().contains(&ip))
    }

    /// Whether it is on the network; else only Wi-Fi Direct gets there.
    pub fn on_network(&self) -> bool {
        !self.addr.ip().is_unspecified()
    }

    /// The name to show, else the address.
    pub fn label(&self) -> String {
        match &self.receiver {
            Some(r) => r.name().to_owned(),
            None => self.addr.to_string(),
        }
    }
}

/// Parses `ip` or `ip:port` (IPv6 as `[addr]:port`).
pub fn parse_addr(s: &str) -> Option<SocketAddr> {
    if let Ok(ip) = s.parse::<IpAddr>() {
        return Some(SocketAddr::new(ip, DEFAULT_PORT));
    }
    s.parse::<SocketAddr>().ok()
}

/// What a receiver speaks of which only the address is known: AirPlay, unless
/// the port is that of Google Cast (all but groups) or Miracast.
pub fn protocol_at(addr: &SocketAddr) -> Protocol {
    match addr.port() {
        8009 => Protocol::Cast,
        7250 => Protocol::Miracast,
        _ => Protocol::AirPlay,
    }
}

/// Whether nobody was there to answer: a computer refuses the connection to a
/// port at which nothing listens.
pub fn is_silence(e: &Error) -> bool {
    let cause = std::error::Error::source(e).and_then(|cause| cause.downcast_ref::<io::Error>());
    e.code() == Some(UNREACHABLE)
        && cause.is_some_and(|cause| cause.kind() != io::ErrorKind::ConnectionRefused)
}

/// Finds out where the receiver is and what it speaks: asks an address that
/// comes without a port, else as [`locate`] does.
pub fn resolve(wanted: &Wanted) -> Result<Place> {
    if let Wanted::Name(name) = wanted {
        if let Ok(ip) = name.parse() {
            match probe(ip) {
                Ok(receiver) => return Ok(Place::Asked(Box::new(receiver))),
                // Whoever connects says it better.
                Err(e) => debug!("{e}"),
            }
        }
    }
    locate(wanted)
}

/// Finds out where the receiver is; an address without a port is that of an
/// AirPlay receiver. Browses for a name, but not for a device that discovery
/// already knows all about (see [`reach`]).
pub fn locate(wanted: &Wanted) -> Result<Place> {
    let name = match wanted {
        Wanted::Device(r) => {
            let partly = |d: &Device| d.service().is_some() && !d.is_complete();
            if r.airplay.as_ref().is_some_and(partly) {
                match find_again(r, Protocol::AirPlay) {
                    Ok(known) => return Ok(Place::Found(Box::new(known))),
                    Err(e) => debug!("{}: {e}", r.name()),
                }
            }
            return Ok(Place::Found(r.clone()));
        }
        Wanted::Name(name) => name,
    };
    if let Some(addr) = parse_addr(name) {
        return Ok(Place::Address(addr));
    }
    let receiver = discover::resolve(name, DISCOVER_TIMEOUT)?;
    debug!("resolved {name:?} to {}", receiver.name());
    Ok(Place::Found(Box::new(receiver)))
}

/// Looks a receiver up again, which may have a new address by now; the known
/// one if browsing does not find it, or cannot.
pub fn look_up(target: &Target) -> Target {
    look_up_with(target, ask_renderer)
}

fn look_up_with(target: &Target, ask: impl FnOnce(IpAddr) -> Result<Receiver>) -> Target {
    let known = target.receiver.as_ref().filter(|_| target.on_network());
    let Some(known) = known else {
        return target.clone();
    };
    let place = match (target.asked, target.protocol) {
        (false, protocol) => find_again(known, protocol).map(|r| Place::Found(Box::new(r))),
        // It has another port after every start.
        (true, Protocol::Dlna) => {
            ask(target.addr.ip()).map(|r| Place::Asked(Box::new(r.or(known))))
        }
        (true, _) => return target.clone(),
    };
    place
        .and_then(|place| place.target(target.protocol))
        .unwrap_or_else(|e| {
            debug!("{}: {e}", target.label());
            target.clone()
        })
}

/// Finds a receiver again that may have a new address: [`discover::find_again`].
pub fn find_again(known: &Receiver, protocol: Protocol) -> Result<Receiver> {
    discover::find_again(known, protocol, DISCOVER_TIMEOUT)
}

/// Runs `connect` with `target`, and with the other port that it announces when
/// nothing answers at the first.
pub fn on_any_port<T>(target: &Target, mut connect: impl FnMut(&Target) -> Result<T>) -> Result<T> {
    match (connect(target), target.other_port()) {
        (Err(e), Some(other)) if e.code() == Some(UNREACHABLE) => {
            debug!("{e}; trying port {}", other.addr.port());
            connect(&other)
        }
        (result, _) => result,
    }
}

/// Runs `connect` with `target`, and once more with the receiver's new
/// address when nothing answers at the known one.
pub fn reach<T>(target: &Target, connect: impl FnMut(&Target) -> Result<T>) -> Result<T> {
    reach_with(target, connect, look_up)
}

fn reach_with<T>(
    target: &Target,
    mut connect: impl FnMut(&Target) -> Result<T>,
    look_up: impl FnOnce(&Target) -> Target,
) -> Result<T> {
    match on_any_port(target, &mut connect) {
        Err(e) if e.code() == Some(UNREACHABLE) && target.receiver.is_some() => {
            let again = look_up(target);
            if again.addr == target.addr {
                return Err(e);
            }
            info!("{} moved to {}", again.label(), again.addr);
            on_any_port(&again, connect)
        }
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::receiver::tests::dlna;

    #[test]
    fn a_renderer_at_a_given_address_is_asked_where_it_is_now() {
        let at = |port| {
            let mut renderer = dlna("TV", "10.0.0.5");
            renderer.location = format!("http://10.0.0.5:{port}/dmr");
            Receiver {
                dlna: Some(renderer),
                ..Receiver::default()
            }
        };
        let before = Place::Asked(Box::new(at(1000)));
        let before = before.target(Protocol::Dlna).unwrap();
        let now = look_up_with(&before, |ip| {
            assert_eq!(ip, before.addr.ip());
            Ok(at(2000))
        });
        assert_eq!((now.addr.port(), now.asked), (2000, true));
        assert_eq!(now.receiver.unwrap().dlna, at(2000).dlna);
        let gone = look_up_with(&before, |_| Err(Error::timeout("no answer")));
        assert_eq!(gone.addr, before.addr);
    }

    #[test]
    fn a_moved_receiver_is_looked_up_once() {
        let device = crate::net::device::tests::lan_devices().remove(0);
        // At first it is taken where discovery found it.
        let wanted = Wanted::Device(Box::new(Receiver {
            airplay: Some(device.clone()),
            ..Receiver::default()
        }));
        let found = resolve(&wanted).unwrap();
        let found = found.target(Protocol::AirPlay).unwrap();
        assert_eq!(found.addr.ip(), device.addrs()[0]);
        assert_eq!(found.label(), wanted.to_string());

        let at = |port| Target::airplay(([127, 0, 0, 1], port).into(), Some(device.clone()));
        let connect = |t: &Target| match t.addr.port() {
            2 => Ok(()),
            _ => Err(Error::not_found("x").with_code(UNREACHABLE)),
        };
        assert!(reach_with(&at(1), connect, |_| at(2)).is_ok());
        assert!(reach_with(&at(1), connect, |_| at(1)).is_err());
        assert!(reach_with(&at(1), connect, |_| at(3)).is_err());
        // Before that at the other port that it announces.
        let mut two = device.clone();
        let raop = two.raop.get_or_insert_with(|| two.airplay.clone().unwrap());
        raop.endpoint.port = 2;
        let two = Target::airplay(([127, 0, 0, 1], 1).into(), Some(two));
        let port = |t: &Target| connect(t).map(|()| t.addr.port());
        assert_eq!(reach_with(&two, port, |_| panic!()).unwrap(), 2);
        // Not for other errors, and not for a plain address.
        let refuse = |_: &Target| Err::<(), _>(Error::auth("x"));
        assert!(reach_with(&at(1), refuse, |_| panic!()).is_err());
        let mut plain = at(1);
        plain.receiver = None;
        assert!(reach_with(&plain, connect, |_| panic!()).is_err());
    }
}
