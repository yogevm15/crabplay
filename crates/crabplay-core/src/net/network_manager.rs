//! Wi-Fi Direct on Linux, through NetworkManager.
//!
//! NetworkManager has a device of its own for it (since 1.16, with
//! wpa_supplicant), next to that of the Wi-Fi card, if the card can do it. It
//! only announces us as a Miracast sender while it connects, so a receiver
//! that answers nobody but senders is not found.
//!
//! Source: the D-Bus reference of NetworkManager,
//! <https://networkmanager.dev/docs/api/latest/spec.html>.

use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tokio::task::JoinHandle;
use zbus::connection::Builder;
use zbus::export::serde::{de::DeserializeOwned, Serialize};
use zbus::{Connection, DynamicType, OwnedObjectPath, OwnedVariant, Type, Variant};

use crate::error::{Error, Result};
use crate::net::direct::{format_mac, DirectGroup, DirectLink, DirectPeer};
use crate::util::runtime::runtime;

const SERVICE: &str = "org.freedesktop.NetworkManager";
const ROOT: &str = "/org/freedesktop/NetworkManager";

/// Its interfaces.
const MANAGER: &str = SERVICE;
const DEVICE: &str = "org.freedesktop.NetworkManager.Device";
const P2P_DEVICE: &str = "org.freedesktop.NetworkManager.Device.WifiP2P";
const PEER: &str = "org.freedesktop.NetworkManager.WifiP2PPeer";
const ACTIVE: &str = "org.freedesktop.NetworkManager.Connection.Active";
const IP4: &str = "org.freedesktop.NetworkManager.IP4Config";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

/// The device type `NM_DEVICE_TYPE_WIFI_P2P`.
const WIFI_P2P: u32 = 30;
/// States of an active connection.
const ACTIVATED: u32 = 2;
const DEACTIVATING: u32 = 3;

/// How long NetworkManager may take to answer.
const ANSWER: Duration = Duration::from_secs(25);
/// A search ends by itself after 30 s.
const FIND_AGAIN: Duration = Duration::from_secs(20);
/// How often to look what was found.
const LOOK: Duration = Duration::from_secs(1);
/// Anybody around can claim to be any number of receivers.
const MAX_PEERS: usize = 64;
/// How long a receiver may take to show up when it is wanted.
const APPEAR: Duration = Duration::from_secs(15);
/// How long joining it may take: somebody may have to allow it there.
const JOIN: Duration = Duration::from_secs(90);
const POLL: Duration = Duration::from_millis(200);
const LEAVE: Duration = Duration::from_secs(2);

type Properties = HashMap<String, OwnedVariant>;

/// Wi-Fi Direct of this computer, by which Miracast receivers can be reached
/// that are not on the network.
#[derive(Debug, Clone)]
pub struct WifiDirect {
    bus: Connection,
    /// The first device that can do it.
    device: OwnedObjectPath,
    /// How many [`User`]s there are. Locked while the device stops.
    users: Arc<tokio::sync::Mutex<u32>>,
}

/// Needs the device, for a search or a connection. NetworkManager goes on
/// searching when the last one is dropped, so it is told to stop: that would
/// share the Wi-Fi with the stream that begins. It must not be told so while it
/// connects, which would fail.
struct User(WifiDirect);

impl Drop for User {
    fn drop(&mut self) {
        let wifi = self.0.clone();
        let stop = async move {
            let mut users = wifi.users.lock().await;
            *users -= 1;
            if *users > 0 {
                return;
            }
            let stopped = call::<_, ()>(&wifi.bus, &wifi.device, P2P_DEVICE, "StopFind", &());
            // Newer versions say so when there is no search.
            if let Err(e) = stopped.await {
                debug!("Wi-Fi Direct: {e}");
            }
        };
        if let Ok(runtime) = runtime() {
            runtime.spawn(stop);
        }
    }
}

impl WifiDirect {
    /// `None` if this computer cannot do it: that needs NetworkManager and a
    /// Wi-Fi card for it. Asks the system, so it may take a moment.
    pub fn find() -> Option<WifiDirect> {
        WifiDirect::on(Builder::system())
            .map_err(|e| debug!("no Wi-Fi Direct: {e}"))
            .ok()
            .flatten()
    }

    fn on(bus: Builder<'_>) -> Result<Option<WifiDirect>> {
        runtime()?.block_on(async {
            let bus = bus.method_timeout(ANSWER).build().await.map_err(failed)?;
            let devices = call(&bus, ROOT, MANAGER, "GetDevices", &());
            let devices: Vec<OwnedObjectPath> = devices.await.map_err(failed)?;
            for device in devices {
                // One that was unplugged meanwhile has no type any more.
                if property(&bus, &device, DEVICE, "DeviceType").await.ok() == Some(WIFI_P2P) {
                    let users = Arc::default();
                    return Ok(Some(WifiDirect { bus, device, users }));
                }
            }
            Ok(None)
        })
    }

    /// Looks for receivers until the result is dropped. This disturbs the
    /// Wi-Fi a little, so only do it when the user asks for it, and not
    /// during a session.
    pub fn search(&self) -> Result<Search> {
        let found = Arc::<Mutex<Vec<DirectPeer>>>::default();
        let refused = Arc::<AtomicBool>::default();
        let (wifi, list, refusal) = (self.clone(), found.clone(), refused.clone());
        let task = runtime()?.spawn(async move {
            let _user = wifi.user().await;
            let mut started = None;
            loop {
                if started.is_none_or(|at: Instant| at.elapsed() >= FIND_AGAIN) {
                    // One that was refused is tried again with the next look.
                    started = wifi.start_find().await.then(Instant::now);
                    refusal.store(started.is_none(), Ordering::Relaxed);
                }
                match wifi.receivers().await {
                    Ok(peers) => {
                        let peers = peers.into_iter().map(|(_, peer)| peer).collect();
                        *list.lock().unwrap_or_else(PoisonError::into_inner) = peers;
                    }
                    Err(e) => debug!("Wi-Fi Direct: {e}"),
                }
                tokio::time::sleep(LOOK).await;
            }
        });
        Ok(Search {
            found,
            refused,
            task,
        })
    }

    /// Joins one of the receivers for a session
    /// ([`Options::direct`](crate::Options::direct)).
    pub fn link(&self) -> impl DirectLink {
        Link {
            wifi: self.clone(),
            user: Mutex::new(None),
            active: Mutex::new(None),
        }
    }

    async fn user(&self) -> User {
        *self.users.lock().await += 1;
        User(self.clone())
    }

    /// Returns whether NetworkManager does it.
    async fn start_find(&self) -> bool {
        let options = HashMap::<&str, Variant>::new();
        let started = call::<_, ()>(&self.bus, &self.device, P2P_DEVICE, "StartFind", &options);
        let started = started.await;
        if let Err(e) = &started {
            debug!("Wi-Fi Direct: cannot search: {e}");
        }
        started.is_ok()
    }

    /// The Miracast receivers around, and what NetworkManager calls them.
    async fn receivers(&self) -> zbus::Result<Vec<(OwnedObjectPath, DirectPeer)>> {
        let peers = property(&self.bus, &self.device, P2P_DEVICE, "Peers");
        let peers: Vec<OwnedObjectPath> = peers.await?;
        let mut receivers = Vec::new();
        for path in peers.into_iter().take(MAX_PEERS) {
            let all = call(&self.bus, &path, PROPERTIES, "GetAll", &PEER);
            // It may be gone again.
            let Ok(properties) = all.await else { continue };
            receivers.extend(receiver(properties).map(|peer| (path, peer)));
        }
        Ok(receivers)
    }

    /// Waits until the receiver `mac` is there.
    async fn wait_for(&self, mac: &str, stopped: &dyn Fn() -> bool) -> Result<OwnedObjectPath> {
        let until = Instant::now() + APPEAR;
        let mut searching = false;
        loop {
            let receivers = self.receivers().await.map_err(failed)?;
            let found = receivers
                .into_iter()
                .find(|(_, p)| format_mac(p.mac) == mac);
            if let Some((path, _)) = found {
                return Ok(path);
            }
            if Instant::now() > until {
                return Err(Error::timeout(
                    "Wi-Fi Direct does not find the receiver: make sure that it is on and near, \
                     and shows its screen mirroring page if it has one",
                )
                .with_code("direct-failed"));
            }
            if !std::mem::replace(&mut searching, true) {
                self.start_find().await;
            }
            pause(stopped).await?;
        }
    }

    /// Has NetworkManager join a receiver, and says what it calls the
    /// connection.
    async fn join(
        &self,
        peer: &OwnedObjectPath,
        mac: &str,
        port: u16,
    ) -> zbus::Result<OwnedObjectPath> {
        // Not for others on this computer; this also needs fewer rights.
        let user = std::env::var("USER").ok().filter(|user| !user.is_empty());
        let users: Vec<String> = user.iter().map(|user| format!("user:{user}:")).collect();
        let settings: HashMap<&str, HashMap<&str, Variant>> = HashMap::from([
            (
                "connection",
                HashMap::from([
                    ("id", "CrabPlay".into()),
                    ("type", "wifi-p2p".into()),
                    ("autoconnect", false.into()),
                    ("permissions", users.into()),
                ]),
            ),
            (
                "wifi-p2p",
                HashMap::from([("peer", mac.into()), ("wfd-ies", announcement(port).into())]),
            ),
            // The computer goes on using its other networks.
            (
                "ipv4",
                HashMap::from([
                    ("method", "auto".into()),
                    ("may-fail", false.into()),
                    ("never-default", true.into()),
                ]),
            ),
            (
                "ipv6",
                HashMap::from([("method", "auto".into()), ("never-default", true.into())]),
            ),
        ]);
        // It is gone when it ends, and ends when this program does.
        let options = HashMap::from([
            ("persist", Variant::from("volatile")),
            ("bind-activation", "dbus-client".into()),
        ]);
        let arguments = (settings, &self.device, peer, options);
        let started = call(
            &self.bus,
            ROOT,
            MANAGER,
            "AddAndActivateConnection2",
            &arguments,
        );
        let (_, active, _): (OwnedObjectPath, _, Properties) = started.await?;
        Ok(active)
    }

    /// Our address in the group of `active`, once it is there; `None`: not
    /// yet.
    async fn address(&self, active: &OwnedObjectPath) -> Result<Option<Ipv4Addr>> {
        // One that failed has disappeared.
        let state = property(&self.bus, active, ACTIVE, "State").await;
        let state: u32 = state.unwrap_or(DEACTIVATING);
        if state < ACTIVATED {
            return Ok(None);
        }
        if state > ACTIVATED {
            return Err(not_joined());
        }
        let config = property(&self.bus, active, ACTIVE, "Ip4Config").await;
        let config: OwnedObjectPath = config.map_err(failed)?;
        let addresses = property(&self.bus, &config, IP4, "AddressData").await;
        let addresses: Vec<Properties> = addresses.map_err(failed)?;
        let address = addresses.first().and_then(|a| a.get("address"));
        Ok(address.and_then(|a| <&str>::try_from(a).ok()?.parse().ok()))
    }
}

/// Receivers around that Wi-Fi Direct finds, as long as this is kept.
#[derive(Debug)]
pub struct Search {
    found: Arc<Mutex<Vec<DirectPeer>>>,
    refused: Arc<AtomicBool>,
    task: JoinHandle<()>,
}

impl Search {
    /// Those that are there now, for
    /// [`Discovery::set_direct`](crate::Discovery::set_direct).
    pub fn peers(&self) -> Vec<DirectPeer> {
        let found = self.found.lock().unwrap_or_else(PoisonError::into_inner);
        found.clone()
    }

    /// Whether the system does not search now: Wi-Fi is off, most likely. The
    /// search begins by itself once it does.
    pub fn is_refused(&self) -> bool {
        self.refused.load(Ordering::Relaxed)
    }
}

impl Drop for Search {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Link {
    wifi: WifiDirect,
    /// While it is open.
    user: Mutex<Option<User>>,
    /// The connection that was made.
    active: Mutex<Option<OwnedObjectPath>>,
}

impl Link {
    fn active(&self) -> MutexGuard<'_, Option<OwnedObjectPath>> {
        self.active.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn user(&self) -> MutexGuard<'_, Option<User>> {
        self.user.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl DirectLink for Link {
    fn open(&self, mac: &str, port: u16, stopped: &dyn Fn() -> bool) -> Result<DirectGroup> {
        runtime()?.block_on(async {
            let wifi = &self.wifi;
            let user = wifi.user().await;
            *self.user() = Some(user);
            let peer = wifi.wait_for(mac, stopped).await?;
            let active = wifi.join(&peer, mac, port).await.map_err(failed)?;
            *self.active() = Some(active.clone());
            let until = Instant::now() + JOIN;
            while Instant::now() < until {
                if let Some(address) = wifi.address(&active).await? {
                    // NetworkManager does not tell the channel.
                    return Ok(DirectGroup { address, mhz: None });
                }
                pause(stopped).await?;
            }
            Err(not_joined())
        })
    }

    fn close(&self) {
        let _user = self.user().take();
        let (Some(active), Ok(runtime)) = (self.active().take(), runtime()) else {
            return;
        };
        runtime.block_on(async {
            let end = call::<_, ()>(
                &self.wifi.bus,
                ROOT,
                MANAGER,
                "DeactivateConnection",
                &active,
            );
            // One that failed is gone already.
            if let Ok(Err(e)) = tokio::time::timeout(LEAVE, end).await {
                debug!("Wi-Fi Direct: {e}");
            }
        });
    }
}

fn failed(e: zbus::Error) -> Error {
    Error::protocol(format!("NetworkManager: {e}")).with_code("direct-failed")
}

fn not_joined() -> Error {
    Error::timeout(
        "Wi-Fi Direct could not connect to the receiver: allow this computer there if it asks. \
         Some Wi-Fi cards only manage it while this computer is on no other Wi-Fi network",
    )
    .with_code("direct-failed")
}

async fn pause(stopped: &dyn Fn() -> bool) -> Result<()> {
    if stopped() {
        return Err(Error::closed("stopped").with_code("stopped"));
    }
    tokio::time::sleep(POLL).await;
    Ok(())
}

/// What tells receivers of us, the "WFD Device Information": subelement 0
/// with 6 bytes, a source that is available for a session, the port, 200
/// Mbit/s (Miracast Specification 2.3, §5.1.2).
fn announcement(port: u16) -> Vec<u8> {
    let [high, low] = port.to_be_bytes();
    vec![0, 0, 6, 0, 0x10, high, low, 0, 200]
}

/// Whether the same of another device says that it shows pictures and is free
/// to do so. Its type is in bits 0 and 1 (1: a receiver, 3: that as well),
/// whether it is available in bits 4 and 5.
fn is_receiver(wfd: &[u8]) -> bool {
    matches!(wfd, [0, _, _, _, info, ..] if info & 1 == 1 && info >> 4 & 3 == 1)
}

fn receiver(properties: Properties) -> Option<DirectPeer> {
    let wfd = properties.get("WfdIEs")?.try_clone().ok()?;
    if !is_receiver(&Vec::try_from(wfd).ok()?) {
        return None;
    }
    let text = |name| <&str>::try_from(properties.get(name)?).ok();
    DirectPeer::new(text("Name").unwrap_or_default(), text("HwAddress")?)
}

/// Calls a method of NetworkManager.
async fn call<B, R>(
    bus: &Connection,
    path: &str,
    interface: &str,
    method: &str,
    body: &B,
) -> zbus::Result<R>
where
    B: Serialize + DynamicType,
    R: DeserializeOwned + Type,
{
    let reply = bus.call_method(Some(SERVICE), path, Some(interface), method, body);
    reply.await?.body().deserialize()
}

/// Reads a property of one of its objects.
async fn property<T>(bus: &Connection, path: &str, interface: &str, name: &str) -> zbus::Result<T>
where
    T: TryFrom<OwnedVariant>,
    T::Error: Into<zbus::Error>,
{
    let value: OwnedVariant = call(bus, path, PROPERTIES, "Get", &(interface, name)).await?;
    value.try_into().map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;
    use zbus::{Guid, Message, MessageStream, ObjectPath};

    const P2P: &str = "/org/freedesktop/NetworkManager/Devices/4";
    const TV: &str = "/org/freedesktop/NetworkManager/WifiP2PPeer/7";
    const CONNECTION: &str = "/org/freedesktop/NetworkManager/ActiveConnection/9";
    const CONFIG: &str = "/org/freedesktop/NetworkManager/IP4Config/3";
    const MAC: &str = "02:00:00:00:00:01";

    /// What the fake NetworkManager has seen, and how it behaves.
    #[derive(Default)]
    struct State {
        /// Its computer cannot do Wi-Fi Direct.
        plain: bool,
        /// Wi-Fi is off.
        off: bool,
        /// The receiver declines.
        declines: bool,
        /// The user may not connect to anything.
        forbids: bool,
        /// How often it was asked for the state of the connection.
        looks: u32,
        searches: u32,
        /// It searches now.
        searching: bool,
        settings: HashMap<String, Properties>,
        options: Properties,
        connected: bool,
    }

    type Shared = Arc<Mutex<State>>;

    /// The answer to a method call; `None`: there is no such thing.
    fn answer(state: &Shared, call: &Message) -> Option<Message> {
        let mut state = state.lock().unwrap();
        let header = call.header();
        let (path, method) = (header.path()?.as_str(), header.member()?.as_str());
        let reply = Message::method_return(&header);
        let object = |path: &str| ObjectPath::try_from(path.to_owned()).unwrap();
        let ie = |kind: u8| vec![0, 0, 6, 0, kind, 0x1c, 0x44, 0, 50];
        let peers = [
            (TV, "Beamer", "02:00:00:00:00:01", ie(0x11)),
            // Another computer that sends, a TV that is in use, a printer.
            ("/peer/1", "Laptop", "02:00:00:00:00:02", ie(0x10)),
            ("/peer/2", "Busy TV", "02:00:00:00:00:03", ie(0x01)),
            ("/peer/3", "Printer", "02:00:00:00:00:04", vec![]),
        ];
        let built = match (path, method) {
            (ROOT, "GetDevices") => {
                let devices = ["/org/freedesktop/NetworkManager/Devices/1", P2P];
                reply.build(&devices.map(object).to_vec())
            }
            (P2P, "StartFind") if state.off => return None,
            (P2P, "StartFind") => {
                state.searches += 1;
                state.searching = true;
                reply.build(&())
            }
            (P2P, "StopFind") => {
                assert!(!state.connected, "that ends the connection");
                state.searching = false;
                reply.build(&())
            }
            (_, "GetAll") => {
                let (_, name, mac, wfd) = peers.into_iter().find(|p| p.0 == path)?;
                reply.build(&HashMap::from([
                    ("Name", Variant::from(name)),
                    ("HwAddress", mac.into()),
                    ("WfdIEs", wfd.into()),
                ]))
            }
            (ROOT, "AddAndActivateConnection2") if state.forbids => return None,
            (ROOT, "AddAndActivateConnection2") => {
                let body = call.body();
                let (settings, device, peer, options): (
                    _,
                    OwnedObjectPath,
                    OwnedObjectPath,
                    Properties,
                ) = body.deserialize().unwrap();
                assert_eq!((device.as_str(), peer.as_str()), (P2P, TV));
                (state.settings, state.options) = (settings, options);
                state.connected = true;
                let nothing = HashMap::<&str, Variant>::new();
                reply.build(&(object("/settings/1"), object(CONNECTION), nothing))
            }
            (ROOT, "DeactivateConnection") => {
                let active: OwnedObjectPath = call.body().deserialize().unwrap();
                assert_eq!(active.as_str(), CONNECTION);
                state.connected = false;
                reply.build(&())
            }
            (_, "Get") => {
                let body = call.body();
                let (_, property): (&str, &str) = body.deserialize().unwrap();
                let value: Variant = match (path, property) {
                    (P2P, "DeviceType") if !state.plain => WIFI_P2P.into(),
                    (_, "DeviceType") => 2u32.into(),
                    // It takes a moment to find any.
                    (P2P, "Peers") if state.searches == 0 => Vec::<ObjectPath>::new().into(),
                    (P2P, "Peers") => peers.map(|p| object(p.0)).to_vec().into(),
                    (CONNECTION, "State") if state.connected => {
                        state.looks += 1;
                        match state.looks {
                            1 | 2 => 1u32.into(),
                            _ if state.declines => return None,
                            _ => ACTIVATED.into(),
                        }
                    }
                    (CONNECTION, "Ip4Config") => object(CONFIG).into(),
                    (CONFIG, "AddressData") => {
                        let address = [("address", Variant::from("192.168.49.17"))];
                        vec![HashMap::from(address)].into()
                    }
                    _ => return None,
                };
                reply.build(&value)
            }
            _ => return None,
        };
        Some(built.unwrap())
    }

    /// This computer, with a NetworkManager that is not real.
    fn computer(state: State) -> (Option<WifiDirect>, Shared) {
        let state = Arc::new(Mutex::new(state));
        let (ours, theirs) = UnixStream::pair().unwrap();
        let shared = state.clone();
        runtime().unwrap().spawn(async move {
            let bus = Builder::unix_stream(theirs).server(Guid::generate()).p2p();
            let mut calls = MessageStream::from(bus.build().await.unwrap());
            while let Some(Ok(call)) = next(&mut calls).await {
                let bus = Connection::from(&calls);
                let answer = answer(&shared, &call).unwrap_or_else(|| {
                    let error = "org.freedesktop.DBus.Error.UnknownObject";
                    let error = Message::error(&call.header(), error);
                    error.build(&"no such thing").unwrap()
                });
                bus.send(&answer).await.unwrap();
            }
        });
        let wifi = WifiDirect::on(Builder::unix_stream(ours).p2p()).unwrap();
        (wifi, state)
    }

    async fn next(stream: &mut MessageStream) -> Option<zbus::Result<Message>> {
        use zbus::export::futures_core::Stream;
        std::future::poll_fn(|cx| std::pin::Pin::new(&mut *stream).poll_next(cx)).await
    }

    #[test]
    fn only_with_a_card_for_it() {
        let plain = State {
            plain: true,
            ..State::default()
        };
        assert!(computer(plain).0.is_none());
    }

    #[test]
    fn finds_receivers_that_are_free() {
        let (wifi, state) = computer(State::default());
        let search = wifi.unwrap().search().unwrap();
        let until = Instant::now() + Duration::from_secs(10);
        while search.peers().is_empty() {
            assert!(Instant::now() < until, "nothing is found");
            std::thread::sleep(Duration::from_millis(10));
        }
        let beamer = DirectPeer::new("Beamer", MAC).unwrap();
        assert_eq!(search.peers(), [beamer]);
        assert_eq!(state.lock().unwrap().searches, 1);
    }

    #[test]
    fn a_search_begins_once_wifi_is_on() {
        let off = State {
            off: true,
            ..State::default()
        };
        let (wifi, state) = computer(off);
        let search = wifi.unwrap().search().unwrap();
        let until = Instant::now() + Duration::from_secs(10);
        let wait = |refused| {
            while search.is_refused() != refused {
                assert!(Instant::now() < until, "is_refused() is not {refused}");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        wait(true);
        state.lock().unwrap().off = false;
        wait(false);
        assert_eq!(state.lock().unwrap().searches, 1);
    }

    /// A stream on the Wi-Fi comes next.
    #[test]
    fn a_search_ends_when_nothing_needs_it() {
        let (wifi, state) = computer(State::default());
        let wifi = wifi.unwrap();
        let wait = |searching| {
            let until = Instant::now() + Duration::from_secs(10);
            while state.lock().unwrap().searching != searching {
                assert!(Instant::now() < until, "searching is not {searching}");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        let search = wifi.search().unwrap();
        wait(true);
        drop(search);
        wait(false);

        // But not when it is a connection that comes next.
        let search = wifi.search().unwrap();
        wait(true);
        let link = wifi.link();
        link.open(MAC, 7236, &|| false).unwrap();
        drop(search);
        std::thread::sleep(Duration::from_millis(300));
        assert!(state.lock().unwrap().searching);
        link.close();
        wait(false);
    }

    #[test]
    fn joins_a_receiver_and_leaves_it() {
        let (wifi, state) = computer(State::default());
        let link = wifi.unwrap().link();
        let group = link.open(MAC, 7236, &|| false).unwrap();
        assert_eq!(group.address, Ipv4Addr::new(192, 168, 49, 17));
        {
            let state = state.lock().unwrap();
            assert!(state.connected);
            let text = |map: &Properties, key: &str| {
                let value = map[key].try_clone().unwrap();
                String::try_from(value).unwrap()
            };
            let p2p = &state.settings["wifi-p2p"];
            assert_eq!(text(p2p, "peer"), MAC);
            let wfd = Vec::<u8>::try_from(p2p["wfd-ies"].try_clone().unwrap()).unwrap();
            assert_eq!(wfd, [0, 0, 6, 0, 0x10, 0x1c, 0x44, 0, 200]);
            assert_eq!(text(&state.settings["ipv4"], "method"), "auto");
            assert_eq!(text(&state.options, "persist"), "volatile");
            assert_eq!(text(&state.options, "bind-activation"), "dbus-client");
        }
        link.close();
        assert!(!state.lock().unwrap().connected);
        // Nothing is left to end.
        link.close();
    }

    #[test]
    fn says_when_it_does_not_work() {
        for (declines, forbids) in [(true, false), (false, true)] {
            let state = State {
                declines,
                forbids,
                ..State::default()
            };
            let link = computer(state).0.unwrap().link();
            let e = link.open(MAC, 7236, &|| false).unwrap_err();
            assert_eq!(e.code(), Some("direct-failed"), "{e}");
            link.close();
        }

        // One that is not there, until the user gives up.
        let link = computer(State::default()).0.unwrap().link();
        let begin = Instant::now();
        let stopped = || begin.elapsed() > Duration::from_millis(300);
        let e = link.open("02:00:00:00:00:09", 7236, &stopped).unwrap_err();
        assert_eq!(e.code(), Some("stopped"));
        assert!(begin.elapsed() < Duration::from_secs(5));
    }
}
