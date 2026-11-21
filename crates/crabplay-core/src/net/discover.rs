//! Discovery for programs ([`DeviceInfo`]) and finding a receiver by name.

use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use super::device::{self, Device};
use super::iface;
use super::mdns::{self, BrowseOptions, Cache};
use crate::airplay::credentials::Store;
use crate::airplay::discovery::format_features;
use crate::error::Result;
use crate::util::hex;

/// Browses for `timeout` and returns the merged devices.
pub fn discover(timeout: Duration, interfaces: &[Ipv4Addr]) -> Result<Vec<Device>> {
    let cache = browse(timeout, interfaces, |_| false)?;
    Ok(device::devices(&cache))
}

/// Resolves a receiver by name. An address is returned without browsing
/// as a bare device-less hint (`Ok(None)`); otherwise browses until a
/// device with exactly that name shows up (or the timeout passes), then
/// applies [`device::select`].
pub fn resolve(query: &str, timeout: Duration, interfaces: &[Ipv4Addr]) -> Result<Option<Device>> {
    if query.parse::<IpAddr>().is_ok() {
        return Ok(None);
    }
    let q = query.to_lowercase();
    let cache = browse(timeout, interfaces, |cache| {
        device::devices(cache)
            .iter()
            .any(|d| d.names().iter().any(|n| n.to_lowercase() == q))
    })?;
    let devices = device::devices(&cache);
    device::select(&devices, query).cloned().map(Some)
}

fn browse(
    timeout: Duration,
    interfaces: &[Ipv4Addr],
    done: impl FnMut(&Cache) -> bool,
) -> Result<Cache> {
    let opts = BrowseOptions {
        services: device::services(),
        interfaces: iface::browse_addrs(interfaces),
        timeout,
        target: BrowseOptions::MDNS,
    };
    mdns::browse(&opts, done)
}

/// The AirPlay pairings, if there are any (discovery never creates the
/// store).
pub(crate) fn stored_pairings(storage: &crate::storage::Storage) -> Option<Store> {
    Store::load(storage)
        .map_err(|e| debug!("discover: {e}"))
        .ok()
        .flatten()
}

/// Whether `store` has a pairing for `d` (by key, device id or name).
fn is_paired(d: &Device, store: &Store) -> bool {
    let txt = d.airplay.as_ref().or(d.raop.as_ref()).map(|a| &a.txt);
    let q = crate::airplay::credentials::Query {
        public_key: txt.and_then(|t| t.pk.as_deref()),
        device_id: txt.and_then(|t| t.deviceid.as_deref()),
        names: d.names(),
        addr: None,
    };
    store.find(&q).is_some()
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
    /// Its model (`AppleTV6,2`, `OLED55C1PVA`), if it says.
    pub model: Option<String>,
    /// The `_airplay._tcp` service.
    pub airplay: Option<AirPlayService>,
    /// The `_raop._tcp` service (AirPlay audio; older receivers).
    pub raop: Option<AirPlayService>,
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
                    paired: store.map(|s| is_paired(d, s)),
                }
            })
        };
        DeviceInfo {
            name: d.name.clone(),
            addresses: d.addrs(),
            model: d.model().map(str::to_owned),
            airplay: airplay(&d.airplay),
            raop: airplay(&d.raop),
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
