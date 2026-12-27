//! Finding a receiver: from what the user named to the address and the
//! protocol a session connects to.

use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use crate::error::{Error, Result};
use crate::net::device::Device;
use crate::net::discover;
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
    /// The user gave the address of an AirPlay receiver.
    Address(SocketAddr),
    /// It was found on the network.
    Found(Box<Receiver>),
}

impl Place {
    /// Where `protocol` connects to it.
    pub fn target(&self, protocol: Protocol) -> Result<Target> {
        match self {
            Place::Address(addr) => Ok(Target {
                protocol,
                addr: *addr,
                receiver: None,
            }),
            Place::Found(r) => {
                let addr = r.addr(protocol).ok_or_else(|| {
                    Error::unsupported(format!("{} does not speak {protocol}", r.name()))
                })?;
                Ok(Target {
                    protocol,
                    addr,
                    receiver: Some(r.clone()),
                })
            }
        }
    }

    /// The name to show, else the address.
    pub fn label(&self) -> String {
        match self {
            Place::Address(addr) => addr.to_string(),
            Place::Found(r) => r.name().to_owned(),
        }
    }
}

/// A receiver and where a session connects to it.
#[derive(Debug, Clone)]
pub struct Target {
    /// What `addr` speaks.
    pub protocol: Protocol,
    pub addr: SocketAddr,
    /// All that discovery knows about it, unless an address was given.
    pub receiver: Option<Box<Receiver>>,
}

impl Target {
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
            protocol: Protocol::AirPlay,
            addr,
            receiver,
        }
    }

    /// Its AirPlay side.
    pub fn device(&self) -> Option<&Device> {
        self.receiver.as_ref()?.airplay.as_ref()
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

/// Finds out where the receiver is. Browses for a name, but not for a
/// device that discovery already knows all about (see [`reach`]).
pub fn resolve(wanted: &Wanted) -> Result<Place> {
    let name = match wanted {
        Wanted::Device(r) => {
            let partly = |d: &Device| d.service().is_some() && !d.is_complete();
            let known = match r.airplay.as_ref().is_some_and(partly) {
                true => find_again(r).unwrap_or_else(|e| {
                    debug!("{}: {e}", r.name());
                    r.clone()
                }),
                false => r.clone(),
            };
            return Ok(Place::Found(known));
        }
        Wanted::Name(name) => name,
    };
    if let Some(addr) = parse_addr(name) {
        return Ok(Place::Address(addr));
    }
    let device = discover::resolve(name, DISCOVER_TIMEOUT)?;
    debug!("resolved {name:?} to {}", device.name);
    Ok(Place::Found(Box::new(Receiver {
        airplay: Some(device),
        ..Receiver::default()
    })))
}

/// Looks an AirPlay receiver up again, which may have a new address by now;
/// the known one if browsing does not find it.
pub fn look_up(target: &Target) -> Target {
    let known = target.receiver.as_ref();
    let Some(known) = known.filter(|_| target.protocol == Protocol::AirPlay) else {
        return target.clone();
    };
    find_again(known)
        .and_then(|r| Place::Found(r).target(target.protocol))
        .unwrap_or_else(|e| {
            debug!("{}: {e}", target.label());
            target.clone()
        })
}

/// `known` with its AirPlay side as it is now.
fn find_again(known: &Receiver) -> Result<Box<Receiver>> {
    let device = known
        .airplay
        .as_ref()
        .ok_or_else(|| Error::unsupported(format!("{} does not speak AirPlay", known.name())))?;
    Ok(Box::new(Receiver {
        airplay: Some(discover::find_again(device, DISCOVER_TIMEOUT)?),
        ..known.clone()
    }))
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
    match connect(target) {
        Err(e) if e.code() == Some(UNREACHABLE) && target.receiver.is_some() => {
            let again = look_up(target);
            if again.addr == target.addr {
                return Err(e);
            }
            info!("{} moved to {}", again.label(), again.addr);
            connect(&again)
        }
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        // Not for other errors, and not for a plain address.
        let refuse = |_: &Target| Err::<(), _>(Error::auth("x"));
        assert!(reach_with(&at(1), refuse, |_| panic!()).is_err());
        let mut plain = at(1);
        plain.receiver = None;
        assert!(reach_with(&plain, connect, |_| panic!()).is_err());
    }
}
