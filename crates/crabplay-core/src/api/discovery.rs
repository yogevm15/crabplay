//! Discovery: one browse, or a background browser for a receiver menu.

use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use super::Options;
use crate::error::{Error, Result};
use crate::net::direct::DirectPeer;
use crate::net::discover::{self, DeviceInfo, CHOSEN};
use crate::net::receiver::{merge, Around, Found, Receiver};
use crate::net::ssdp::Renderers;
use crate::storage::{Memory, Storage};
use crate::types::Protocol;

/// The receivers on the local network, by name, after browsing for
/// `timeout`. What is known about them comes from the default storage.
pub fn discover(timeout: Duration) -> Result<Vec<DeviceInfo>> {
    discover_with(&Options::new(), timeout)
}

/// [`discover`] with the storage of `options`.
pub fn discover_with(options: &Options, timeout: Duration) -> Result<Vec<DeviceInfo>> {
    let found = discover::discover(timeout, &Renderers::default())?;
    Ok(infos(merge(found), &options.ctx().storage))
}

fn infos(receivers: Vec<Receiver>, storage: &Storage) -> Vec<DeviceInfo> {
    let store = discover::stored_pairings(storage);
    let memory = Memory::load(storage);
    receivers
        .into_iter()
        .map(|r| DeviceInfo::new(r, store.as_ref(), &memory))
        .collect()
}

/// One of [`infos`].
pub(super) fn info(receiver: Receiver, storage: &Storage) -> DeviceInfo {
    infos(vec![receiver], storage).swap_remove(0)
}

/// Always uses `protocol` for `device`, or again what suits best (`None`).
/// The choice is kept in the storage of `options`, for all programs that
/// share it. [`Device::chosen`](DeviceInfo::chosen) says it from the next
/// discovery on.
pub fn choose_protocol(
    device: &DeviceInfo,
    protocol: Option<Protocol>,
    options: &Options,
) -> Result<()> {
    let ids = device.receiver.ids();
    let name = protocol.map(Protocol::as_str);
    Memory::set(&options.ctx().storage, &ids, CHOSEN, name)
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

struct Shared {
    /// What is known about the devices.
    storage: Storage,
    /// What the devices come from. Locked before `state`, and for longer: many
    /// services take a moment to be put together.
    around: Mutex<Around>,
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

    /// Lists the devices anew after `change`, if that returns true.
    fn update(&self, change: impl FnOnce(&mut Around) -> bool) {
        let mut around = self.around.lock().unwrap_or_else(|e| e.into_inner());
        if change(&mut around) {
            let devices = infos(around.receivers(), &self.storage);
            self.lock().devices = devices;
        }
    }

    /// Browses until stopped.
    fn run(&self, pause: Duration, browse: impl Fn() -> Result<Found>) {
        loop {
            let paused = |s: &mut State| s.mode == Mode::Paused;
            let state = self.changed.wait_while(self.lock(), paused);
            if state.unwrap_or_else(|e| e.into_inner()).mode == Mode::Stopped {
                return;
            }
            match browse() {
                Ok(found) => self.update(|around| {
                    around.round(found);
                    true
                }),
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
        let renderers = Renderers::default();
        Discovery::spawn(options.ctx().storage, PAUSE, move || {
            discover::discover(ROUND, &renderers)
        })
    }

    fn spawn(
        storage: Storage,
        pause: Duration,
        browse: impl Fn() -> Result<Found> + Send + 'static,
    ) -> Result<Discovery> {
        let shared = Arc::new(Shared {
            storage,
            around: Mutex::default(),
            state: Mutex::default(),
            changed: Condvar::new(),
        });
        let s = shared.clone();
        std::thread::Builder::new()
            .name("crabplay-discovery".into())
            .spawn(move || s.run(pause, browse))
            .map_err(|e| Error::io("spawn the discovery thread", e))?;
        Ok(Discovery { shared })
    }

    /// The devices on the network, by name. A device stays through a few
    /// lost answers and goes away about 20 seconds after its last one, Google
    /// Cast receivers after two minutes.
    pub fn devices(&self) -> Vec<DeviceInfo> {
        self.shared.lock().devices.clone()
    }

    /// Adds the Miracast receivers that Wi-Fi Direct finds, instead of those
    /// given before, at once and also while paused. The program looks for
    /// them by itself, and brings a [`DirectLink`](crate::DirectLink) to
    /// reach them.
    pub fn set_direct(&self, peers: Vec<DirectPeer>) {
        self.shared.update(|around| around.set_direct(peers));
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
    use crate::net::receiver::{Kind, Need};
    use std::sync::mpsc;

    /// Rounds are handed to the browser one by one, so the test decides
    /// when they happen.
    #[test]
    fn pauses_between_rounds_and_keeps_the_devices() {
        let (asked_tx, asked) = mpsc::channel();
        let (answer, answers) = mpsc::channel::<Result<Found>>();
        let d = Discovery::spawn(Storage::memory(), Duration::ZERO, move || {
            let _ = asked_tx.send(());
            answers
                .recv()
                .unwrap_or_else(|_| Err(Error::closed("test over")))
        })
        .unwrap();
        let wait = Duration::from_secs(20);
        let devices = crate::net::device::tests::lan_devices();
        let found = || Found {
            airplay: devices.clone(),
            ..Found::default()
        };

        asked.recv_timeout(wait).unwrap();
        answer.send(Ok(found())).unwrap();
        asked.recv_timeout(wait).unwrap();
        assert_eq!(d.devices().len(), devices.len());

        // The round under way still ends, no other one starts.
        d.pause();
        answer.send(Ok(Found::default())).unwrap();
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

        // Wi-Fi Direct has rounds of its own.
        d.pause();
        let peer = DirectPeer::new("Beamer", "02:00:00:00:00:01").unwrap();
        d.set_direct(vec![peer]);
        let found = d.devices();
        assert_eq!(found.len(), devices.len() + 1);
        let beamer = found.iter().find(|d| d.name == "Beamer").unwrap();
        assert_eq!(beamer.id(), "miracast:02:00:00:00:00:01");
        assert_eq!(beamer.needs(Kind::Screen), Some(Need::WifiDirect));
        d.set_direct(Vec::new());
        assert_eq!(d.devices().len(), devices.len());

        // Dropping ends the thread, which drops its channel end.
        drop(d);
        drop(answer);
        assert_eq!(
            asked.recv_timeout(wait),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }

    #[test]
    fn the_chosen_protocol_is_remembered() {
        let found = || {
            merge(Found {
                airplay: crate::net::device::tests::lan_devices(),
                ..Found::default()
            })
        };
        let storage = Storage::memory();
        let options = Options::new().storage(storage.clone());
        let chosen = |i: usize| infos(found(), &storage)[i].chosen();
        assert_eq!(chosen(3), None);
        let device = &infos(found(), &storage)[3];
        choose_protocol(device, Some(Protocol::AirPlay), &options).unwrap();
        assert_eq!((chosen(3), chosen(4)), (Some(Protocol::AirPlay), None));
        choose_protocol(device, None, &options).unwrap();
        assert_eq!(chosen(3), None);
    }
}
