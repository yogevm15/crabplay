//! Local addresses: the one that reaches a peer, and all to browse from.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};

use if_addrs::IfAddr;

use crate::error::{Error, Result};

/// Where receivers connect to this computer: the usual port of Miracast, for
/// files as well, so that one rule in a firewall lets them all in. They are
/// told another one if it is taken.
pub const PORT: u16 = 7236;

/// The local address the OS would use to reach `peer`. Connecting a UDP
/// socket sends nothing, but makes the OS pick the route and the source
/// address.
pub fn local_addr_for(peer: IpAddr) -> Result<IpAddr> {
    let bind: SocketAddr = match peer {
        IpAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
        IpAddr::V6(_) => (std::net::Ipv6Addr::UNSPECIFIED, 0).into(),
    };
    let sock = UdpSocket::bind(bind).map_err(|e| Error::io("iface: bind UDP socket", e))?;
    // The port is irrelevant; nothing is sent.
    sock.connect((peer, 9))
        .map_err(|e| Error::io(format!("iface: no route to {peer}"), e))?;
    let local = sock
        .local_addr()
        .map_err(|e| Error::io("iface: local address", e))?
        .ip();
    if local.is_unspecified() {
        return Err(Error::not_found(format!(
            "iface: no local address for {peer}"
        )));
    }
    Ok(local)
}

/// Whether `peer` is on the network of the interface with the address
/// `local`.
pub fn is_neighbour(local: IpAddr, peer: IpAddr) -> bool {
    let interfaces = if_addrs::get_if_addrs().unwrap_or_default();
    let own = interfaces.into_iter().find(|i| i.ip() == local);
    match (own.map(|i| i.addr), peer) {
        (Some(IfAddr::V4(own)), IpAddr::V4(peer)) => own.ip & own.netmask == peer & own.netmask,
        (Some(IfAddr::V6(own)), IpAddr::V6(peer)) => own.ip & own.netmask == peer & own.netmask,
        _ => false,
    }
}

/// The IPv4 address of the default-route interface.
///
/// Tries a public address first (the default route), then the mDNS group
/// (the multicast route, which exists on LAN-only hosts too).
pub fn default_ipv4() -> Result<Ipv4Addr> {
    let probes = [Ipv4Addr::new(192, 0, 2, 1), super::mdns::MDNS_GROUP];
    let mut last = None;
    for peer in probes {
        match local_addr_for(IpAddr::V4(peer)) {
            Ok(IpAddr::V4(a)) if !a.is_loopback() => return Ok(a),
            Ok(_) => {}
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| Error::not_found("iface: no non-loopback IPv4 address")))
}

/// Interfaces to browse from at most (virtual machines and containers add
/// many).
const MAX_INTERFACES: usize = 8;

/// The local addresses to browse from: the default interface first, then
/// every other one that is up. A VPN often takes the default route while
/// the TVs are on the network next to it. Falls back to the unspecified
/// address (the OS chooses) when there is none.
pub fn browse_addrs() -> Vec<Ipv4Addr> {
    let default = default_ipv4()
        .map_err(|e| debug!("no default IPv4 interface: {e}"))
        .ok();
    let interfaces = if_addrs::get_if_addrs().unwrap_or_else(|e| {
        debug!("cannot list the network interfaces: {e}");
        Vec::new()
    });
    pick(default, &interfaces)
}

fn pick(default: Option<Ipv4Addr>, interfaces: &[if_addrs::Interface]) -> Vec<Ipv4Addr> {
    let mut out: Vec<Ipv4Addr> = default.into_iter().collect();
    // Tunnels (point to point) have no TV at the other end.
    let usable = |i: &&if_addrs::Interface| i.is_oper_up() && !i.is_loopback() && !i.is_p2p();
    for i in interfaces.iter().filter(usable) {
        if let IpAddr::V4(a) = i.ip() {
            if !out.contains(&a) && out.len() < MAX_INTERFACES {
                out.push(a);
            }
        }
    }
    if out.is_empty() {
        out.push(Ipv4Addr::UNSPECIFIED);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_reaches_loopback() {
        let a = local_addr_for(IpAddr::V4(Ipv4Addr::LOCALHOST)).unwrap();
        assert!(a.is_loopback());
    }

    #[test]
    fn neighbours_share_the_network() {
        let here = IpAddr::from([127, 0, 0, 1]);
        assert!(is_neighbour(here, [127, 9, 9, 9].into()));
        assert!(!is_neighbour(here, [192, 0, 2, 1].into()));
        assert!(!is_neighbour([192, 0, 2, 1].into(), here));
    }

    fn interface(ip: [u8; 4], up: bool, is_p2p: bool) -> if_addrs::Interface {
        if_addrs::Interface {
            name: "test".into(),
            addr: if_addrs::IfAddr::V4(if_addrs::Ifv4Addr {
                ip: ip.into(),
                netmask: [255, 255, 255, 0].into(),
                prefixlen: 24,
                broadcast: None,
            }),
            index: None,
            oper_status: if up {
                if_addrs::IfOperStatus::Up
            } else {
                if_addrs::IfOperStatus::Down
            },
            is_p2p,
            mac_addr: None,
            #[cfg(windows)]
            adapter_name: String::new(),
        }
    }

    #[test]
    fn browses_every_lan_interface() {
        let interfaces = [
            interface([127, 0, 0, 1], true, false),
            interface([10, 8, 0, 2], true, true),
            interface([192, 168, 1, 5], true, false),
            interface([192, 168, 2, 5], false, false),
            interface([192, 168, 3, 5], true, false),
        ];
        let lan = [Ipv4Addr::new(192, 168, 1, 5), Ipv4Addr::new(192, 168, 3, 5)];
        // A VPN has the default route.
        let vpn = Ipv4Addr::new(10, 8, 0, 2);
        assert_eq!(pick(Some(vpn), &interfaces), [vpn, lan[0], lan[1]]);
        assert_eq!(pick(Some(lan[1]), &interfaces), [lan[1], lan[0]]);
        assert_eq!(pick(None, &[]), [Ipv4Addr::UNSPECIFIED]);
        let many: Vec<_> = (0..50)
            .map(|i| interface([10, 0, i, 1], true, false))
            .collect();
        assert_eq!(pick(None, &many).len(), MAX_INTERFACES);
        assert!(!browse_addrs().is_empty());
    }
}
