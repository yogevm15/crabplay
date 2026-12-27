//! Wi-Fi Direct: the way to receivers that are not on the network. How two
//! devices join is up to the system, and most systems only let a program do
//! it with their own interface, so this is what a session needs of it: a
//! [`DirectLink`].

use std::fmt;
use std::net::Ipv4Addr;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::error::{Error, Result};
use crate::util::stop::Stop;

/// A Miracast receiver that Wi-Fi Direct found: for
/// [`Discovery::set_direct`](crate::Discovery::set_direct).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectPeer {
    pub(crate) name: String,
    pub(crate) mac: [u8; 6],
}

impl DirectPeer {
    /// `mac` is its Wi-Fi Direct address, like `aa:bb:cc:dd:ee:ff`; `None` if
    /// that is not one. One without a name is called by it.
    pub fn new(name: &str, mac: &str) -> Option<DirectPeer> {
        let named = Some(name.trim()).filter(|name| !name.is_empty());
        Some(DirectPeer {
            name: named.unwrap_or(mac).to_owned(),
            mac: parse_mac(mac)?,
        })
    }
}

/// `aa:bb:cc:dd:ee:ff`, in any case.
pub(crate) fn parse_mac(s: &str) -> Option<[u8; 6]> {
    let bytes: Option<Vec<u8>> = s
        .split(':')
        .map(|part| u8::from_str_radix(part, 16).ok())
        .collect();
    bytes?.try_into().ok()
}

pub(crate) fn format_mac(mac: [u8; 6]) -> String {
    mac.map(|b| format!("{b:02x}")).join(":")
}

/// What two devices that joined by Wi-Fi Direct have in common.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirectGroup {
    /// The address of this one there.
    pub address: Ipv4Addr,
    /// The frequency of the channel, if known: the lower band is slow.
    pub mhz: Option<u32>,
}

/// Joins receivers by Wi-Fi Direct, for [`Options::direct`](crate::Options::direct).
pub trait DirectLink: Send + Sync {
    /// Joins the Miracast receiver with the Wi-Fi Direct address `mac`
    /// (`aa:bb:cc:dd:ee:ff`), to which this device has to announce itself as
    /// a sender that waits on TCP port `port`. Blocks until both are
    /// connected: somebody may have to allow it at the receiver. Gives up
    /// soon after `stopped` says so.
    fn open(&self, mac: &str, port: u16, stopped: &dyn Fn() -> bool) -> Result<DirectGroup>;

    /// Leaves the receiver. Comes once after every [`open`](Self::open), also
    /// after one that failed, and has to be done within two seconds.
    fn close(&self);
}

/// How long to wait for the end of the connection before: its goodbye may go
/// to a receiver that is gone.
const LEAVING: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(50);

/// The program's [`DirectLink`]. It serves one connection at a time: one that
/// was lost is over before the next one begins.
#[derive(Clone)]
pub(crate) struct Direct(Arc<Shared>);

struct Shared {
    link: Box<dyn DirectLink>,
    in_use: Mutex<bool>,
    freed: Condvar,
}

impl Shared {
    fn in_use(&self) -> MutexGuard<'_, bool> {
        self.in_use.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl fmt::Debug for Direct {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Direct").finish_non_exhaustive()
    }
}

/// A receiver that was joined; dropping this leaves it.
pub(crate) struct Joined(Arc<Shared>);

impl Direct {
    pub fn new(link: impl DirectLink + 'static) -> Direct {
        Direct(Arc::new(Shared {
            link: Box::new(link),
            in_use: Mutex::new(false),
            freed: Condvar::new(),
        }))
    }

    /// Joins the receiver `mac`, which is told to connect to `port`.
    pub fn join(&self, mac: [u8; 6], port: u16, stop: &Stop) -> Result<(DirectGroup, Joined)> {
        let until = Instant::now() + LEAVING;
        let mut in_use = self.0.in_use();
        while *in_use {
            if stop.requested() {
                return Err(Error::closed("stopped").with_code("stopped"));
            }
            if Instant::now() > until {
                return Err(Error::unsupported(
                    "Wi-Fi Direct connects one receiver at a time",
                ));
            }
            let waited = self.0.freed.wait_timeout(in_use, POLL);
            in_use = waited.unwrap_or_else(|e| e.into_inner()).0;
        }
        *in_use = true;
        drop(in_use);
        // Whatever happens now, it is closed.
        let joined = Joined(self.0.clone());
        let stopped = || stop.requested();
        let group = self.0.link.open(&format_mac(mac), port, &stopped)?;
        Ok((group, joined))
    }
}

impl Drop for Joined {
    fn drop(&mut self) {
        self.0.link.close();
        *self.0.in_use() = false;
        self.0.freed.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[test]
    fn addresses() {
        let peer = DirectPeer::new("TV", "AA:bb:0c:DD:ee:0F").unwrap();
        assert_eq!(peer.mac, [0xaa, 0xbb, 0x0c, 0xdd, 0xee, 0x0f]);
        assert_eq!(format_mac(peer.mac), "aa:bb:0c:dd:ee:0f");
        assert_eq!(
            DirectPeer::new(" ", "aa:bb:0c:dd:ee:0f")
                .unwrap()
                .name
                .len(),
            17
        );
        for wrong in [
            "",
            "aa:bb:cc:dd:ee",
            "aa:bb:cc:dd:ee:ff:00",
            "aa:bb:cc:dd:ee:fg",
        ] {
            assert_eq!(DirectPeer::new("TV", wrong), None);
        }
    }

    /// Counts the open links.
    struct Counter(Arc<AtomicU32>);

    impl DirectLink for Counter {
        fn open(&self, mac: &str, _: u16, _: &dyn Fn() -> bool) -> Result<DirectGroup> {
            assert_eq!(self.0.fetch_add(1, Ordering::SeqCst), 0);
            if mac == "00:00:00:00:00:00" {
                return Err(Error::timeout("nobody there"));
            }
            Ok(DirectGroup {
                address: Ipv4Addr::LOCALHOST,
                mhz: None,
            })
        }

        fn close(&self) {
            assert_eq!(self.0.fetch_sub(1, Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn one_link_after_the_other() {
        let open = Arc::new(AtomicU32::new(0));
        let direct = Direct::new(Counter(open.clone()));
        let stop = Stop::new();
        assert!(direct.join([0; 6], 7236, &stop).is_err());
        assert_eq!(open.load(Ordering::SeqCst), 0);

        // The next one waits for the end of the one before.
        let (_, first) = direct.join([1; 6], 7236, &stop).unwrap();
        let next = direct.clone();
        let next = std::thread::spawn(move || next.join([1; 6], 7236, &Stop::new()).map(drop));
        std::thread::sleep(Duration::from_millis(100));
        assert!(!next.is_finished());
        drop(first);
        next.join().unwrap().unwrap();
        assert_eq!(open.load(Ordering::SeqCst), 0);

        let _held = direct.join([1; 6], 7236, &stop).unwrap();
        stop.request();
        let e = direct.join([1; 6], 7236, &stop).err().unwrap();
        assert_eq!(e.code(), Some("stopped"));
    }
}
