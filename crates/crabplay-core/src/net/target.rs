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

/// A receiver and where a session connects to it.
#[derive(Debug, Clone)]
pub struct Target {
    /// What `addr` speaks.
    pub protocol: Protocol,
    pub addr: SocketAddr,
    /// The discovered device, unless an address was given.
    pub device: Option<Device>,
}

impl Target {
    /// A receiver whose AirPlay control port is at `addr`.
    pub fn airplay(addr: SocketAddr, device: Option<Device>) -> Target {
        Target {
            protocol: Protocol::AirPlay,
            addr,
            device,
        }
    }

    fn of(device: Device) -> Result<Target> {
        let ep = device
            .service()
            .map(|s| &s.endpoint)
            .ok_or_else(|| Error::unsupported(format!("{} does not speak AirPlay", device.name)))?;
        let addr = SocketAddr::new(ep.addr(), ep.port);
        Ok(Target::airplay(addr, Some(device)))
    }

    /// The device's display name, else the address.
    pub fn label(&self) -> String {
        self.device
            .as_ref()
            .map(|d| d.name.clone())
            .unwrap_or_else(|| self.addr.to_string())
    }
}

/// Parses `ip` or `ip:port` (IPv6 as `[addr]:port`).
pub fn parse_addr(s: &str) -> Option<SocketAddr> {
    if let Ok(ip) = s.parse::<IpAddr>() {
        return Some(SocketAddr::new(ip, DEFAULT_PORT));
    }
    s.parse::<SocketAddr>().ok()
}

/// Finds the address to connect to. Browses for a name, but not for a
/// device that discovery already knows all about (see [`reach`]).
pub fn resolve(wanted: &Wanted) -> Result<Target> {
    let name = match wanted {
        Wanted::Device(r) => {
            let device = r.airplay.as_ref().ok_or_else(|| {
                Error::unsupported(format!("{} does not speak AirPlay", r.name()))
            })?;
            let known = Target::of(device.clone())?;
            return Ok(if device.is_complete() {
                known
            } else {
                look_up(&known)
            });
        }
        Wanted::Name(name) => name,
    };
    if let Some(addr) = parse_addr(name) {
        return Ok(Target::airplay(addr, None));
    }
    let target = Target::of(discover::resolve(name, DISCOVER_TIMEOUT)?)?;
    debug!("resolved {name:?} to {} at {}", target.label(), target.addr);
    Ok(target)
}

/// Looks a receiver up again, which may have a new address by now; the
/// known one if browsing does not find it.
pub fn look_up(target: &Target) -> Target {
    find_again(target).unwrap_or_else(|e| {
        debug!("{}: {e}", target.label());
        target.clone()
    })
}

fn find_again(target: &Target) -> Result<Target> {
    match &target.device {
        Some(d) => Target::of(discover::find_again(d, DISCOVER_TIMEOUT)?),
        None => Ok(target.clone()),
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
    match connect(target) {
        Err(e) if e.code() == Some(UNREACHABLE) && target.device.is_some() => {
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
        plain.device = None;
        assert!(reach_with(&plain, connect, |_| panic!()).is_err());
    }
}
