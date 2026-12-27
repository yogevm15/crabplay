//! Discovery for programs ([`DeviceInfo`]) and finding a receiver by name.

use std::net::IpAddr;
use std::time::Duration;

use super::device::{self, Device};
use super::iface;
use super::mdns::{self, BrowseOptions, Cache};
use super::receiver::{Found, Kind, Need, Receiver};
use crate::airplay::credentials::Store;
use crate::error::{Error, Result};
use crate::storage::Memory;
use crate::types::Protocol;

/// Browses for `timeout`.
pub fn discover(timeout: Duration) -> Result<Found> {
    let cache = browse(timeout, |_| None)?;
    Ok(Found {
        airplay: device::devices(&cache),
        ..Found::default()
    })
}

/// Finds a receiver by name, or a part of it (see [`device::select`]).
/// Stops early once one has exactly that name.
pub fn resolve(query: &str, timeout: Duration) -> Result<Device> {
    let cache = browse(timeout, |cache| enough(cache, |d| d.is(query)))?;
    device::select(&device::devices(&cache), query).cloned()
}

/// Finds a receiver again that may have a new address or name.
pub fn find_again(known: &Device, timeout: Duration) -> Result<Device> {
    let cache = browse(timeout, |cache| {
        enough(cache, |d| d.same_service(known)).or_else(|| {
            // Renamed, or another program on the same computer.
            enough(cache, |d| d.same_receiver(known)).map(|_| GRACE)
        })
    })?;
    let found = device::devices(&cache);
    found
        .iter()
        .find(|d| d.same_service(known))
        .or_else(|| found.iter().find(|d| d.same_receiver(known)))
        .cloned()
        .ok_or_else(|| {
            Error::not_found(format!("{:?} does not answer on the network", known.name))
                .with_code("no-receiver")
                .with_device(&known.name)
        })
}

/// How long to wait for the rest of a receiver of which some records are
/// there: long enough for the answers to the second query.
const GRACE: Duration = Duration::from_millis(1500);

/// How much longer to browse for the receiver `wanted` accepts.
fn enough(cache: &Cache, wanted: impl Fn(&Device) -> bool) -> Option<Duration> {
    let found: Vec<Device> = device::devices(cache).into_iter().filter(wanted).collect();
    if found.is_empty() {
        return None;
    }
    Some(if found.iter().any(Device::is_complete) {
        Duration::ZERO
    } else {
        GRACE
    })
}

fn browse(timeout: Duration, remaining: impl FnMut(&Cache) -> Option<Duration>) -> Result<Cache> {
    let opts = BrowseOptions {
        services: device::services(),
        interfaces: iface::browse_addrs(),
        timeout,
        target: BrowseOptions::MDNS,
    };
    mdns::browse(&opts, remaining)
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

    /// Whether the storage has an AirPlay pairing for it, if known.
    pub fn paired(&self) -> Option<bool> {
        self.paired
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::receiver::merge;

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
        let from = "192.168.1.9".parse().unwrap();
        let mut cache = Cache::new();
        let is_tv = |d: &Device| d.names().contains(&"TV");
        assert_eq!(enough(&cache, is_tv), None);
        let raop = "AABBCC000001@TV._raop._tcp.local";
        cache.insert(from, &answer(device::RAOP_SERVICE, raop, Some("ft=0x1")));
        assert_eq!(enough(&cache, is_tv), Some(GRACE));
        let airplay = "TV._airplay._tcp.local";
        cache.insert(from, &answer(device::AIRPLAY_SERVICE, airplay, None));
        assert_eq!(enough(&cache, is_tv), Some(GRACE));
        cache.insert(
            from,
            &answer(device::AIRPLAY_SERVICE, airplay, Some("features=0x1")),
        );
        assert_eq!(enough(&cache, is_tv), Some(Duration::ZERO));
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
