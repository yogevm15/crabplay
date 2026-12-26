//! Discovery for programs ([`DeviceInfo`]) and finding a receiver by name.

use std::net::IpAddr;
use std::time::Duration;

use super::device::{self, Device};
use super::iface;
use super::mdns::{self, BrowseOptions, Cache};
use crate::airplay::credentials::Store;
use crate::airplay::txt::format_features;
use crate::error::{Error, Result};
use crate::util::hex;

/// Browses for `timeout` and returns the merged devices.
pub fn discover(timeout: Duration) -> Result<Vec<Device>> {
    let cache = browse(timeout, |_| None)?;
    Ok(device::devices(&cache))
}

/// Finds a receiver by name, or a part of it (see [`device::select`]).
/// Stops early once one has exactly that name.
pub fn resolve(query: &str, timeout: Duration) -> Result<Device> {
    let q = query.to_lowercase();
    let exact = |d: &Device| d.names().iter().any(|n| n.to_lowercase() == q);
    let cache = browse(timeout, |cache| enough(cache, exact))?;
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

/// A discovered receiver as programs see it: its name, addresses, and
/// the services it offers.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct DeviceInfo {
    /// The name it advertises.
    pub name: String,
    /// Its addresses, IPv4 first.
    pub addresses: Vec<IpAddr>,
    /// Its reported model identifier.
    pub model: Option<String>,
    /// The `_airplay._tcp` service.
    pub airplay: Option<AirPlayService>,
    /// The `_raop._tcp` service (AirPlay audio; older receivers).
    pub raop: Option<AirPlayService>,
    /// What [`Options::to_device`](crate::Options::to_device) connects to.
    pub(crate) device: Device,
}

/// Where a service is reached.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Endpoint {
    /// The mDNS instance name.
    pub instance: String,
    /// The mDNS host name.
    pub host: String,
    /// The service port.
    pub port: u16,
    /// The IP address it is reached at (with [`port`](Self::port)).
    pub address: String,
}

/// An AirPlay (or RAOP) service and what its TXT record says.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct AirPlayService {
    /// Where it is reached.
    pub endpoint: Endpoint,
    /// The model, from the TXT record.
    pub model: Option<String>,
    /// The AirPlay source version.
    pub srcvers: Option<String>,
    /// The OS version.
    pub osvers: Option<String>,
    /// The device id (a MAC address).
    pub deviceid: Option<String>,
    /// The feature bits, as advertised (`0xLOW,0xHIGH`).
    pub features: Option<String>,
    /// The status flags, as advertised (hex).
    pub flags: Option<String>,
    /// The receiver's public key (hex).
    pub pk: Option<String>,
    /// Supports screen mirroring (video).
    pub mirroring: bool,
    /// Needs a password (not supported).
    pub password: bool,
    /// Shows a PIN to pair.
    pub pin: bool,
    /// Whether the storage has a pairing for it (when known).
    pub paired: Option<bool>,
}

impl DeviceInfo {
    /// From a merged device; `store`, if given, marks paired receivers.
    pub(crate) fn new(d: &Device, store: Option<&Store>) -> DeviceInfo {
        let airplay = |ap: &Option<device::AirPlayEndpoint>| {
            ap.as_ref().map(|ap| {
                let t = &ap.txt;
                AirPlayService {
                    endpoint: Endpoint::new(&ap.endpoint),
                    model: t.model.clone(),
                    srcvers: t.srcvers.clone(),
                    osvers: t.osvers.clone(),
                    deviceid: t.deviceid.clone(),
                    features: t.features.map(format_features),
                    flags: t.flags.map(|f| format!("{f:#x}")),
                    pk: t.pk.as_deref().map(hex::encode),
                    mirroring: t.supports_mirroring(),
                    password: t.password_required(),
                    pin: t.pin_required(),
                    paired: store.map(|s| s.find(&d.query()).is_some()),
                }
            })
        };
        DeviceInfo {
            name: d.name.clone(),
            addresses: d.addrs(),
            model: d.model().map(str::to_owned),
            airplay: airplay(&d.airplay),
            raop: airplay(&d.raop),
            device: d.clone(),
        }
    }

    /// Whether it mirrors (takes video).
    pub fn plays_video(&self) -> bool {
        self.airplay.as_ref().is_some_and(|a| a.mirroring)
    }

    /// Whether the storage has a pairing for it, if known.
    pub fn paired(&self) -> Option<bool> {
        self.airplay
            .as_ref()
            .or(self.raop.as_ref())
            .and_then(|a| a.paired)
    }
}

impl Endpoint {
    fn new(ep: &device::Endpoint) -> Endpoint {
        Endpoint {
            instance: ep.instance.clone(),
            host: ep.host.clone(),
            port: ep.port,
            address: ep.addr().to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn lan_capture_info() {
        let devices = crate::net::device::tests::lan_devices();
        let infos: Vec<DeviceInfo> = devices.iter().map(|d| DeviceInfo::new(d, None)).collect();
        assert_eq!(infos.len(), 13);
        let tv = infos.iter().find(|d| d.name == "Livingroom (2)").unwrap();
        assert_eq!(tv.model.as_deref(), Some("AppleTV6,2"));
        assert_eq!(tv.addresses[0].to_string(), "192.168.1.34");
        assert!(tv.plays_video());
        assert_eq!(tv.paired(), None);
        let ap = tv.airplay.as_ref().unwrap();
        assert_eq!(ap.endpoint.port, 7000);
        assert_eq!(ap.deviceid.as_deref(), Some("AA:BB:CC:00:00:0A"));
        assert_eq!(ap.features.as_deref(), Some("0x4A7FDFD5,0x3C177FDE"));
        assert_eq!(ap.flags.as_deref(), Some("0x644"));
        assert_eq!(ap.pk.as_ref().map(String::len), Some(64));
        assert!(tv
            .raop
            .as_ref()
            .unwrap()
            .endpoint
            .instance
            .ends_with("@Livingroom"));
    }
}
