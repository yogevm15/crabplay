//! The device model: one entry per physical receiver, merged from its
//! AirPlay and RAOP advertisements, plus finding a receiver by name.

use std::net::IpAddr;

use super::dns::Name;
use super::mdns::{Cache, Instance};
use crate::airplay::discovery::{split_raop_name, AirPlayTxt, Source};
use crate::error::{Error, Result};

pub const AIRPLAY_SERVICE: &str = "_airplay._tcp.local";
pub const RAOP_SERVICE: &str = "_raop._tcp.local";

/// The service types discovery browses.
pub fn services() -> Vec<Name> {
    [AIRPLAY_SERVICE, RAOP_SERVICE]
        .iter()
        .filter_map(|s| Name::parse(s).ok())
        .collect()
}

/// One advertised service of a device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    /// Instance label, e.g. `Living Room`.
    pub instance: String,
    /// SRV target host, e.g. `Living-Room.local`.
    pub host: String,
    pub port: u16,
    pub addrs: Vec<IpAddr>,
}

impl Endpoint {
    fn from_instance(inst: &Instance) -> Option<Endpoint> {
        let port = inst.port?;
        let mut addrs = inst.addrs.clone();
        if addrs.is_empty() {
            addrs.extend(inst.source);
        }
        if addrs.is_empty() {
            return None;
        }
        Some(Endpoint {
            instance: inst.label(),
            host: inst.host.as_ref().map(Name::to_string).unwrap_or_default(),
            port,
            addrs,
        })
    }

    /// The address to connect to (IPv4 preferred).
    pub fn addr(&self) -> IpAddr {
        self.addrs[0]
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AirPlayEndpoint {
    pub endpoint: Endpoint,
    pub txt: AirPlayTxt,
}

/// One physical receiver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    /// Display name: the AirPlay instance name, else the RAOP name.
    pub name: String,
    pub airplay: Option<AirPlayEndpoint>,
    pub raop: Option<AirPlayEndpoint>,
}

impl Device {
    /// All addresses of all services, without duplicates, IPv4 first.
    pub fn addrs(&self) -> Vec<IpAddr> {
        let mut out: Vec<IpAddr> = Vec::new();
        for ep in self.endpoints() {
            for a in &ep.addrs {
                if !out.contains(a) {
                    out.push(*a);
                }
            }
        }
        out.sort_by_key(|a| a.is_ipv6());
        out
    }

    fn endpoints(&self) -> impl Iterator<Item = &Endpoint> {
        self.airplay
            .as_ref()
            .map(|a| &a.endpoint)
            .into_iter()
            .chain(self.raop.as_ref().map(|a| &a.endpoint))
    }

    /// Every name this device answers to.
    pub fn names(&self) -> Vec<&str> {
        let mut out = vec![self.name.as_str()];
        if let Some(a) = &self.airplay {
            push_unique(&mut out, &a.endpoint.instance);
        }
        if let Some(r) = &self.raop {
            push_unique(&mut out, split_raop_name(&r.endpoint.instance).1);
        }
        out
    }

    pub fn model(&self) -> Option<&str> {
        self.airplay
            .as_ref()
            .and_then(|a| a.txt.model.as_deref())
            .or_else(|| self.raop.as_ref().and_then(|r| r.txt.model.as_deref()))
    }

    fn device_id(&self) -> Option<&str> {
        self.airplay
            .as_ref()
            .and_then(|a| a.txt.deviceid.as_deref())
    }

    fn shares_addr(&self, ep: &Endpoint) -> bool {
        self.endpoints()
            .any(|own| own.addrs.iter().any(|a| ep.addrs.contains(a)))
    }

    fn has_name(&self, name: &str) -> bool {
        self.names().iter().any(|n| eq_name(n, name))
    }
}

fn push_unique<'a>(out: &mut Vec<&'a str>, name: &'a str) {
    if !name.is_empty() && !out.iter().any(|o| eq_name(o, name)) {
        out.push(name);
    }
}

fn eq_name(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// Builds the merged device list from a browse cache, sorted by name.
pub fn devices(cache: &Cache) -> Vec<Device> {
    let lookup = |s: &str| {
        Name::parse(s)
            .map(|svc| cache.instances(&svc))
            .unwrap_or_default()
    };
    let usable = |inst: &Instance| {
        let ep = Endpoint::from_instance(inst);
        if ep.is_none() {
            debug!("discover: incomplete instance {}", inst.name);
        }
        ep
    };
    let mut out: Vec<Device> = Vec::new();

    for inst in lookup(AIRPLAY_SERVICE) {
        let Some(endpoint) = usable(&inst) else {
            continue;
        };
        let txt = AirPlayTxt::parse(&inst.txt_pairs(), Source::AirPlay);
        out.push(Device {
            name: endpoint.instance.clone(),
            airplay: Some(AirPlayEndpoint { endpoint, txt }),
            raop: None,
        });
    }

    for inst in lookup(RAOP_SERVICE) {
        let Some(endpoint) = usable(&inst) else {
            continue;
        };
        let txt = AirPlayTxt::parse(&inst.txt_pairs(), Source::Raop);
        let (mac, name) = split_raop_name(&endpoint.instance);
        let name = name.to_owned();
        let free = |d: &&mut Device| d.raop.is_none();
        let slot = match &mac {
            Some(mac) => out
                .iter_mut()
                .filter(free)
                .find(|d| d.device_id().is_some_and(|id| id.eq_ignore_ascii_case(mac))),
            None => None,
        };
        let slot = match slot {
            Some(d) => Some(d),
            None => out
                .iter_mut()
                .filter(free)
                .find(|d| d.shares_addr(&endpoint) || d.has_name(&name)),
        };
        let raop = AirPlayEndpoint { endpoint, txt };
        match slot {
            Some(d) => d.raop = Some(raop),
            None => out.push(Device {
                name,
                airplay: None,
                raop: Some(raop),
            }),
        }
    }

    out.sort_by_key(|d| d.name.to_lowercase());
    out
}

/// Finds the receiver for a query: an address, an exact name
/// (case-insensitive), or a unique case-insensitive part of a name.
pub fn select<'a>(devices: &'a [Device], query: &str) -> Result<&'a Device> {
    if let Ok(addr) = query.parse::<IpAddr>() {
        return devices
            .iter()
            .find(|d| d.addrs().contains(&addr))
            .ok_or_else(|| Error::not_found(format!("no receiver found at {addr}")));
    }
    let q = query.to_lowercase();
    let exact: Vec<&Device> = devices
        .iter()
        .filter(|d| d.names().iter().any(|n| n.to_lowercase() == q))
        .collect();
    let candidates = if exact.is_empty() {
        devices
            .iter()
            .filter(|d| d.names().iter().any(|n| n.to_lowercase().contains(&q)))
            .collect()
    } else {
        exact
    };
    match candidates.as_slice() {
        [one] => Ok(one),
        [] => Err(Error::not_found(format!("no receiver named {query:?}"))
            .with_code("no-receiver")
            .with_device(query)),
        many => Err(Error::usage(format!(
            "{query:?} matches several receivers: {}",
            many.iter()
                .map(|d| format!("{:?}", d.name))
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

/// A cache from raw response packets (the tests' captured LAN).
#[cfg(test)]
pub fn cache_from_packets<'a>(
    packets: impl IntoIterator<Item = (IpAddr, &'a [u8])>,
) -> Result<Cache> {
    let mut cache = Cache::new();
    for (from, bytes) in packets {
        cache.insert(from, &crate::net::dns::Message::parse(bytes)?);
    }
    Ok(cache)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::net::dns::Message;
    use crate::util::vectors;

    /// The captured LAN responses (see `tests/fixtures/net/lan-airplay.txt`).
    pub(crate) fn lan_devices() -> Vec<Device> {
        let text =
            std::fs::read_to_string(vectors::path("tests/fixtures/net/lan-airplay.txt")).unwrap();
        let blocks = vectors::parse(&text);
        assert_eq!(blocks.len(), 26);
        let packets: Vec<(IpAddr, Vec<u8>)> = blocks
            .iter()
            .map(|b| (b.parse("from"), b.hex("msg")))
            .collect();
        let cache = cache_from_packets(packets.iter().map(|(ip, m)| (*ip, m.as_slice()))).unwrap();
        devices(&cache)
    }

    #[test]
    fn lan_capture_merges_airplay_and_raop() {
        let devs = lan_devices();
        assert_eq!(devs.len(), 13);
        for d in &devs {
            assert!(
                d.airplay.is_some() && d.raop.is_some(),
                "{} not merged",
                d.name
            );
        }
        let tv = select(&devs, "livingroom").unwrap();
        assert_eq!(tv.name, "Livingroom (2)");
        assert_eq!(tv.model(), Some("AppleTV6,2"));
        assert!(tv.airplay.as_ref().unwrap().txt.supports_mirroring());
        let ap = tv.airplay.as_ref().unwrap();
        assert_eq!(ap.endpoint.port, 7000);
        assert_eq!(ap.endpoint.host, "Livingroom.local");
        assert_eq!(
            ap.endpoint.addr(),
            "192.168.1.34".parse::<IpAddr>().unwrap()
        );
        assert_eq!(ap.txt.deviceid.as_deref(), Some("AA:BB:CC:00:00:0A"));
        assert_eq!(ap.txt.features, Some(0x3C17_7FDE_4A7F_DFD5));
        assert_eq!(ap.txt.flags, Some(0x644));
        assert_eq!(ap.txt.osvers.as_deref(), Some("26.6.1"));
        assert_eq!(ap.txt.pk.as_ref().map(Vec::len), Some(32));
        assert!(tv
            .raop
            .as_ref()
            .unwrap()
            .endpoint
            .instance
            .ends_with("@Livingroom"));
        // The Sonos speakers advertise AirPlay audio but not mirroring.
        let sonos = select(&devs, "Kitchen").unwrap();
        assert!(!sonos.airplay.as_ref().unwrap().txt.supports_mirroring());
        assert_eq!(sonos.model(), Some("One"));
        assert!(sonos.addrs()[1..].iter().all(IpAddr::is_ipv6));
    }

    #[test]
    fn lan_capture_truncations_never_panic() {
        let text =
            std::fs::read_to_string(vectors::path("tests/fixtures/net/lan-airplay.txt")).unwrap();
        for b in vectors::parse(&text) {
            let msg = b.hex("msg");
            assert!(Message::parse(&msg).is_ok());
            for len in 0..msg.len() {
                assert!(Message::parse(&msg[..len]).is_err());
            }
        }
    }

    #[test]
    fn selection_rules() {
        let devs = lan_devices();
        // Exact (case-insensitive) beats a part; unique parts work.
        assert_eq!(select(&devs, "MARTIN").unwrap().name, "Martin");
        assert_eq!(select(&devs, "bal").unwrap().name, "Balcony");
        assert_eq!(select(&devs, "armin’s").unwrap().model(), Some("Mac17,7"));
        // RAOP names count too.
        assert_eq!(select(&devs, "Livingroom").unwrap().name, "Livingroom (2)");
        assert_eq!(
            select(&devs, "192.168.1.34").unwrap().name,
            "Livingroom (2)"
        );
        let err = select(&devs, "b").unwrap_err();
        assert_eq!(err.kind(), crate::error::ErrorKind::Usage);
        assert!(err.to_string().contains("\"Balcony\""), "{err}");
        let err = select(&devs, "nope").unwrap_err();
        assert_eq!(err.kind(), crate::error::ErrorKind::NotFound);
        // The code and the name, for programs.
        assert_eq!(
            (err.code(), err.device()),
            (Some("no-receiver"), Some("nope"))
        );
        assert_eq!(
            select(&devs, "10.0.0.1").unwrap_err().kind(),
            crate::error::ErrorKind::NotFound
        );
    }
}
