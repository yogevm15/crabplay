//! One row for each physical receiver, whatever protocols it was found
//! with, and which of them suits what.

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};

use super::device::{eq_name, Device, Endpoint, Known, MAX_MISSED, MAX_SERVICES};
use super::direct::{format_mac, parse_mac, DirectPeer};
use super::dns::Name;
use super::mdns::{Cache, Instance};
use crate::airplay::txt::AirPlayTxt;
use crate::error::{Error, Result};
use crate::storage::clean;
use crate::types::Protocol;

/// What is sent to a receiver; the best protocol depends on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    /// The screen, or whatever a program draws: a short delay counts.
    Screen,
    /// A video file: at its best when the receiver plays it by itself.
    Video,
    /// A sound file.
    Audio,
}

/// What a receiver asks for before it can be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Need {
    /// The PIN that it shows when a session starts, once. Some receivers call
    /// it a password, so one that really has a password asks for it here, too.
    Pin,
    /// A connection by Wi-Fi Direct, which the program has to bring
    /// ([`Options::direct`](crate::Options::direct)): it is not on the network.
    WifiDirect,
}

/// A Google Cast receiver (`_googlecast._tcp`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cast {
    pub endpoint: Endpoint,
    /// Stays the same when it is renamed.
    pub id: String,
    pub name: String,
    pub model: Option<String>,
    /// It has a screen.
    pub video: bool,
    /// Several speakers that play together. It has the address of one.
    pub group: bool,
}

pub const CAST_SERVICE: &str = "_googlecast._tcp.local";

/// The bits in `ca`, what a Cast receiver can do.
const CAST_VIDEO: u32 = 1 << 0;
const CAST_GROUP: u32 = 1 << 5;

/// The Google Cast receivers that answered.
pub fn casts(cache: &Cache) -> Vec<Cast> {
    let instances = Name::parse(CAST_SERVICE).map(|service| cache.instances(&service));
    let instances = instances.unwrap_or_default();
    instances.iter().filter_map(Cast::from_instance).collect()
}

impl Cast {
    /// `None` while something is missing: its name is only in the TXT record,
    /// that of the service is a number.
    fn from_instance(instance: &Instance) -> Option<Cast> {
        let txt = instance.txt_pairs();
        let text = |key: &str| {
            let (_, value) = txt.iter().find(|(k, _)| k == key)?;
            let text = clean(&String::from_utf8_lossy(value.as_deref()?));
            Some(text).filter(|t| !t.is_empty())
        };
        let can = text("ca").and_then(|ca| ca.parse().ok());
        let endpoint = Endpoint::from_instance(instance)?;
        Some(Cast::new(
            endpoint,
            text("id")?,
            text("fn")?,
            text("md"),
            can,
        ))
    }

    /// `can`: the bits of `ca`, if it says them.
    pub fn new(
        endpoint: Endpoint,
        id: String,
        name: String,
        model: Option<String>,
        can: Option<u32>,
    ) -> Cast {
        // In doubt it can do everything, and says so if not.
        let can = can.unwrap_or(CAST_VIDEO);
        Cast {
            endpoint,
            id,
            name,
            model,
            video: can & CAST_VIDEO != 0,
            group: can & CAST_GROUP != 0,
        }
    }
}

/// A UPnP media renderer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dlna {
    /// The URL of its description, with another port after every start.
    pub location: String,
    pub addr: IpAddr,
    /// Its unique device name, which stays the same.
    pub udn: String,
    pub name: String,
    pub model: Option<String>,
    pub video: bool,
    pub audio: bool,
}

/// The service type of Miracast receivers on the network.
pub const DISPLAY_SERVICE: &str = "_display._tcp.local";

/// A Miracast receiver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Miracast {
    pub name: String,
    /// Its Wi-Fi Direct address, if it was found that way.
    pub mac: Option<[u8; 6]>,
    /// Where it is on the network, if it can be reached there
    /// (`_display._tcp`).
    pub endpoint: Option<Endpoint>,
}

/// What [`merge`] and [`Kept`] have to know of a receiver's service.
pub trait Service: Clone {
    /// Stays the same as long as possible.
    fn id(&self) -> String;
    fn name(&self) -> &str;
    /// None before a Wi-Fi Direct connection.
    fn addrs(&self) -> &[IpAddr];
    fn mac(&self) -> Option<[u8; 6]> {
        None
    }
}

impl Service for Cast {
    fn id(&self) -> String {
        self.id.clone()
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn addrs(&self) -> &[IpAddr] {
        &self.endpoint.addrs
    }
}

impl Service for Dlna {
    fn id(&self) -> String {
        self.udn.clone()
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn addrs(&self) -> &[IpAddr] {
        std::slice::from_ref(&self.addr)
    }

    /// Many put it at the end of their unique name, as the first version of
    /// UUIDs has it. That tells for a TV with two addresses, one for each
    /// network.
    fn mac(&self) -> Option<[u8; 6]> {
        let (_, node) = self.udn.rsplit_once('-')?;
        let node = u64::from_str_radix(node, 16)
            .ok()
            .filter(|_| node.len() == 12)?;
        let [_, _, mac @ ..] = node.to_be_bytes();
        Some(mac)
    }
}

impl Miracast {
    /// Those that answered on the network.
    pub fn all(cache: &Cache) -> Vec<Miracast> {
        let service = Name::parse(DISPLAY_SERVICE);
        let instances = service.map(|s| cache.instances(&s)).unwrap_or_default();
        let endpoints = instances.iter().filter_map(Endpoint::from_instance);
        let receiver = |e: Endpoint| Miracast {
            name: e.instance.clone(),
            mac: None,
            endpoint: Some(e),
        };
        endpoints.map(receiver).collect()
    }

    /// One that Wi-Fi Direct found.
    fn direct(peer: &DirectPeer) -> Miracast {
        Miracast {
            name: peer.name.clone(),
            mac: Some(peer.mac),
            endpoint: None,
        }
    }

    /// One for each way it was found. The network comes first: Wi-Fi Direct is
    /// only searched when the user asks for it.
    fn ids(&self) -> Vec<String> {
        let mac = self.mac.map(format_mac);
        let on_network = self.endpoint.is_some() || mac.is_none();
        let name = on_network.then(|| self.name.clone());
        name.into_iter().chain(mac).collect()
    }
}

impl Service for Miracast {
    fn id(&self) -> String {
        self.ids().swap_remove(0)
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn addrs(&self) -> &[IpAddr] {
        self.endpoint.as_ref().map_or(&[], |e| &e.addrs)
    }

    fn mac(&self) -> Option<[u8; 6]> {
        self.mac
    }
}

/// The services of one protocol, which stay through a few lost answers.
#[derive(Debug)]
struct Kept<T>(BTreeMap<String, (T, u32)>);

impl<T> Default for Kept<T> {
    fn default() -> Kept<T> {
        Kept(BTreeMap::new())
    }
}

/// Rounds a Google Cast service may be missing from: two minutes. Some
/// receivers only answer now and then while they have nothing to do.
const CAST_MISSED: u32 = 35;

impl<T: Service> Kept<T> {
    /// Takes what was `found` this time, up to [`MAX_SERVICES`]. What was
    /// missing from `max_missed` rounds is dropped.
    fn round(&mut self, found: Vec<T>, max_missed: u32) {
        for (_, missed) in self.0.values_mut() {
            *missed += 1;
        }
        let found = found.into_iter().map(|s| (s.id(), (s, 0)));
        let (known, new): (Vec<_>, Vec<_>) = found.partition(|(id, _)| self.0.contains_key(id));
        self.0.extend(known);
        self.0.retain(|_, (_, missed)| *missed < max_missed);
        let room = MAX_SERVICES.saturating_sub(self.0.len());
        self.0.extend(new.into_iter().take(room));
    }

    fn services(&self) -> Vec<T> {
        self.0.values().map(|(s, _)| s.clone()).collect()
    }
}

/// What was found, by protocol.
#[derive(Debug, Default)]
pub struct Found {
    pub airplay: Vec<Device>,
    pub cast: Vec<Cast>,
    pub dlna: Vec<Dlna>,
    pub miracast: Vec<Miracast>,
}

/// What browsing again and again has found.
#[derive(Debug, Default)]
pub struct Around {
    airplay: Known,
    cast: Kept<Cast>,
    dlna: Kept<Dlna>,
    miracast: Kept<Miracast>,
    /// Whoever looks for these knows how long they stay.
    direct: Vec<DirectPeer>,
}

impl Around {
    /// Takes the result of one browse round.
    pub fn round(&mut self, found: Found) {
        self.airplay.round(found.airplay);
        self.cast.round(found.cast, CAST_MISSED);
        self.dlna.round(found.dlna, MAX_MISSED);
        self.miracast.round(found.miracast, MAX_MISSED);
    }

    /// Takes all that Wi-Fi Direct finds now; false if nothing changed.
    pub fn set_direct(&mut self, peers: Vec<DirectPeer>) -> bool {
        let changed = self.direct != peers;
        self.direct = peers;
        changed
    }

    /// Every receiver, by name.
    pub fn receivers(&self) -> Vec<Receiver> {
        let mut miracast = self.miracast.services();
        miracast.extend(self.direct.iter().map(Miracast::direct));
        merge(Found {
            airplay: self.airplay.devices(),
            cast: self.cast.services(),
            dlna: self.dlna.services(),
            miracast,
        })
    }
}

/// One physical receiver: at least one of its services is there.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Receiver {
    pub airplay: Option<Device>,
    pub cast: Option<Cast>,
    pub dlna: Option<Dlna>,
    pub miracast: Option<Miracast>,
}

impl Receiver {
    /// Its names, starting with the one that its owner most likely gave it:
    /// TVs announce their model to some protocols.
    fn names(&self) -> Vec<&str> {
        let mut names: Vec<&str> = self.airplay.iter().flat_map(Device::names).collect();
        names.extend(self.cast.iter().map(Service::name));
        names.extend(self.dlna.iter().map(Service::name));
        names.extend(self.miracast.iter().map(Service::name));
        names
    }

    /// The name to show.
    pub fn name(&self) -> &str {
        self.names().first().copied().unwrap_or_default()
    }

    pub fn model(&self) -> Option<&str> {
        let cast = || self.cast.as_ref()?.model.as_deref();
        let dlna = || self.dlna.as_ref()?.model.as_deref();
        self.airplay
            .as_ref()
            .and_then(Device::model)
            .or_else(cast)
            .or_else(dlna)
    }

    /// Its addresses, IPv4 first.
    pub fn addrs(&self) -> Vec<IpAddr> {
        let mut all: Vec<IpAddr> = self.airplay.iter().flat_map(Device::addrs).collect();
        all.extend(self.cast.iter().flat_map(Service::addrs));
        all.extend(self.dlna.iter().flat_map(Service::addrs));
        all.extend(self.miracast.iter().flat_map(Service::addrs));
        let mut out: Vec<IpAddr> = Vec::new();
        for addr in all {
            if !out.contains(&addr) {
                out.push(addr);
            }
        }
        out.sort_by_key(IpAddr::is_ipv6);
        out
    }

    /// Where it answers to `protocol`, if it speaks that.
    pub fn addr(&self, protocol: Protocol) -> Option<SocketAddr> {
        let endpoint = match protocol {
            Protocol::AirPlay => &self.airplay.as_ref()?.service()?.endpoint,
            Protocol::Cast => &self.cast.as_ref()?.endpoint,
            Protocol::Miracast => self.miracast.as_ref()?.endpoint.as_ref()?,
            Protocol::Dlna => {
                let dlna = self.dlna.as_ref()?;
                // `http://192.168.1.20:9197/dmr`
                let host = dlna.location.split('/').nth(2)?;
                let port = host
                    .rsplit_once(':')
                    .and_then(|(_, port)| port.parse().ok());
                return Some(SocketAddr::new(dlna.addr, port.unwrap_or(80)));
            }
        };
        Some(SocketAddr::new(endpoint.addr(), endpoint.port))
    }

    /// Whether its Miracast side is not on the network.
    pub fn only_direct(&self) -> bool {
        self.miracast.as_ref().is_some_and(|m| m.endpoint.is_none())
    }

    /// Whether `address`, with a port or without, is one of its own.
    pub fn is_at(&self, address: &str) -> bool {
        if let Ok(ip) = address.parse() {
            return self.addrs().contains(&ip);
        }
        let airplay = self.airplay.iter().filter_map(Device::service);
        let miracast = self.miracast.iter().filter_map(|m| m.endpoint.as_ref());
        let mut ports = airplay
            .map(|a| a.endpoint.port)
            .chain(self.cast.iter().map(|c| c.endpoint.port))
            .chain(miracast.map(|e| e.port));
        address
            .parse::<SocketAddr>()
            .is_ok_and(|a| self.addrs().contains(&a.ip()) && ports.any(|port| port == a.port()))
    }

    /// What it is remembered by: any of these finds it again, also after it
    /// was found with another protocol or no longer is with one.
    pub fn ids(&self) -> Vec<String> {
        use Protocol::*;
        [AirPlay, Cast, Dlna, Miracast]
            .into_iter()
            .flat_map(|protocol| self.ids_with(protocol))
            .collect()
    }

    /// Those that it has with `protocol`.
    fn ids_with(&self, protocol: Protocol) -> Vec<String> {
        let ids: Vec<String> = match protocol {
            Protocol::AirPlay => {
                let id = self.airplay.as_ref().and_then(Device::id);
                id.map(str::to_owned).into_iter().collect()
            }
            Protocol::Cast => self.cast.iter().map(Service::id).collect(),
            Protocol::Dlna => self.dlna.iter().map(Service::id).collect(),
            Protocol::Miracast => self.miracast.iter().flat_map(Miracast::ids).collect(),
        };
        let with_protocol = |id| format!("{}:{id}", protocol.as_str());
        ids.into_iter().map(with_protocol).collect()
    }

    /// Whether `query` is one of its names or ids.
    pub fn is(&self, query: &str) -> bool {
        self.names().iter().any(|name| eq_name(name, query))
            || self.ids().iter().any(|id| id == query)
    }

    /// Whether both were found with `protocol` as the same service. AirPlay
    /// has more to go by ([`Device::same_service`]).
    pub fn same_service(&self, other: &Receiver, protocol: Protocol) -> bool {
        match (protocol, &self.airplay, &other.airplay) {
            (Protocol::AirPlay, Some(a), Some(b)) => a.same_service(b),
            _ => {
                let theirs = other.ids_with(protocol);
                self.ids_with(protocol).iter().any(|id| theirs.contains(id))
            }
        }
    }

    /// This one, and what `before` had that was not found this time.
    pub fn or(self, before: &Receiver) -> Receiver {
        let mut now = Receiver {
            airplay: self.airplay.or_else(|| before.airplay.clone()),
            cast: self.cast.or_else(|| before.cast.clone()),
            dlna: self.dlna.or_else(|| before.dlna.clone()),
            miracast: self.miracast.or_else(|| before.miracast.clone()),
        };
        if let (Some(now), Some(before)) = (&mut now.miracast, &before.miracast) {
            now.mac = now.mac.or(before.mac);
        }
        now
    }

    /// What the apps remembered it by when they only knew AirPlay: its name
    /// there or, on Windows, its device id.
    pub fn old_ids(&self) -> Vec<String> {
        let service = self.airplay.as_ref().and_then(|d| d.airplay.as_ref());
        service
            .into_iter()
            .flat_map(|s| [Some(s.endpoint.instance.clone()), s.txt.deviceid.clone()])
            .flatten()
            .collect()
    }

    fn mac(&self) -> Option<[u8; 6]> {
        let service = self.airplay.as_ref()?.airplay.as_ref()?;
        parse_mac(service.txt.deviceid.as_deref()?)
    }

    /// Its AirPlay record, if it mirrors: that carries files as well.
    fn mirroring(&self) -> Option<&AirPlayTxt> {
        let txt = &self.airplay.as_ref()?.airplay.as_ref()?.txt;
        txt.supports_mirroring().then_some(txt)
    }

    /// The protocols for `kind`, the best first; empty: it cannot do that.
    /// `paired`: with AirPlay.
    pub fn protocols(&self, kind: Kind, paired: bool) -> Vec<Protocol> {
        let need = self.needs(Protocol::AirPlay, paired);
        // It may be a password, which cannot be given.
        let doubtful = need.is_some() && !self.mirroring().is_some_and(AirPlayTxt::pin_required);
        let mut order = match kind {
            // AirPlay mirrors best, but no PIN is better than a PIN. A
            // renderer is several seconds behind.
            Kind::Screen if need.is_none() => [
                Protocol::AirPlay,
                Protocol::Cast,
                Protocol::Miracast,
                Protocol::Dlna,
            ],
            Kind::Screen => [
                Protocol::Cast,
                Protocol::AirPlay,
                Protocol::Miracast,
                Protocol::Dlna,
            ],
            // Some receivers play the file itself, for the others it is
            // mirrored.
            Kind::Video | Kind::Audio => [
                Protocol::Cast,
                Protocol::Dlna,
                Protocol::AirPlay,
                Protocol::Miracast,
            ],
        };
        order.sort_by_key(|p| *p == Protocol::AirPlay && doubtful);
        order
            .into_iter()
            .filter(|p| match p {
                Protocol::AirPlay => self.mirroring().is_some(),
                Protocol::Cast => self
                    .cast
                    .as_ref()
                    .is_some_and(|c| c.video || kind == Kind::Audio),
                Protocol::Miracast => self.miracast.is_some(),
                Protocol::Dlna => self.dlna.as_ref().is_some_and(|d| match kind {
                    Kind::Audio => d.audio,
                    Kind::Screen | Kind::Video => d.video,
                }),
            })
            .collect()
    }

    /// What it asks for with `protocol`. A PIN is only needed until it is
    /// `paired`.
    pub fn needs(&self, protocol: Protocol, paired: bool) -> Option<Need> {
        if protocol == Protocol::Miracast {
            return self.only_direct().then_some(Need::WifiDirect);
        }
        match self.mirroring()? {
            _ if paired || protocol != Protocol::AirPlay => None,
            txt => (txt.pin_required() || txt.password_required()).then_some(Need::Pin),
        }
    }
}

/// Puts the services of each physical receiver together, by name.
pub fn merge(found: Found) -> Vec<Receiver> {
    let airplay = |d| Receiver {
        airplay: Some(d),
        ..Receiver::default()
    };
    let mut rows: Vec<Receiver> = found.airplay.into_iter().map(airplay).collect();
    let (groups, cast) = found.cast.into_iter().partition(|c| c.group);
    add(&mut rows, cast, |r, c| put(&mut r.cast, c));
    add(&mut rows, found.dlna, |r, d| put(&mut r.dlna, d));
    let on_network = |m: &Miracast| m.endpoint.is_some();
    let (network, direct) = found.miracast.into_iter().partition(on_network);
    add(&mut rows, network, |r, m| put(&mut r.miracast, m));
    // A TV that offers both is one receiver with two ways to connect.
    add(&mut rows, direct, |r, m| match &mut r.miracast {
        Some(network) if network.mac.is_none() => {
            network.mac = m.mac;
            None
        }
        slot => put(slot, m),
    });
    // Last: none of the others is the group, only one of its speakers.
    rows.extend(groups.into_iter().map(|g| Receiver {
        cast: Some(g),
        ..Receiver::default()
    }));
    rows.sort_by_cached_key(|r| (r.name().to_lowercase(), r.ids()));
    rows
}

/// Fills an empty `slot`; hands `service` back if it is taken.
fn put<T>(slot: &mut Option<T>, service: T) -> Option<T> {
    match slot {
        Some(_) => Some(service),
        None => {
            *slot = Some(service);
            None
        }
    }
}

/// Adds the services of one protocol to the rows they belong to with `put`,
/// which hands back what a row does not take: that gets a row of its own.
fn add<T: Service>(
    rows: &mut Vec<Receiver>,
    found: Vec<T>,
    put: fn(&mut Receiver, T) -> Option<T>,
) {
    let places: Vec<Option<usize>> = (0..found.len())
        .map(|i| {
            let (before, rest) = found.split_at(i);
            place(rows, &rest[0], before.iter().chain(&rest[1..]))
        })
        .collect();
    for (service, place) in found.into_iter().zip(places) {
        let left = match place {
            Some(i) => put(&mut rows[i], service),
            None => Some(service),
        };
        if let Some(service) = left {
            let mut row = Receiver::default();
            put(&mut row, service);
            rows.push(row);
        }
    }
}

/// The row that `service` belongs to; `others` were found with the same
/// protocol. In doubt none: two rows for one TV are a small nuisance, but
/// the wrong row would send the screen to the neighbour's.
fn place<'a, T: Service + 'a>(
    rows: &[Receiver],
    service: &T,
    mut others: impl Iterator<Item = &'a T>,
) -> Option<usize> {
    let named = |r: &Receiver| r.names().iter().any(|n| eq_name(n, service.name()));
    let mac = service.mac().map(plain);
    let by_mac = |r: &Receiver| mac.is_some() && r.mac().map(plain) == mac;
    if service.addrs().is_empty() {
        let twin = others.any(|o| eq_name(o.name(), service.name()));
        return only(rows, by_mac).or_else(|| only(rows, named).filter(|_| !twin));
    }
    let shares = |addrs: &[IpAddr]| addrs.iter().any(|a| service.addrs().contains(a));
    let there = |r: &Receiver| shares(&r.addrs());
    // The name does not matter then: a TV can have one for each protocol.
    // But several programs on one computer share its address, too.
    let alone = !others.any(|o| shares(o.addrs()));
    only(rows, there)
        .filter(|_| alone)
        .or_else(|| only(rows, |r| there(r) && named(r)))
        .or_else(|| only(rows, by_mac))
}

/// The only row for which `is` holds.
fn only(rows: &[Receiver], is: impl Fn(&Receiver) -> bool) -> Option<usize> {
    let mut all = (0..rows.len()).filter(|&i| is(&rows[i]));
    all.next().filter(|_| all.next().is_none())
}

/// A MAC address without the bit that says it was made up: the Wi-Fi Direct
/// address of a device often differs from its real one in nothing else.
fn plain(mut mac: [u8; 6]) -> [u8; 6] {
    mac[0] &= !2;
    mac
}

/// Finds the receiver for a query: an address, an exact name
/// (case-insensitive), an id, or a unique case-insensitive part of a name.
pub fn select<'a>(receivers: &'a [Receiver], query: &str) -> Result<&'a Receiver> {
    if let Ok(addr) = query.parse::<IpAddr>() {
        return receivers
            .iter()
            .find(|r| r.addrs().contains(&addr))
            .ok_or_else(|| Error::not_found(format!("no receiver found at {addr}")));
    }
    let q = query.to_lowercase();
    let mut matching: Vec<&Receiver> = receivers.iter().filter(|r| r.is(query)).collect();
    if matching.is_empty() {
        let part = |r: &&Receiver| r.names().iter().any(|n| n.to_lowercase().contains(&q));
        matching = receivers.iter().filter(part).collect();
    }
    match matching.as_slice() {
        [one] => return Ok(one),
        [] => {
            return Err(Error::not_found(format!("no receiver named {query:?}"))
                .with_code("no-receiver")
                .with_device(query))
        }
        _ => {}
    }
    // A name that found one AirPlay receiver before others were looked for
    // still does.
    let mut airplay = matching.iter().filter(|r| r.airplay.is_some());
    if let (Some(one), None) = (airplay.next(), airplay.next()) {
        return Ok(one);
    }
    let names: Vec<String> = matching.iter().map(|r| format!("{:?}", r.name())).collect();
    let names = names.join(", ");
    Err(Error::usage(format!(
        "{query:?} matches several receivers: {names}"
    )))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::net::device::tests::lan_devices;

    /// "Livingroom (2)" of the captured network, `AA:BB:CC:00:00:0A`.
    const TV: &str = "192.168.1.34";

    fn endpoint(ip: &str, port: u16) -> Endpoint {
        Endpoint {
            instance: format!("{ip}-{port}"),
            host: "host.local".into(),
            port,
            addrs: vec![ip.parse().unwrap()],
        }
    }

    pub(crate) fn cast(name: &str, ip: &str) -> Cast {
        Cast {
            endpoint: endpoint(ip, 8009),
            id: format!("id of {name}"),
            name: name.into(),
            model: None,
            video: true,
            group: false,
        }
    }

    pub(crate) fn dlna(name: &str, ip: &str) -> Dlna {
        Dlna {
            location: format!("http://{ip}:9197/dmr"),
            addr: ip.parse().unwrap(),
            udn: format!("uuid:{name}"),
            name: name.into(),
            model: None,
            video: true,
            audio: true,
        }
    }

    fn direct(name: &str, mac: &str) -> Miracast {
        Miracast {
            name: name.into(),
            mac: parse_mac(mac),
            endpoint: None,
        }
    }

    /// A Miracast receiver on the network.
    pub(crate) fn display(name: &str, ip: &str) -> Miracast {
        Miracast {
            name: name.into(),
            mac: None,
            endpoint: Some(endpoint(ip, 7250)),
        }
    }

    /// The captured network, and these.
    fn lan(cast: Vec<Cast>, dlna: Vec<Dlna>, miracast: Vec<Miracast>) -> Vec<Receiver> {
        merge(Found {
            airplay: lan_devices(),
            cast,
            dlna,
            miracast,
        })
    }

    /// The name of each row and the initials of its protocols.
    fn rows(all: &[Receiver]) -> Vec<(&str, String)> {
        let initials = |r: &Receiver| {
            let has = [
                r.airplay.is_some().then_some('A'),
                r.cast.is_some().then_some('C'),
                r.dlna.is_some().then_some('D'),
                r.miracast.is_some().then_some('M'),
            ];
            has.into_iter().flatten().collect()
        };
        all.iter().map(|r| (r.name(), initials(r))).collect()
    }

    #[test]
    fn miracast_receivers_answer_on_the_network() {
        use crate::net::dns::{Message, RData, Record, FLAG_QR};
        let n = |s: &str| Name::parse(s).unwrap();
        let instance = n("Meeting Room._display._tcp.local");
        let srv = RData::Srv {
            priority: 0,
            weight: 0,
            port: 7250,
            target: n("pc.local"),
        };
        let id = b"container_id=5d1b2b0e-6d0f-4a0e-8a7c-0d7f3a1f2b3c".to_vec();
        let answer = Message {
            flags: FLAG_QR,
            answers: vec![
                Record::new(n(DISPLAY_SERVICE), 120, RData::Ptr(instance.clone())),
                Record::new(instance.clone(), 120, srv),
                Record::new(instance, 120, RData::Txt(vec![id])),
                Record::new(n("pc.local"), 120, RData::A([10, 0, 0, 5].into())),
            ],
            ..Message::default()
        };
        let mut cache = Cache::new();
        cache.insert([10, 0, 0, 5].into(), &answer);
        let all = merge(Found {
            miracast: Miracast::all(&cache),
            ..Found::default()
        });
        assert_eq!(rows(&all), [("Meeting Room", "M".into())]);
        let addr = all[0].addr(Protocol::Miracast).unwrap();
        assert_eq!(addr.to_string(), "10.0.0.5:7250");
        assert_eq!(all[0].ids(), ["miracast:Meeting Room"]);
    }

    #[test]
    fn a_tv_with_everything_is_one_row() {
        let everything = [
            display("[TV] Model X", TV),
            // It has the name that the TV has with DLNA.
            direct("[TV] Model X", "10:20:30:40:50:60"),
            // By its MAC address, but for the bit of made-up ones.
            direct("DIRECT-xy", "A8:BB:CC:00:00:0A"),
        ];
        for miracast in everything {
            let all = lan(
                vec![cast("Living TV", TV)],
                vec![dlna("[TV] Model X", TV)],
                vec![miracast],
            );
            assert_eq!(all.len(), 13);
            assert!(rows(&all).contains(&("Livingroom (2)", "ACDM".into())));
        }
    }

    /// With a cable it answers DLNA there, but AirPlay on Wi-Fi.
    #[test]
    fn a_renderer_on_another_address_is_known_by_its_mac() {
        for (udn, merged) in [
            ("uuid:9ab0c000-f668-11de-9976-aabbcc00000a", true),
            ("uuid:9ab0c000-f668-11de-9976-aabbcc00000b", false),
            ("uuid:0a", false),
        ] {
            let mut renderer = dlna("[TV] Model X", "10.0.0.5");
            renderer.udn = udn.into();
            let all = lan(vec![], vec![renderer], vec![]);
            assert_eq!(all.len(), if merged { 13 } else { 14 }, "{udn}");
            assert_eq!(tv(&all).dlna.is_some(), merged, "{udn}");
        }
    }

    #[test]
    fn both_kinds_of_miracast_are_one_receiver() {
        // By its name, or by the MAC address that AirPlay announces.
        for (name, mac) in [
            ("[tv] model x", "10:20:30:40:50:60"),
            ("DIRECT-xy", "A8:BB:CC:00:00:0A"),
        ] {
            let miracast = vec![direct(name, mac), display("[TV] Model X", TV)];
            let all = lan(vec![], vec![dlna("[TV] Model X", TV)], miracast);
            assert_eq!(all.len(), 13);
            assert!(rows(&all).contains(&("Livingroom (2)", "ADM".into())));
            let both = tv(&all).miracast.as_ref().unwrap();
            assert_eq!(
                (both.mac, both.addrs()),
                (parse_mac(mac), &[TV.parse().unwrap()][..])
            );
        }

        let den = || display("Den", "10.0.0.5");
        let first = direct("Den", "10:00:00:00:00:01");
        let merged = |miracast| {
            merge(Found {
                miracast,
                ..Found::default()
            })
        };
        let all = merged(vec![den(), first.clone()]);
        assert_eq!(all.len(), 1);
        // Either finds it again when the other is gone.
        assert_eq!(all[0].ids(), ["miracast:Den", "miracast:10:00:00:00:00:01"]);
        // Which of these is the one on the network?
        let second = direct("Den", "10:00:00:00:00:02");
        assert_eq!(merged(vec![den(), first, second]).len(), 3);
    }

    #[test]
    fn what_only_looks_alike_stays_apart() {
        let mut everywhere = cast("Everywhere", "10.0.0.5");
        everywhere.group = true;
        let all = merge(Found {
            airplay: Vec::new(),
            cast: vec![everywhere, cast("Kitchen", "10.0.0.5")],
            dlna: vec![dlna("Kitchen speaker", "10.0.0.5"), dlna("TV", "10.0.0.6")],
            miracast: vec![
                // Two TVs of a kind: which one is the one with DLNA?
                direct("TV", "10:00:00:00:00:01"),
                direct("TV", "10:00:00:00:00:02"),
            ],
        });
        let expected = [
            ("Everywhere", "C"),
            ("Kitchen", "CD"),
            ("TV", "D"),
            ("TV", "M"),
            ("TV", "M"),
        ];
        assert_eq!(rows(&all), expected.map(|(n, p)| (n, p.to_owned())));
    }

    #[test]
    fn the_name_decides_between_programs_on_one_computer() {
        let players = |names: [&str; 2]| names.map(|n| dlna(n, TV)).to_vec();
        let all = lan(vec![], players(["Kodi", "livingroom"]), vec![]);
        assert!(rows(&all).contains(&("Livingroom (2)", "AD".into())));
        assert!(rows(&all).contains(&("Kodi", "D".into())));
        let all = lan(vec![], players(["Kodi", "VLC"]), vec![]);
        assert!(rows(&all).contains(&("Livingroom (2)", "A".into())));
        assert_eq!(all.len(), 15);
    }

    fn tv(all: &[Receiver]) -> &Receiver {
        all.iter().find(|r| r.name() == "Livingroom (2)").unwrap()
    }

    #[test]
    fn the_best_protocol_depends_on_the_job() {
        use Protocol::{AirPlay, Cast as GoogleCast, Dlna as Renderer, Miracast as Display};
        let mut all = lan(
            vec![cast("T", TV)],
            vec![dlna("T", TV)],
            vec![display("T", TV)],
        );
        // It wants a PIN (flags 0x644).
        assert_eq!(
            tv(&all).protocols(Kind::Screen, false),
            [GoogleCast, AirPlay, Display, Renderer]
        );
        assert_eq!(
            tv(&all).protocols(Kind::Screen, true),
            [AirPlay, GoogleCast, Display, Renderer]
        );
        assert_eq!(
            tv(&all).protocols(Kind::Video, true),
            [GoogleCast, Renderer, AirPlay, Display]
        );

        // A password is worse than a PIN.
        let tv = all.iter_mut().find(|r| r.is_at(TV)).unwrap();
        let service = tv.airplay.as_mut().unwrap().airplay.as_mut().unwrap();
        service.txt.flags = Some(0x80);
        assert_eq!(
            tv.protocols(Kind::Screen, false),
            [GoogleCast, Display, Renderer, AirPlay]
        );

        let mut speaker = cast("Speaker", "10.0.0.5");
        speaker.video = false;
        let mut radio = dlna("Radio", "10.0.0.5");
        radio.video = false;
        let all = merge(Found {
            cast: vec![speaker],
            dlna: vec![radio],
            ..Found::default()
        });
        assert_eq!(all[0].protocols(Kind::Screen, false), []);
        assert_eq!(all[0].protocols(Kind::Video, false), []);
        assert_eq!(all[0].protocols(Kind::Audio, false), [GoogleCast, Renderer]);
    }

    #[test]
    fn what_airplay_asks_for() {
        let need = |flags, paired| {
            let mut airplay = lan_devices().remove(0);
            airplay.airplay.as_mut().unwrap().txt = AirPlayTxt {
                features: Some(1 << 7),
                flags: Some(flags),
                ..AirPlayTxt::default()
            };
            let receiver = Receiver {
                airplay: Some(airplay),
                ..Receiver::default()
            };
            assert_eq!(receiver.needs(Protocol::Cast, paired), None);
            receiver.needs(Protocol::AirPlay, paired)
        };
        let (pin, password) = (0x200, 0x80);
        assert_eq!(need(0, false), None);
        assert_eq!(need(pin, false), Some(Need::Pin));
        assert_eq!(need(pin, true), None);
        // That may be a PIN, too.
        assert_eq!(need(password, false), Some(Need::Pin));
        assert_eq!(need(password, true), None);
        assert_eq!(need(pin | password, false), Some(Need::Pin));
    }

    #[test]
    fn an_id_finds_a_receiver_after_another_protocol_was_found() {
        let chosen = merge(Found {
            cast: vec![cast("T", TV)],
            ..Found::default()
        })[0]
            .ids();
        assert_eq!(chosen, ["cast:id of T"]);
        let after = lan(vec![cast("T", TV)], vec![dlna("T", TV)], vec![]);
        assert_eq!(
            tv(&after).ids(),
            ["airplay:Livingroom (2)", "cast:id of T", "dlna:uuid:T"]
        );
        let miracast = [display("T", TV), direct("T", "0a:00:00:00:00:01")];
        assert_eq!(miracast.map(|m| m.id()), ["T", "0a:00:00:00:00:01"]);
    }

    #[test]
    fn addresses_with_and_without_a_port() {
        let all = lan(vec![cast("T", TV)], vec![], vec![]);
        let tv = tv(&all);
        assert_eq!(tv.addrs()[0], TV.parse::<IpAddr>().unwrap());
        for own in [TV, "192.168.1.34:7000", "192.168.1.34:8009"] {
            assert!(tv.is_at(own), "{own}");
        }
        for other in ["192.168.1.35", "192.168.1.34:80", "192.168.1.35:7000", "TV"] {
            assert!(!tv.is_at(other), "{other}");
        }
    }

    #[test]
    fn each_protocol_has_its_own_port() {
        let all = lan(
            vec![cast("T", TV)],
            vec![dlna("T", TV)],
            vec![display("T", TV)],
        );
        use Protocol::*;
        let ports = [AirPlay, Cast, Dlna, Miracast].map(|p| tv(&all).addr(p));
        let expected = [7000, 8009, 9197, 7250].map(|port| format!("{TV}:{port}").parse().ok());
        assert_eq!(ports, expected);
        let direct = direct("T", "0a:00:00:00:00:01");
        let far = lan(vec![], vec![], vec![direct]);
        let far = far.iter().find(|r| r.name() == "T").unwrap();
        assert_eq!((far.addr(Miracast), far.addr(AirPlay)), (None, None));
    }

    #[test]
    fn lost_answers_do_not_remove_a_receiver() {
        let mut around = Around::default();
        around.round(Found {
            cast: vec![cast("T", TV)],
            dlna: vec![dlna("T", TV)],
            miracast: vec![display("T", TV)],
            ..Found::default()
        });
        for _ in 0..MAX_MISSED {
            assert_eq!(rows(&around.receivers()), [("T", "CDM".into())]);
            around.round(Found {
                miracast: vec![display("T", TV)],
                ..Found::default()
            });
        }
        // Google Cast answers less often.
        assert_eq!(rows(&around.receivers()), [("T", "CM".into())]);
        for _ in 0..CAST_MISSED {
            around.round(Found::default());
        }
        assert_eq!(rows(&around.receivers()), []);
    }

    /// Something on the network announces new services all the time. The list
    /// stays short enough to be put together at once, and what is really there
    /// stays in it, also when an answer is lost.
    #[test]
    fn a_flood_of_services_has_a_limit() {
        let mut around = Around::default();
        let airplay = lan_devices();
        around.round(Found {
            airplay: airplay.clone(),
            cast: vec![cast("TV", TV)],
            ..Found::default()
        });
        for round in 0..CAST_MISSED {
            let mut found = Found::default();
            for n in 0..1300u32 {
                let name = format!("{round}.{n}");
                let ip = std::net::Ipv4Addr::from(0x0a00_0000 + round * 2000 + n);
                let mut device = airplay[0].clone();
                let service = device.airplay.as_mut().unwrap();
                service.endpoint.instance.clone_from(&name);
                service.endpoint.addrs = vec![ip.into()];
                service.txt.deviceid = None;
                device.raop = None;
                found.airplay.push(device);
                found.cast.push(cast(&name, &ip.to_string()));
            }
            if round % 2 == 0 {
                found.cast.insert(700, cast("TV", TV));
                found.airplay.extend(airplay.clone());
            }
            around.round(found);
            let rows = around.receivers();
            assert!(rows.len() <= 2 * MAX_SERVICES);
            let there = |name| rows.iter().any(|r| r.is(name));
            assert!(there("Martin") && there("TV"), "{round}");
        }
    }

    /// The answers of a TV, a speaker that announces little, and a group on
    /// one of its speakers.
    #[test]
    fn cast_receivers_say_what_they_can() {
        use crate::net::dns::{Message, RData, Record, FLAG_QR};
        let n = |s: &str| Name::parse(s).unwrap();
        let mut found = Cache::new();
        for (id, ip, port, txt) in [
            (
                "BRAVIA-1",
                "10.0.0.5",
                8009,
                "id=1|cd=9F|rm=|ve=05|md=BRAVIA 4K|ic=/setup/icon.png|fn=Wohnküche|ca=4101|st=0|bs=FA|nf=1|rs=",
            ),
            ("Speaker-2", "10.0.0.6", 8009, "id=2|md=Mini|fn=Hall\n|ca=4"),
            ("Group-3", "10.0.0.6", 32_187, "id=3|md=Google Cast Group|fn=All|ca=36"),
            ("New-4", "10.0.0.7", 8009, "id=4|fn=New|ca=x"),
            // No device has neither a name nor an id.
            ("Odd-5", "10.0.0.8", 8009, "md=Odd"),
        ] {
            let instance = n(&format!("{id}.{CAST_SERVICE}"));
            let host = n(&format!("{id}.local"));
            let srv = RData::Srv {
                priority: 0,
                weight: 0,
                port,
                target: host.clone(),
            };
            let txt = txt.split('|').map(|t| t.as_bytes().to_vec()).collect();
            let ip: IpAddr = ip.parse().unwrap();
            let IpAddr::V4(a) = ip else { unreachable!() };
            let answer = Message {
                flags: FLAG_QR,
                answers: vec![
                    Record::new(n(CAST_SERVICE), 120, RData::Ptr(instance.clone())),
                    Record::new(instance.clone(), 120, srv),
                    Record::new(instance, 4500, RData::Txt(txt)),
                    Record::new(host, 120, RData::A(a)),
                ],
                ..Message::default()
            };
            found.insert(ip, &answer);
        }
        let all = casts(&found);
        let said: Vec<_> = all
            .iter()
            .map(|c| (&*c.id, &*c.name, c.model.as_deref(), c.video, c.group))
            .collect();
        let expected = [
            ("1", "Wohnküche", Some("BRAVIA 4K"), true, false),
            ("2", "Hall", Some("Mini"), false, false),
            ("3", "All", Some("Google Cast Group"), false, true),
            ("4", "New", None, true, false),
        ];
        assert_eq!(said, expected);

        // The group stays apart from the speaker, and has its own port.
        let rows = merge(Found {
            cast: all,
            ..Found::default()
        });
        assert_eq!(rows.len(), 4);
        let group = rows.iter().find(|r| r.name() == "All").unwrap();
        let addr = group.addr(Protocol::Cast).unwrap();
        assert_eq!(addr.to_string(), "10.0.0.6:32187");
        assert_eq!(group.protocols(Kind::Audio, false), [Protocol::Cast]);
        assert_eq!(group.protocols(Kind::Video, false), []);
    }

    #[test]
    fn selection_rules() {
        let devs = lan(vec![], vec![], vec![]);
        // Exact (case-insensitive) beats a part; unique parts work.
        assert_eq!(select(&devs, "MARTIN").unwrap().name(), "Martin");
        assert_eq!(select(&devs, "bal").unwrap().name(), "Balcony");
        assert_eq!(select(&devs, "armin’s").unwrap().model(), Some("Mac17,7"));
        assert_eq!(select(&devs, "airplay:Martin").unwrap().name(), "Martin");
        // RAOP names count too.
        assert_eq!(
            select(&devs, "Livingroom").unwrap().name(),
            "Livingroom (2)"
        );
        assert_eq!(
            select(&devs, "192.168.1.34").unwrap().name(),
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

    /// Looking for more than AirPlay does not change what a name stands for.
    #[test]
    fn a_name_still_finds_the_same_airplay_receiver() {
        let all = lan(
            vec![cast("Living TV", TV), cast("Martin", "10.0.0.5")],
            vec![dlna("Balcony lamp", "10.0.0.6"), dlna("Den", "10.0.0.7")],
            vec![display("den", "10.0.0.8")],
        );
        for (name, protocols) in [("livingroom", "AC"), ("Martin", "A"), ("balc", "A")] {
            let found = select(&all, name).unwrap();
            assert_eq!(rows(std::slice::from_ref(found))[0].1, protocols);
        }
        // But it finds the others as well, and so do their ids.
        assert_eq!(select(&all, "Living TV").unwrap().name(), "Livingroom (2)");
        assert_eq!(select(&all, "lamp").unwrap().name(), "Balcony lamp");
        let martin = select(&all, "cast:id of Martin").unwrap();
        assert!(martin.airplay.is_none());
        assert!(select(&all, "Den").is_err());
    }
}
