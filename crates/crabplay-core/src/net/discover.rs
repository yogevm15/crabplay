//! Discovery for programs ([`DeviceInfo`]) and finding a receiver by name.

use std::net::IpAddr;
use std::time::Duration;

use super::device::{self, Device};
use super::iface;
use super::mdns::{self, BrowseOptions, Cache};
use super::receiver::{self, merge, Found, Kind, Miracast, Need, Receiver};
use super::ssdp::{Renderers, Search, SSDP};
use crate::airplay::credentials::Store;
use crate::error::{Error, Result};
use crate::storage::Memory;
use crate::types::Protocol;

/// Browses for `timeout`. Takes and leaves in `renderers` what is known of
/// those.
pub fn discover(timeout: Duration, renderers: &Renderers) -> Result<Found> {
    browse(timeout, renderers, |_| None)
}

/// How long to wait for the rest of a receiver of which some records are
/// there: long enough for the answers to the second query.
const GRACE: Duration = Duration::from_millis(1500);

/// Finds a receiver by name, by a part of it or by id (see
/// [`receiver::select`]). Stops early once one has exactly that name or id.
pub fn resolve(query: &str, timeout: Duration) -> Result<Receiver> {
    let found = browse(timeout, &Renderers::default(), |found| {
        // It may speak other protocols, too.
        merge(found).iter().any(|r| r.is(query)).then_some(GRACE)
    })?;
    receiver::select(&merge(found), query).cloned()
}

/// Finds a receiver again that may have a new address or name: by its
/// `protocol` side or, if that does not answer, by another.
pub fn find_again(known: &Receiver, protocol: Protocol, timeout: Duration) -> Result<Receiver> {
    let found = browse(timeout, &Renderers::default(), |found| {
        again(&merge(found), known, protocol).map(|(_, wait)| wait)
    })?;
    let found = merge(found);
    let mut sides = std::iter::once(protocol).chain(Protocol::ALL);
    match sides.find_map(|side| again(&found, known, side)) {
        Some((now, _)) => Ok(now.clone().or(known)),
        None => Err(
            Error::not_found(format!("{:?} does not answer on the network", known.name()))
                .with_code("no-receiver")
                .with_device(known.name()),
        ),
    }
}

/// The one of `receivers` that is `known` with `protocol`, and how much longer
/// to browse for the rest of it.
fn again<'a>(
    receivers: &'a [Receiver],
    known: &Receiver,
    protocol: Protocol,
) -> Option<(&'a Receiver, Duration)> {
    if let Some(r) = receivers.iter().find(|r| r.same_service(known, protocol)) {
        let partly = |d: &Device| protocol == Protocol::AirPlay && !d.is_complete();
        let wait = match r.airplay.as_ref().is_some_and(partly) {
            true => GRACE,
            false => Duration::ZERO,
        };
        return Some((r, wait));
    }
    // Renamed, or another program on the same computer.
    let known = known
        .airplay
        .as_ref()
        .filter(|_| protocol == Protocol::AirPlay)?;
    let same = |r: &&Receiver| r.airplay.as_ref().is_some_and(|d| d.same_receiver(known));
    receivers.iter().find(same).map(|r| (r, GRACE))
}

/// Browses for `timeout`, or for as much longer as `enough` says once it is
/// content with what is there.
fn browse(
    timeout: Duration,
    renderers: &Renderers,
    mut enough: impl FnMut(Found) -> Option<Duration>,
) -> Result<Found> {
    let opts = BrowseOptions {
        services: device::services(),
        interfaces: iface::browse_addrs(),
        timeout,
        target: BrowseOptions::MDNS,
    };
    let search = Search::start(&opts.interfaces, SSDP, renderers);
    let found = |cache: &Cache| Found {
        dlna: search.found(),
        ..found(cache)
    };
    mdns::browse(&opts, |cache| enough(found(cache))).map(|cache| found(&cache))
}

/// The services that answered by mDNS.
fn found(cache: &Cache) -> Found {
    Found {
        airplay: device::devices(cache),
        cast: receiver::casts(cache),
        miracast: Miracast::all(cache),
        ..Found::default()
    }
}

/// The AirPlay pairings, if there are any (discovery never creates the
/// store).
pub(crate) fn stored_pairings(storage: &crate::storage::Storage) -> Option<Store> {
    Store::load(storage)
        .map_err(|e| debug!("discover: {e}"))
        .ok()
        .flatten()
}

/// The key in the [`Memory`] for the protocol that the user chose.
pub(crate) const CHOSEN: &str = "protocol";

/// A discovered receiver as programs see it. The services that one TV
/// offers are one device.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct DeviceInfo {
    /// The name it advertises.
    pub name: String,
    /// Its addresses, IPv4 first.
    pub addresses: Vec<IpAddr>,
    /// Its reported model identifier.
    pub model: Option<String>,
    /// What [`Options::to_device`](crate::Options::to_device) connects to.
    pub(crate) receiver: Receiver,
    paired: Option<bool>,
    chosen: Option<Protocol>,
}

impl DeviceInfo {
    /// `store`, if given, says whether it is paired.
    pub(crate) fn new(receiver: Receiver, store: Option<&Store>, memory: &Memory) -> DeviceInfo {
        let airplay = receiver.airplay.as_ref();
        let paired = airplay
            .zip(store)
            .map(|(d, store)| store.find(&d.query()).is_some());
        let chosen = memory.get(&receiver.ids(), CHOSEN);
        DeviceInfo {
            name: receiver.name().to_owned(),
            addresses: receiver.addrs(),
            model: receiver.model().map(str::to_owned),
            paired,
            chosen: chosen.and_then(Protocol::from_name),
            receiver,
        }
    }

    /// What a program calls it by, and can save to find it again:
    /// [`is`](Self::is) says whether it does. No two devices have the same.
    pub fn id(&self) -> String {
        self.ids().swap_remove(0)
    }

    /// Every id it answers to, [`id`](Self::id) first: one for each of its
    /// protocols, then those that the apps saved before there were several.
    pub fn ids(&self) -> Vec<String> {
        let mut ids = self.receiver.ids();
        ids.extend(self.receiver.old_ids());
        ids
    }

    /// Whether `saved` is one of its [`ids`](Self::ids).
    pub fn is(&self, saved: &str) -> bool {
        self.ids().iter().any(|id| id == saved)
    }

    /// Whether `address`, as a user types it (`192.168.1.20` or
    /// `192.168.1.20:7000`), is where it can be reached.
    pub fn is_at(&self, address: &str) -> bool {
        self.receiver.is_at(address)
    }

    /// Whether it was found with `protocol`, also if nothing can be sent to
    /// it that way: many speakers have AirPlay, but do not mirror.
    pub fn has(&self, protocol: Protocol) -> bool {
        let r = &self.receiver;
        match protocol {
            // Not only `_raop._tcp`, the sound of old ones.
            Protocol::AirPlay => r.airplay.as_ref().is_some_and(|d| d.airplay.is_some()),
            Protocol::Cast => r.cast.is_some(),
            Protocol::Miracast => r.miracast.is_some(),
            Protocol::Dlna => r.dlna.is_some(),
        }
    }

    /// The protocols that `kind` can be sent with, the best first. Empty: it
    /// cannot do that.
    pub fn protocols(&self, kind: Kind) -> Vec<Protocol> {
        self.receiver.protocols(kind, self.paired == Some(true))
    }

    /// What it asks for before `kind` can be sent.
    pub fn needs(&self, kind: Kind) -> Option<Need> {
        let protocols = self.protocols(kind);
        let chosen = self.chosen.filter(|p| protocols.contains(p));
        let protocol = chosen.or(protocols.first().copied())?;
        self.receiver.needs(protocol, self.paired == Some(true))
    }

    /// The protocol the user [chose](crate::choose_protocol) for it.
    pub fn chosen(&self) -> Option<Protocol> {
        self.chosen
    }

    /// The same receiver as if it did not speak DLNA. That is no use for a
    /// video while a firewall keeps the receiver from this computer: it would
    /// have to fetch the picture here, as it does files. `None` if there is no
    /// other way, or the user [chose](Self::chosen) this one.
    pub fn without_dlna(&self) -> Option<DeviceInfo> {
        let mut other = self.clone();
        other.receiver.dlna = None;
        let is_chosen = self.chosen == Some(Protocol::Dlna) && self.has(Protocol::Dlna);
        (!is_chosen && !other.protocols(Kind::Video).is_empty()).then_some(other)
    }

    /// Whether the storage has an AirPlay pairing for it, if known.
    pub fn paired(&self) -> Option<bool> {
        self.paired
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::receiver::tests::{cast, display, dlna};

    /// Only a complete AirPlay record ends a browse at once.
    #[test]
    fn partial_answers_wait_for_the_rest() {
        use crate::net::dns::{Message, Name, RData, Record, FLAG_QR};
        let n = |s: &str| Name::parse(s).unwrap();
        let host = n("tv.local");
        let answer = |service: &str, instance: &str, txt: Option<&str>| {
            let srv = RData::Srv {
                priority: 0,
                weight: 0,
                port: 7000,
                target: host.clone(),
            };
            let mut answers = vec![
                Record::new(n(service), 10, RData::Ptr(n(instance))),
                Record::new(n(instance), 10, srv),
            ];
            answers.extend(
                txt.map(|t| Record::new(n(instance), 10, RData::Txt(vec![t.as_bytes().to_vec()]))),
            );
            Message {
                flags: FLAG_QR,
                answers,
                ..Message::default()
            }
        };
        let raop = "AABBCC000001@TV._raop._tcp.local";
        let airplay = "TV._airplay._tcp.local";
        let answers = [
            answer(device::RAOP_SERVICE, raop, Some("ft=0x1")),
            answer(device::AIRPLAY_SERVICE, airplay, None),
            answer(device::AIRPLAY_SERVICE, airplay, Some("features=0x1")),
        ];
        let tv = |answers: &[Message]| {
            let mut cache = Cache::new();
            for answer in answers {
                cache.insert("192.168.1.9".parse().unwrap(), answer);
            }
            merge(found(&cache))
        };
        let known = &tv(&answers)[0];
        let wait = |n| again(&tv(&answers[..n]), known, Protocol::AirPlay).map(|(_, wait)| wait);
        let expected = [None, Some(GRACE), Some(GRACE), Some(Duration::ZERO)];
        assert_eq!([0, 1, 2, 3].map(wait), expected);
    }

    /// Every protocol finds its own side again, wherever it is by now.
    #[test]
    fn a_moved_receiver_is_found_again() {
        let network = |ip: &str| {
            let mut airplay = device::tests::lan_devices().remove(0);
            let service = airplay.airplay.as_mut().unwrap();
            service.endpoint.addrs = vec![ip.parse().unwrap()];
            airplay.raop = None;
            Found {
                airplay: vec![airplay],
                cast: vec![cast("TV", ip), cast("Other", "10.0.0.9")],
                dlna: vec![dlna("TV", ip)],
                miracast: vec![display("TV", ip)],
            }
        };
        let tv = |found| {
            let rows = merge(found);
            rows.into_iter().find(|r| r.airplay.is_some()).unwrap()
        };
        let known = tv(network("10.0.0.5"));
        let moved = merge(network("10.0.0.6"));
        for protocol in [
            Protocol::AirPlay,
            Protocol::Cast,
            Protocol::Dlna,
            Protocol::Miracast,
        ] {
            let (now, wait) = again(&moved, &known, protocol).unwrap();
            assert_eq!((now, wait), (&tv(network("10.0.0.6")), Duration::ZERO));
            assert_eq!(again(&merge(Found::default()), &known, protocol), None);
        }

        // What does not answer this time is not forgotten.
        let only_cast = merge(Found {
            cast: network("10.0.0.6").cast,
            ..Found::default()
        });
        let (now, _) = again(&only_cast, &known, Protocol::Cast).unwrap();
        let now = now.clone().or(&known);
        let ip = |protocol| now.addr(protocol).unwrap().ip().to_string();
        assert_eq!(ip(Protocol::Cast), "10.0.0.6");
        assert_eq!(ip(Protocol::AirPlay), "10.0.0.5");
        assert_eq!(again(&only_cast, &known, Protocol::AirPlay), None);
    }

    fn lan_infos() -> Vec<DeviceInfo> {
        let found = Found {
            airplay: device::tests::lan_devices(),
            ..Found::default()
        };
        let info = |r| DeviceInfo::new(r, None, &Memory::default());
        merge(found).into_iter().map(info).collect()
    }

    #[test]
    fn lan_capture_info() {
        let infos = lan_infos();
        assert_eq!(infos.len(), 13);
        let tv = infos.iter().find(|d| d.name == "Livingroom (2)").unwrap();
        assert_eq!(tv.model.as_deref(), Some("AppleTV6,2"));
        assert_eq!(tv.addresses[0].to_string(), "192.168.1.34");
        assert_eq!(tv.id(), "airplay:Livingroom (2)");
        assert_eq!(tv.protocols(Kind::Video), [Protocol::AirPlay]);
        assert_eq!(tv.needs(Kind::Video), Some(Need::Pin));
        assert_eq!((tv.paired(), tv.chosen()), (None, None));
        assert!(tv.is_at("192.168.1.34:7000") && !tv.is_at("192.168.1.35"));
        // A speaker.
        let sonos = infos.iter().find(|d| d.name == "Kitchen").unwrap();
        assert!(sonos.has(Protocol::AirPlay) && !sonos.has(Protocol::Cast));
        assert_eq!(sonos.protocols(Kind::Audio), []);
        assert_eq!(sonos.needs(Kind::Audio), None);
    }

    #[test]
    fn another_way_than_dlna() {
        let tv = Receiver {
            cast: Some(cast("TV", "10.0.0.5")),
            dlna: Some(dlna("TV", "10.0.0.5")),
            ..Receiver::default()
        };
        let mut info = DeviceInfo::new(tv.clone(), None, &Memory::default());
        let other = info.without_dlna().unwrap();
        assert_eq!(other.protocols(Kind::Video), [Protocol::Cast]);
        info.chosen = Some(Protocol::Cast);
        assert!(info.without_dlna().is_some());
        info.chosen = Some(Protocol::Dlna);
        assert!(info.without_dlna().is_none());
        // Whatever was chosen once, it does not speak DLNA now.
        assert!(other.without_dlna().is_some());

        let renderer = Receiver { cast: None, ..tv };
        let info = DeviceInfo::new(renderer, None, &Memory::default());
        assert!(info.without_dlna().is_none());
    }

    /// What the apps saved for the receiver used last before it had an id
    /// for each protocol.
    #[test]
    fn receivers_saved_by_older_versions_are_found_again() {
        let infos = lan_infos();
        for (i, d) in infos.iter().enumerate() {
            let service = d.receiver.airplay.as_ref().unwrap();
            let service = service.airplay.as_ref().unwrap();
            let gnome = d.name.clone();
            let android = service.endpoint.instance.clone();
            let windows = service.txt.deviceid.clone().unwrap();
            for saved in [gnome, android, windows, d.id()] {
                let found = infos.iter().position(|other| other.is(&saved));
                assert_eq!(found, Some(i), "{saved}");
            }
        }
    }
}
