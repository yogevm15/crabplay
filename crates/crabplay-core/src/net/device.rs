//! The AirPlay side of a receiver, merged from its AirPlay and RAOP
//! advertisements, plus finding one by name.

use std::net::IpAddr;

use super::dns::Name;
use super::mdns::{Cache, Instance};
use crate::airplay::credentials::Query;
use crate::airplay::txt::{split_raop_name, AirPlayTxt, Source};
use crate::error::{Error, Result};
use crate::types::Protocol;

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
        // A link-local IPv6 address is of no use without its interface.
        let mut addrs: Vec<IpAddr> = inst
            .addrs
            .iter()
            .filter(|a| !matches!(a, IpAddr::V6(a) if a.is_unicast_link_local()))
            .copied()
            .collect();
        // Without an A record, the sender's address will do.
        if !addrs.iter().any(IpAddr::is_ipv4) {
            if let Some(source) = inst.source.filter(|s| s.is_ipv4() || addrs.is_empty()) {
                addrs.insert(0, source);
            }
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

/// One AirPlay receiver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    /// Display name: the AirPlay instance name, else the RAOP name.
    pub name: String,
    pub airplay: Option<AirPlayEndpoint>,
    pub raop: Option<AirPlayEndpoint>,
}

impl Device {
    fn new(airplay: Option<AirPlayEndpoint>, raop: Option<AirPlayEndpoint>) -> Device {
        let name = match (&airplay, &raop) {
            (Some(a), _) => a.endpoint.instance.clone(),
            (None, Some(r)) => split_raop_name(&r.endpoint.instance).1.to_owned(),
            (None, None) => String::new(),
        };
        Device {
            name,
            airplay,
            raop,
        }
    }

    /// The service to connect to: AirPlay, else RAOP (older receivers).
    pub fn service(&self) -> Option<&AirPlayEndpoint> {
        self.airplay.as_ref().or(self.raop.as_ref())
    }

    /// Whether its AirPlay record and what that advertises are known. The
    /// RAOP record alone may have another port and lacks the device id, and
    /// pairing depends on the features and flags.
    pub fn is_complete(&self) -> bool {
        self.airplay
            .as_ref()
            .is_some_and(|a| a.txt.features.is_some())
    }

    /// What programs remember it by. The name of its service: no two on a
    /// network have the same, while two programs on one computer share its
    /// device id.
    pub fn id(&self) -> Option<String> {
        let service = self.service()?;
        Some(format!(
            "{}:{}",
            Protocol::AirPlay.as_str(),
            service.endpoint.instance
        ))
    }

    /// Whether `query` is one of its names or its id.
    pub fn is(&self, query: &str) -> bool {
        self.has_name(query) || self.id().as_deref() == Some(query)
    }

    /// What to look for in the stored pairings.
    pub fn query(&self) -> Query<'_> {
        let service = self.service();
        Query {
            public_key: service.and_then(|s| s.txt.pk.as_deref()),
            device_id: service.and_then(|s| s.txt.deviceid.as_deref()),
            names: self.names(),
            addr: service.map(|s| s.endpoint.addr()),
        }
    }

    /// Whether both are the same receiver, which may have been renamed or
    /// moved to another address: they share an id or a service instance.
    pub fn same_receiver(&self, other: &Device) -> bool {
        let ids = |d: &Device| {
            let raop = d.raop.as_ref();
            [
                d.device_id().map(str::to_ascii_uppercase),
                raop.and_then(|r| split_raop_name(&r.endpoint.instance).0),
            ]
        };
        let theirs = ids(other);
        ids(self)
            .iter()
            .any(|id| id.is_some() && theirs.contains(id))
            || self.same_service(other)
    }

    /// Whether they share a service instance. Unlike ids, no two programs
    /// have the same (two UxPlay on one computer do share its MAC address).
    pub fn same_service(&self, other: &Device) -> bool {
        let same = |a: &Option<AirPlayEndpoint>, b: &Option<AirPlayEndpoint>| match (a, b) {
            (Some(a), Some(b)) => a.endpoint.instance == b.endpoint.instance,
            _ => false,
        };
        same(&self.airplay, &other.airplay) || same(&self.raop, &other.raop)
    }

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

pub(super) fn eq_name(a: &str, b: &str) -> bool {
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
        out.push(Device::new(Some(AirPlayEndpoint { endpoint, txt }), None));
    }

    // A matching MAC settles where a RAOP record belongs, so those go
    // first; names and addresses only help with the rest.
    let mut rest = Vec::new();
    for inst in lookup(RAOP_SERVICE) {
        let Some(endpoint) = usable(&inst) else {
            continue;
        };
        let txt = AirPlayTxt::parse(&inst.txt_pairs(), Source::Raop);
        let (mac, _) = split_raop_name(&endpoint.instance);
        let raop = AirPlayEndpoint { endpoint, txt };
        let slot = out.iter_mut().find(|d| {
            d.raop.is_none()
                && d.device_id()
                    .zip(mac.as_deref())
                    .is_some_and(|(id, mac)| id.eq_ignore_ascii_case(mac))
        });
        match slot {
            Some(d) => d.raop = Some(raop),
            None => rest.push((mac, raop)),
        }
    }
    for (mac, raop) in rest {
        let (_, name) = split_raop_name(&raop.endpoint.instance);
        let slot = out.iter_mut().find(|d| {
            let (name, addr) = (d.has_name(name), d.shares_addr(&raop.endpoint));
            d.raop.is_none()
                && if d.device_id().is_some() && mac.is_some() {
                    // The ids differ: another receiver, unless everything
                    // else agrees (a second network interface's MAC).
                    name && addr
                } else {
                    name || addr
                }
        });
        match slot {
            Some(d) => d.raop = Some(raop),
            None => out.push(Device::new(None, Some(raop))),
        }
    }

    out.sort_by_key(|d| d.name.to_lowercase());
    out
}

/// Rounds a service may be missing from before it is dropped.
pub(super) const MAX_MISSED: u32 = 5;

/// The receivers found by browsing again and again. Multicast answers get
/// lost, so a service stays until several rounds in a row lacked it.
#[derive(Debug, Default)]
pub struct Known(Vec<Seen>);

#[derive(Debug)]
struct Seen {
    device: Device,
    /// Rounds since the AirPlay and the RAOP record were last heard.
    missed: [u32; 2],
}

impl Known {
    /// Takes the result of one browse round.
    pub fn round(&mut self, found: Vec<Device>) {
        for seen in &mut self.0 {
            seen.missed = seen.missed.map(|n| n + 1);
        }
        let mut heard = Vec::new();
        for device in &found {
            let take = |known: &mut Vec<Seen>, same: &dyn Fn(&Device) -> bool| {
                let (same, rest) = std::mem::take(known)
                    .into_iter()
                    .partition(|s: &Seen| same(&s.device));
                *known = rest;
                same
            };
            let mut same: Vec<Seen> = take(&mut self.0, &|old| device.same_service(old));
            if same.is_empty() {
                // Renamed, unless that name still answers as well.
                same = take(&mut self.0, &|old| {
                    device.same_receiver(old) && !found.iter().any(|d| d.same_service(old))
                });
            }
            let mut new = Seen {
                device: Device::new(device.airplay.clone(), device.raop.clone()),
                missed: [0, 0],
            };
            for old in same {
                new.keep_missing_from(old);
            }
            heard.push(new);
        }
        self.0.append(&mut heard);
        for seen in &mut self.0 {
            let Device { airplay, raop, .. } = &mut seen.device;
            for (service, missed) in [airplay, raop].into_iter().zip(seen.missed) {
                if missed >= MAX_MISSED {
                    *service = None;
                }
            }
        }
        self.0.retain(|s| s.device.service().is_some());
    }

    /// Every receiver, by name.
    pub fn devices(&self) -> Vec<Device> {
        let mut out: Vec<Device> = self
            .0
            .iter()
            .map(|s| Device::new(s.device.airplay.clone(), s.device.raop.clone()))
            .collect();
        out.sort_by_key(|d| d.name.to_lowercase());
        out
    }
}

impl Seen {
    /// Fills in what this round did not hear of a receiver.
    fn keep_missing_from(&mut self, old: Seen) {
        let new = [&mut self.device.airplay, &mut self.device.raop];
        let old_services = [old.device.airplay, old.device.raop];
        for (i, (new, old_service)) in new.into_iter().zip(old_services).enumerate() {
            let Some(old_service) = old_service else {
                continue;
            };
            match new {
                None => {
                    *new = Some(old_service);
                    self.missed[i] = old.missed[i];
                }
                // Heard, but without its TXT record.
                Some(new) if new.txt == AirPlayTxt::default() => new.txt = old_service.txt,
                Some(_) => {}
            }
        }
    }
}

/// Finds the receiver for a query: an address, an exact name
/// (case-insensitive), an id, or a unique case-insensitive part of a name.
pub fn select<'a>(devices: &'a [Device], query: &str) -> Result<&'a Device> {
    if let Ok(addr) = query.parse::<IpAddr>() {
        return devices
            .iter()
            .find(|d| d.addrs().contains(&addr))
            .ok_or_else(|| Error::not_found(format!("no receiver found at {addr}")));
    }
    let q = query.to_lowercase();
    let exact: Vec<&Device> = devices.iter().filter(|d| d.is(query)).collect();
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
    use crate::net::dns::{Message, RData, Record, FLAG_QR};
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

    const TV_IP: &str = "192.168.1.9";

    fn n(s: &str) -> Name {
        Name::parse(s).unwrap()
    }

    /// Adds one service of a receiver at `ip`, as its responder answers.
    fn announce(cache: &mut Cache, service: &str, label: &str, ip: &str, txt: &[&str]) {
        let instance = n(service).child(label.as_bytes()).unwrap();
        let host = n(&format!("host-{}.local", ip.replace('.', "-")));
        let addr: IpAddr = ip.parse().unwrap();
        let IpAddr::V4(a) = addr else { panic!() };
        let srv = RData::Srv {
            priority: 0,
            weight: 0,
            port: 7000,
            target: host.clone(),
        };
        let txt = txt.iter().map(|s| s.as_bytes().to_vec()).collect();
        let msg = Message {
            flags: FLAG_QR,
            answers: vec![
                Record::new(n(service), 4500, RData::Ptr(instance.clone())),
                Record::new(instance.clone(), 120, srv),
                Record::new(instance, 4500, RData::Txt(txt)),
                Record::new(host, 120, RData::A(a)),
            ],
            ..Message::default()
        };
        cache.insert(addr, &msg);
    }

    const ID: &str = "deviceid=AA:BB:CC:00:00:01";
    const FEATURES: &str = "features=0x4A7FDFD5,0x3C177FDE";

    /// One browse round that heard these services of the TV.
    fn tv(airplay: bool, raop: bool) -> Vec<Device> {
        let mut cache = Cache::new();
        if airplay {
            announce(&mut cache, AIRPLAY_SERVICE, "TV", TV_IP, &[ID, FEATURES]);
        }
        if raop {
            announce(
                &mut cache,
                RAOP_SERVICE,
                "AABBCC000001@TV",
                TV_IP,
                &["am=X"],
            );
        }
        devices(&cache)
    }

    #[test]
    fn raop_records_go_to_their_own_device() {
        // Another receiver with the TV's name, first in the cache.
        let mut cache = Cache::new();
        announce(&mut cache, AIRPLAY_SERVICE, "TV", TV_IP, &[ID]);
        announce(
            &mut cache,
            RAOP_SERVICE,
            "DDEEFF000001@TV",
            "192.168.1.7",
            &[],
        );
        announce(&mut cache, RAOP_SERVICE, "AABBCC000001@TV", TV_IP, &[]);
        let devs = devices(&cache);
        assert_eq!(devs.len(), 2);
        let tv = devs.iter().find(|d| d.airplay.is_some()).unwrap();
        assert_eq!(
            tv.raop.as_ref().unwrap().endpoint.instance,
            "AABBCC000001@TV"
        );

        // The MAC of the receiver's other network interface.
        let mut cache = Cache::new();
        announce(&mut cache, AIRPLAY_SERVICE, "TV", TV_IP, &[ID]);
        announce(&mut cache, RAOP_SERVICE, "DDEEFF000001@TV", TV_IP, &[]);
        assert_eq!(devices(&cache).len(), 1);
    }

    #[test]
    fn link_local_addresses_are_not_used() {
        let mut instance = Instance {
            name: n("TV._airplay._tcp.local"),
            service: n(AIRPLAY_SERVICE),
            host: Some(n("tv.local")),
            port: Some(7000),
            txt: Vec::new(),
            has_txt: false,
            addrs: vec!["fe80::1".parse().unwrap(), "2001:db8::1".parse().unwrap()],
            source: Some(TV_IP.parse().unwrap()),
        };
        let addrs = |i: &Instance| Endpoint::from_instance(i).map(|e| e.addrs);
        let v4: IpAddr = TV_IP.parse().unwrap();
        assert_eq!(addrs(&instance).unwrap()[0], v4);
        assert_eq!(addrs(&instance).unwrap().len(), 2);
        instance.addrs = vec!["fe80::1".parse().unwrap()];
        assert_eq!(addrs(&instance).unwrap(), [v4]);
        instance.source = None;
        assert_eq!(addrs(&instance), None);
    }

    #[test]
    fn known_devices_survive_lost_answers() {
        let mut known = Known::default();
        known.round(tv(true, true));
        let whole = known.devices();
        assert_eq!(whole.len(), 1);

        // Only one of the services, or nothing at all.
        for round in [tv(false, true), tv(true, false), vec![], tv(false, true)] {
            known.round(round);
            assert_eq!(known.devices(), whole);
        }

        // Without its TXT record it keeps the last one.
        let mut bare = tv(true, false);
        bare[0].airplay.as_mut().unwrap().txt = AirPlayTxt::default();
        known.round(bare);
        assert_eq!(known.devices(), whole);

        // A new address replaces the old one.
        let mut moved = tv(true, true);
        for d in &mut moved {
            let addrs = &mut d.airplay.as_mut().unwrap().endpoint.addrs;
            *addrs = vec!["192.168.1.77".parse().unwrap()];
        }
        known.round(moved.clone());
        assert_eq!(known.devices(), moved);
    }

    #[test]
    fn known_devices_expire() {
        let mut known = Known::default();
        known.round(tv(true, true));
        // A service that is gone goes, the other one stays.
        for _ in 0..MAX_MISSED {
            assert!(known.devices()[0].airplay.is_some());
            known.round(tv(false, true));
        }
        assert_eq!(known.devices(), tv(false, true));
        for _ in 0..MAX_MISSED {
            assert_eq!(known.devices().len(), 1);
            known.round(Vec::new());
        }
        assert!(known.devices().is_empty());
    }

    #[test]
    fn a_renamed_device_is_one_device() {
        let mut known = Known::default();
        known.round(tv(true, true));
        let mut cache = Cache::new();
        announce(
            &mut cache,
            AIRPLAY_SERVICE,
            "Cinema",
            TV_IP,
            &[ID, FEATURES],
        );
        known.round(devices(&cache));
        let devs = known.devices();
        assert_eq!(devs.len(), 1);
        assert_eq!(devs[0].name, "Cinema");

        // First seen in two halves that turn out to be one.
        let mut known = Known::default();
        let mut half = tv(true, false);
        half[0].airplay.as_mut().unwrap().txt = AirPlayTxt::default();
        known.round(half);
        known.round(tv(false, true));
        assert_eq!(known.devices().len(), 2);
        known.round(tv(true, true));
        assert_eq!(known.devices(), tv(true, true));
    }

    /// Two UxPlay on one computer have the same id.
    #[test]
    fn programs_that_share_an_id_stay_apart() {
        let both = || {
            let mut cache = Cache::new();
            for name in ["A", "B"] {
                announce(&mut cache, AIRPLAY_SERVICE, name, TV_IP, &[ID, FEATURES]);
            }
            devices(&cache)
        };
        let names =
            |k: &Known| -> Vec<String> { k.devices().iter().map(|d| d.name.clone()).collect() };
        let mut known = Known::default();
        for _ in 0..3 {
            known.round(both());
            assert_eq!(names(&known), ["A", "B"]);
        }
        // One answer got lost.
        known.round(both().into_iter().take(1).collect());
        assert_eq!(names(&known), ["A", "B"]);
    }

    #[test]
    fn selection_rules() {
        let devs = lan_devices();
        // Exact (case-insensitive) beats a part; unique parts work.
        assert_eq!(select(&devs, "MARTIN").unwrap().name, "Martin");
        assert_eq!(select(&devs, "bal").unwrap().name, "Balcony");
        assert_eq!(select(&devs, "armin’s").unwrap().model(), Some("Mac17,7"));
        assert_eq!(select(&devs, "airplay:Martin").unwrap().name, "Martin");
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
