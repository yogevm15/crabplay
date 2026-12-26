//! Discovery: one browse, or a background browser for a receiver menu.

use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use super::Options;
use crate::error::{Error, Result};
use crate::net::device::{Device, Known};
use crate::net::discover::{self, DeviceInfo};
use crate::storage::Storage;

/// The receivers on the local network, after browsing for `timeout`
/// (the AirPlay and RAOP records of one TV are one
/// [`Device`](DeviceInfo)). `paired` comes from the default storage.
pub fn discover(timeout: Duration) -> Result<Vec<DeviceInfo>> {
    discover_with(&Options::new(), timeout)
}

/// [`discover`] with the storage of `options` for `paired`.
pub fn discover_with(options: &Options, timeout: Duration) -> Result<Vec<DeviceInfo>> {
    let devices = discover::discover(timeout)?;
    Ok(infos(&devices, &options.ctx().storage))
}

fn infos(devices: &[Device], storage: &Storage) -> Vec<DeviceInfo> {
    let store = discover::stored_pairings(storage);
    devices
        .iter()
        .map(|d| DeviceInfo::new(d, store.as_ref()))
        .collect()
}

/// How long one browse round of [`Discovery`] lasts, and the pause after it.
const ROUND: Duration = Duration::from_secs(3);
const PAUSE: Duration = Duration::from_millis(500);

/// Discovery in the background, for a program's receiver menu:
/// [`devices`](Discovery::devices) is what is there now. Stops when
/// dropped.
pub struct Discovery {
    shared: Arc<Shared>,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    /// Signalled when `mode` changes.
    changed: Condvar,
}

#[derive(Default)]
struct State {
    devices: Vec<DeviceInfo>,
    mode: Mode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Mode {
    #[default]
    Running,
    Paused,
    Stopped,
}

impl std::fmt::Debug for Discovery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Discovery").finish_non_exhaustive()
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set_mode(&self, mode: Mode) {
        self.lock().mode = mode;
        self.changed.notify_all();
    }

    /// Browses until stopped.
    fn run(&self, storage: &Storage, pause: Duration, browse: impl Fn() -> Result<Vec<Device>>) {
        let mut known = Known::default();
        loop {
            let paused = |s: &mut State| s.mode == Mode::Paused;
            let state = self.changed.wait_while(self.lock(), paused);
            if state.unwrap_or_else(|e| e.into_inner()).mode == Mode::Stopped {
                return;
            }
            match browse() {
                Ok(found) => {
                    known.round(found);
                    let devices = infos(&known.devices(), storage);
                    self.lock().devices = devices;
                }
                // Nothing was heard because nothing was asked: not a round.
                Err(e) => debug!("discovery: {e}"),
            }
            let running = |s: &mut State| s.mode == Mode::Running;
            drop(self.changed.wait_timeout_while(self.lock(), pause, running));
        }
    }
}

impl Discovery {
    /// Starts browsing (repeatedly, so devices that come later appear and
    /// those that are gone disappear).
    pub fn start(options: &Options) -> Result<Discovery> {
        Discovery::spawn(options.ctx().storage, PAUSE, || discover::discover(ROUND))
    }

    fn spawn(
        storage: Storage,
        pause: Duration,
        browse: impl Fn() -> Result<Vec<Device>> + Send + 'static,
    ) -> Result<Discovery> {
        let shared = Arc::new(Shared::default());
        let s = shared.clone();
        std::thread::Builder::new()
            .name("crabplay-discovery".into())
            .spawn(move || s.run(&storage, pause, browse))
            .map_err(|e| Error::io("spawn the discovery thread", e))?;
        Ok(Discovery { shared })
    }

    /// The devices on the network, by name. A device stays through a few
    /// lost answers and goes away about 20 seconds after its last one.
    pub fn devices(&self) -> Vec<DeviceInfo> {
        self.shared.lock().devices.clone()
    }

    /// Stops browsing, e.g. while a session streams over the same Wi-Fi.
    /// [`devices`](Discovery::devices) stays as it is.
    pub fn pause(&self) {
        self.shared.set_mode(Mode::Paused);
    }

    /// Browses again after [`pause`](Discovery::pause).
    pub fn resume(&self) {
        self.shared.set_mode(Mode::Running);
    }
}

impl Drop for Discovery {
    fn drop(&mut self) {
        // The thread ends after its browse round; do not wait for it.
        self.shared.set_mode(Mode::Stopped);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    /// Rounds are handed to the browser one by one, so the test decides
    /// when they happen.
    #[test]
    fn pauses_between_rounds_and_keeps_the_devices() {
        let (asked_tx, asked) = mpsc::channel();
        let (answer, answers) = mpsc::channel::<Result<Vec<Device>>>();
        let d = Discovery::spawn(Storage::memory(), Duration::ZERO, move || {
            let _ = asked_tx.send(());
            answers
                .recv()
                .unwrap_or_else(|_| Err(Error::closed("test over")))
        })
        .unwrap();
        let wait = Duration::from_secs(20);
        let devices = crate::net::device::tests::lan_devices();

        asked.recv_timeout(wait).unwrap();
        answer.send(Ok(devices.clone())).unwrap();
        asked.recv_timeout(wait).unwrap();
        assert_eq!(d.devices().len(), devices.len());

        // The round under way still ends, no other one starts.
        d.pause();
        answer.send(Ok(Vec::new())).unwrap();
        assert!(asked.recv_timeout(Duration::from_millis(50)).is_err());
        assert_eq!(d.devices().len(), devices.len());

        d.resume();
        asked.recv_timeout(wait).unwrap();
        // Failed rounds do not count as missed ones.
        for _ in 0..20 {
            answer.send(Err(Error::not_found("no network"))).unwrap();
            asked.recv_timeout(wait).unwrap();
        }
        assert_eq!(d.devices().len(), devices.len());

        // Dropping ends the thread, which drops its channel end.
        drop(d);
        drop(answer);
        assert_eq!(
            asked.recv_timeout(wait),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }
}
