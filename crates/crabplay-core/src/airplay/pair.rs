//! Pairing, unpairing and [`connect`], the
//! authenticated control connection the mirroring sink starts from.
//!
//! `connect` opens the control port, pair-verifies with stored
//! credentials (or does transient pair-setup when the receiver allows
//! it), and switches the connection to the encrypted channel. The
//! returned [`Control`] carries the RTSP client and the shared secret.

use std::fmt;
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::time::Duration;

use crate::airplay::credentials::{Identity, Query, Receiver, Store};
use crate::airplay::info::get_info;
use crate::airplay::pairing::{self, Shared};
use crate::airplay::secure::SecureStream;
use crate::airplay::txt::AirPlayTxt;
use crate::ctx::Ctx;
use crate::error::{Error, ErrorKind, Result};
use crate::events::{Event, Paired, PinRequest, Progress, Step, Unpaired};
use crate::net::device::Device;
use crate::net::discover;
use crate::net::http::Conn;
use crate::net::rtsp::RtspClient;
use crate::util::stop::Stop;

/// The AirPlay control port when only an address is given.
pub const DEFAULT_PORT: u16 = 7000;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const IO_TIMEOUT: Duration = Duration::from_secs(15);
const DISCOVER_TIMEOUT: Duration = Duration::from_secs(4);

/// The error code when the TCP connection to a receiver fails.
pub const UNREACHABLE: &str = "unreachable";

/// The encrypted control connection.
pub type SecureClient = RtspClient<SecureStream<TcpStream>>;

/// How [`connect`] authenticated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Auth {
    /// Pair-verify with stored credentials.
    Verified(Receiver),
    /// Transient pair-setup (no stored credentials needed).
    Transient,
}

/// An authenticated, encrypted control connection.
pub struct Control {
    pub client: SecureClient,
    /// The pairing's shared secret (the stream keys come from it).
    pub shared: Shared,
    pub addr: SocketAddr,
    pub auth: Auth,
}

impl std::fmt::Debug for Control {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Control")
            .field("addr", &self.addr)
            .field("auth", &self.auth)
            .finish_non_exhaustive()
    }
}

/// A receiver as the program names it.
#[derive(Debug, Clone)]
pub enum Wanted {
    /// A name, a part of one, or an address.
    Name(String),
    /// One that discovery found.
    Device(Box<Device>),
}

impl fmt::Display for Wanted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Wanted::Name(name) => name,
            Wanted::Device(d) => &d.name,
        })
    }
}

/// A receiver and the address of its control port.
#[derive(Debug, Clone)]
pub struct Target {
    pub addr: SocketAddr,
    /// The discovered device, unless an address was given.
    pub device: Option<Device>,
}

impl Target {
    fn of(device: Device) -> Result<Target> {
        let ep = device
            .service()
            .map(|s| &s.endpoint)
            .ok_or_else(|| Error::unsupported(format!("{} does not speak AirPlay", device.name)))?;
        Ok(Target {
            addr: SocketAddr::new(ep.addr(), ep.port),
            device: Some(device),
        })
    }

    /// The same with the port of its RAOP service, if it has another. UxPlay
    /// 1.68 and older announce an AirPlay port at which nobody listens.
    fn other_port(&self) -> Option<Target> {
        let port = self.device.as_ref()?.raop.as_ref()?.endpoint.port;
        (port != self.addr.port()).then(|| Target {
            addr: SocketAddr::new(self.addr.ip(), port),
            device: self.device.clone(),
        })
    }

    /// The device's display name, else the address.
    pub fn label(&self) -> String {
        self.device
            .as_ref()
            .map(|d| d.name.clone())
            .unwrap_or_else(|| self.addr.to_string())
    }

    /// What to look for in the stored pairings.
    pub fn query(&self) -> Query<'_> {
        Query {
            addr: Some(self.addr.ip()),
            ..self.device.as_ref().map(Device::query).unwrap_or_default()
        }
    }

    /// The stored pairing with this receiver.
    pub fn pairing<'a>(&self, store: &'a Store) -> Option<&'a Receiver> {
        store.find(&self.query())
    }

    /// What it advertises, if discovery found it.
    pub fn txt(&self) -> Option<&AirPlayTxt> {
        self.device.as_ref()?.service().map(|s| &s.txt)
    }
}

/// Parses `ip` or `ip:port` (IPv6 as `[addr]:port`).
pub fn parse_addr(s: &str) -> Option<SocketAddr> {
    if let Ok(ip) = s.parse::<IpAddr>() {
        return Some(SocketAddr::new(ip, DEFAULT_PORT));
    }
    s.parse::<SocketAddr>().ok()
}

/// Finds the address to connect to. Browses for a name, but not for a
/// device that discovery already knows all about (see [`reach`]).
pub fn resolve(wanted: &Wanted) -> Result<Target> {
    let name = match wanted {
        Wanted::Device(d) => {
            let known = Target::of((**d).clone())?;
            return Ok(if d.is_complete() {
                known
            } else {
                look_up(&known)
            });
        }
        Wanted::Name(name) => name,
    };
    if let Some(addr) = parse_addr(name) {
        return Ok(Target { addr, device: None });
    }
    let target = Target::of(discover::resolve(name, DISCOVER_TIMEOUT)?)?;
    debug!("resolved {name:?} to {} at {}", target.label(), target.addr);
    Ok(target)
}

/// Looks a receiver up again, which may have a new address by now; the
/// known one if browsing does not find it.
pub fn look_up(target: &Target) -> Target {
    find_again(target).unwrap_or_else(|e| {
        debug!("{}: {e}", target.label());
        target.clone()
    })
}

fn find_again(target: &Target) -> Result<Target> {
    match &target.device {
        Some(d) => Target::of(discover::find_again(d, DISCOVER_TIMEOUT)?),
        None => Ok(target.clone()),
    }
}

/// Runs `connect` with `target`, and with the other port that it announces when
/// nothing answers at the first.
pub fn on_any_port<T>(target: &Target, mut connect: impl FnMut(&Target) -> Result<T>) -> Result<T> {
    match (connect(target), target.other_port()) {
        (Err(e), Some(other)) if e.code() == Some(UNREACHABLE) => {
            debug!("{e}; trying port {}", other.addr.port());
            connect(&other)
        }
        (result, _) => result,
    }
}

/// Runs `connect` with `target`, and once more with the receiver's new
/// address when nothing answers at the known one.
pub fn reach<T>(target: &Target, connect: impl FnMut(&Target) -> Result<T>) -> Result<T> {
    reach_with(target, connect, look_up)
}

fn reach_with<T>(
    target: &Target,
    mut connect: impl FnMut(&Target) -> Result<T>,
    look_up: impl FnOnce(&Target) -> Target,
) -> Result<T> {
    match on_any_port(target, &mut connect) {
        Err(e) if e.code() == Some(UNREACHABLE) && target.device.is_some() => {
            let again = look_up(target);
            if again.addr == target.addr {
                return Err(e);
            }
            info!("{} moved to {}", again.label(), again.addr);
            on_any_port(&again, connect)
        }
        result => result,
    }
}

/// Opens a plain control connection with timeouts set.
pub fn open(addr: SocketAddr) -> Result<RtspClient<TcpStream>> {
    open_within(addr, IO_TIMEOUT)
}

/// [`open`] with `io` as the read and write timeout.
fn open_within(addr: SocketAddr, io: Duration) -> Result<RtspClient<TcpStream>> {
    let stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT.min(io))
        .map_err(|e| Error::io(format!("airplay: connect to {addr}"), e).with_code(UNREACHABLE))?;
    stream
        .set_read_timeout(Some(io))
        .and_then(|()| stream.set_write_timeout(Some(io)))
        .and_then(|()| stream.set_nodelay(true))
        .map_err(|e| Error::io("airplay: socket options", e))?;
    Ok(RtspClient::new(stream))
}

/// Switches a plain connection to the encrypted channel keyed by `shared`.
pub fn encrypt(mut client: RtspClient<TcpStream>, shared: &Shared) -> Result<SecureClient> {
    if !client.conn().buffered().is_empty() {
        return Err(Error::protocol(
            "airplay: receiver sent data before the encrypted channel started",
        ));
    }
    let stream = client
        .conn()
        .get_ref()
        .try_clone()
        .map_err(|e| Error::io("airplay: clone socket", e))?;
    let secure = SecureStream::new(stream, &shared.control_keys()?);
    Ok(client.replace_conn(Conn::new(secure)))
}

/// Connects and authenticates: pair-verify with `receiver`, else
/// transient pair-setup.
pub fn connect_with(addr: SocketAddr, identity: &Identity, auth: Auth) -> Result<Control> {
    connect_auth(addr, identity, auth, false, IO_TIMEOUT)
}

/// Whether discovery says the receiver prefers legacy pairing (no
/// CoreUtils pairing bit, or bit 26/51): its transient pair-setup starts
/// with `X-Apple-HKP: 3`.
fn legacy_preferring(target: &Target) -> bool {
    target
        .txt()
        .and_then(|t| t.features)
        .is_some_and(crate::airplay::legacy_pair::is_candidate)
}

fn connect_auth(
    addr: SocketAddr,
    identity: &Identity,
    auth: Auth,
    legacy_preferring: bool,
    io: Duration,
) -> Result<Control> {
    let mut client = open_within(addr, io)?;
    let shared = match &auth {
        Auth::Verified(r) => {
            debug!("pair-verify with {} at {addr}", r.name);
            pairing::pair_verify(&mut client, identity, &r.id, &r.public_key)?
        }
        Auth::Transient => {
            debug!("transient pair-setup with {addr}");
            pairing::pair_setup_transient_for(&mut client, legacy_preferring)?
        }
    };
    let client = encrypt(client, &shared)?;
    Ok(Control {
        client,
        shared,
        addr,
        auth,
    })
}

/// Connects to a resolved target with the credentials in `store`: stored
/// pairing first, transient pair-setup otherwise.
pub fn connect(target: &Target, store: &Store) -> Result<Control> {
    connect_within(target, store, IO_TIMEOUT)
}

/// [`connect`] that has to authenticate within `io` (per read).
pub fn connect_within(target: &Target, store: &Store, io: Duration) -> Result<Control> {
    // Legacy raw pairings are verified by `airplay::legacy_pair`.
    match target.pairing(store).filter(|r| !r.raw) {
        Some(r) => connect_auth(
            target.addr,
            &store.identity,
            Auth::Verified(r.clone()),
            false,
            io,
        )
        // The receiver was reset or forgot us: pair again.
        .map_err(|e| match e.code() {
            Some(pairing::REJECTED) => pairing_required(target, e.message()),
            _ => e,
        }),
        // A transient try is a failed authentication to such a receiver,
        // and the LG doubles its pairing back-off on each one.
        None if pin_required(target) => Err(pin_pairing_required(target)),
        None => connect_auth(
            target.addr,
            &store.identity,
            Auth::Transient,
            legacy_preferring(target),
            io,
        )
        .map_err(|e| {
            if e.kind() == ErrorKind::Auth {
                pairing_required(target, e.message())
            } else {
                e
            }
        }),
    }
}

/// Checks as cheaply as it can that a session with `target` can start: it
/// answers, and it is paired if it has to be. What discovery does not know,
/// the receiver is asked: whether it still accepts a stored pairing, and
/// whether one at an address needs any.
#[cfg(any(test, all(target_os = "linux", feature = "portal")))]
pub fn check(target: &Target, store: &mut Store) -> Result<()> {
    if target.pairing(store).is_some() || target.txt().is_none() {
        return crate::airplay::legacy_pair::connect(target, store).map(drop);
    }
    if pin_required(target) {
        return Err(pin_pairing_required(target));
    }
    open(target.addr).map(drop)
}

/// Whether discovery says the receiver takes only PIN pairing (status
/// flag 0x8 or 0x200), so transient pair-setup cannot succeed.
fn pin_required(target: &Target) -> bool {
    target.txt().is_some_and(AirPlayTxt::pin_required)
}

fn pin_pairing_required(target: &Target) -> Error {
    pairing_required(target, "discovery says PIN pairing is required")
}

fn pairing_required(target: &Target, why: &str) -> Error {
    Error::auth(format!(
        "{} has to be paired with first ({why})",
        target.label()
    ))
    .with_code("pairing-required")
    .with_device(target.label())
}

/// Pairs with `target` and stores the credentials in `store`. With `pin`
/// given, the receiver is assumed to have a fixed PIN and
/// `/pair-pin-start` is skipped; without it, the TV shows a PIN and
/// `get_pin` is asked for it.
pub fn pair_with(
    target: &Target,
    store: &mut Store,
    stop: &Stop,
    pin: Option<&str>,
    get_pin: impl FnOnce() -> Result<String>,
) -> Result<Receiver> {
    let mut client = open(target.addr)?;
    let plain_info = get_info(&mut client)
        .map_err(|e| debug!("pair: plain /info failed: {e}"))
        .ok();
    let receiver = match pin {
        Some(pin) => {
            let pin = pin.to_owned();
            pairing::pair_setup_pin(&mut client, &store.identity, false, stop, move || Ok(pin))?
        }
        None => pairing::pair_setup_pin(&mut client, &store.identity, true, stop, get_pin)?,
    };
    drop(client);
    if let Some(pk) = plain_info.as_ref().and_then(|i| i.pk.as_deref()) {
        if pk != receiver.public_key {
            debug!("pair: /info pk differs from the pair-setup key");
        }
    }
    let name = target
        .device
        .as_ref()
        .map(|d| d.name.clone())
        .or_else(|| plain_info.as_ref().and_then(|i| i.name.clone()))
        .unwrap_or_else(|| target.addr.ip().to_string());
    let device_id = target
        .txt()
        .and_then(|t| t.deviceid.clone())
        .or_else(|| plain_info.as_ref().and_then(|i| i.device_id.clone()));
    let record = Receiver {
        id: receiver.id,
        public_key: receiver.public_key,
        name,
        device_id,
        addr: Some(target.addr.to_string()),
        raw: false,
    };
    store.update(|s| s.upsert(record.clone()))?;
    Ok(record)
}

/// The `pair` command body. `get_pin` is asked for the PIN the TV shows,
/// after a `pin-required` event.
pub fn pair(
    target: &Wanted,
    pin: Option<&str>,
    ctx: &Ctx,
    get_pin: &mut dyn FnMut(&PinRequest) -> Result<String>,
) -> Result<Paired> {
    ctx.events
        .progress(Progress::Begin(Step::Find(target.to_string())));
    let found = resolve(target);
    ctx.events.progress(match &found {
        Ok(_) => Progress::Done(Step::Find(target.to_string()), None),
        Err(e) => Progress::Failed(Step::Find(target.to_string()), e.to_string()),
    });
    let target = found?;
    if ctx.stop.requested() {
        return Err(Error::closed("pairing was stopped").with_code("stopped"));
    }
    let mut store = Store::open(&ctx.storage)?;
    let label = target.label();
    let (record, addr) = reach(&target, |target| {
        info!("pairing with {label} at {}", target.addr);
        let record = pair_with(target, &mut store, &ctx.stop, pin, || {
            let req = PinRequest {
                name: label.clone(),
                address: target.addr.to_string(),
            };
            ctx.events.emit(Event::PinRequired(req.clone()));
            get_pin(&req)
        })?;
        Ok((record, target.addr))
    })?;
    info!(
        "paired with {} (receiver id {}); credentials in {}",
        record.name,
        record.id_display(),
        store.location()
    );
    // Prove the pairing works: verify on a fresh connection and fetch the
    // full /info over the encrypted channel.
    let mut control = connect_with(addr, &store.identity, Auth::Verified(record))?;
    let info = get_info(&mut control.client)?;
    let paired = Paired {
        name: label,
        model: info.model.clone(),
        file: store.file().map(|f| f.display().to_string()),
    };
    ctx.events.emit(Event::Paired(paired.clone()));
    Ok(paired)
}

/// The `unpair` command body: forgets the stored pairing.
pub fn unpair(target: &str, ctx: &Ctx) -> Result<Vec<Unpaired>> {
    let mut store = Store::open(&ctx.storage)?;
    let removed = forget(&mut store, target, |name| {
        resolve(&Wanted::Name(name.to_owned()))
    })?;
    Ok(removed
        .iter()
        .map(|r| Unpaired {
            name: r.name.clone(),
            id: r.id_display(),
        })
        .collect())
}

/// Removes the pairings for `target` from `store` and saves it. Looks the
/// target up by name or address first and only calls `resolve` (which
/// browses) when that finds nothing.
pub fn forget(
    store: &mut Store,
    target: &str,
    resolve: impl FnOnce(&str) -> Result<Target>,
) -> Result<Vec<Receiver>> {
    let addr = parse_addr(target).map(|a| a.ip());
    let local = Query {
        names: if addr.is_none() { vec![target] } else { vec![] },
        addr,
        ..Query::default()
    };
    let mut removed = store.update(|s| s.remove(&local))?;
    if removed.is_empty() && addr.is_none() {
        match resolve(target) {
            Ok(t) => removed = store.update(|s| s.remove(&t.query()))?,
            Err(e) => debug!("unpair: cannot resolve {target:?}: {e}"),
        }
    }
    if removed.is_empty() {
        return Err(Error::not_found(format!(
            "no stored pairing for {target:?}"
        )));
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::airplay::credentials::tests::temp_dir;
    use crate::airplay::pairing::fake::{Config, FakeReceiver};
    use crate::storage::Storage;

    fn target(fake: &FakeReceiver) -> Target {
        Target {
            addr: fake.addr,
            device: None,
        }
    }

    #[test]
    fn pin_pair_then_verify_after_restart() {
        let fake = FakeReceiver::start(Config {
            allow_transient: false,
            ..Config::default()
        });
        let path = Storage::dir(temp_dir("pair-pin"));
        let mut store = Store::open(&path).unwrap();
        let record = pair_with(&target(&fake), &mut store, &Stop::new(), None, || {
            Ok("1234".into())
        })
        .unwrap();
        assert_eq!(record.id, fake.config.id);
        assert_eq!(record.public_key, fake.public_key());
        assert_eq!(record.name, "Fake TV");
        assert_eq!(record.device_id.as_deref(), Some("AA:BB:CC:00:00:0A"));
        assert_eq!(fake.state.lock().unwrap().pin_starts, 1);
        drop(store);

        // A later run: credentials come from disk.
        let store = Store::open(&path).unwrap();
        assert_eq!(store.receivers.len(), 1);
        let mut control = connect(&target(&fake), &store).unwrap();
        assert!(matches!(control.auth, Auth::Verified(_)));
        assert_eq!(control.shared.secret().len(), 32);
        let info = get_info(&mut control.client).unwrap();
        assert_eq!(info.name.as_deref(), Some("Fake TV"));
        // A second request on the same encrypted connection.
        let resp = control.client.request("OPTIONS", "*", &[], None).unwrap();
        assert_eq!(resp.status, 404);
        let log = fake.log();
        assert!(log.contains(&"secure GET /info".to_string()), "{log:?}");
        assert!(log.contains(&"secure OPTIONS *".to_string()), "{log:?}");
    }

    #[test]
    fn pin_pair_waits_out_backoff() {
        // The LG asks to back off after failed transient tries.
        let fake = FakeReceiver::start(Config {
            allow_transient: false,
            ..Config::default()
        });
        fake.state.lock().unwrap().pin_backoffs = 1;
        let path = Storage::dir(temp_dir("pair-backoff"));
        let mut store = Store::open(&path).unwrap();
        let record = pair_with(&target(&fake), &mut store, &Stop::new(), None, || {
            Ok("1234".into())
        })
        .unwrap();
        assert_eq!(record.id, fake.config.id);
        assert_eq!(fake.state.lock().unwrap().pin_starts, 2);
    }

    #[test]
    fn a_stop_ends_the_back_off() {
        let fake = FakeReceiver::start(Config {
            allow_transient: false,
            ..Config::default()
        });
        fake.state.lock().unwrap().pin_backoffs = 1;
        let mut store = Store::open(&Storage::memory()).unwrap();
        let stop = Stop::new();
        let asked = stop.clone();
        let user = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            asked.request();
        });
        let e = pair_with(&target(&fake), &mut store, &stop, None, || {
            panic!("asked for a PIN after the stop")
        })
        .unwrap_err();
        user.join().unwrap();
        assert_eq!(e.code(), Some("stopped"));
        assert_eq!(fake.state.lock().unwrap().pin_starts, 1);
    }

    #[test]
    fn pin_required_skips_transient() {
        let fake = FakeReceiver::start(Config::default());
        let mut dev = crate::net::device::tests::lan_devices()
            .into_iter()
            .find(|d| d.airplay.is_some())
            .unwrap();
        dev.airplay.as_mut().unwrap().txt.flags = Some(0x244);
        let target = Target {
            addr: fake.addr,
            device: Some(dev),
        };
        let path = Storage::dir(temp_dir("pair-pin-required"));
        let store = Store::open(&path).unwrap();
        let Err(e) = connect(&target, &store) else {
            panic!("connected without pairing");
        };
        assert_eq!(e.code(), Some("pairing-required"));
        assert!(fake.log().is_empty(), "{:?}", fake.log());
    }

    #[test]
    fn check_finds_what_would_fail_the_start() {
        let fake = FakeReceiver::start(Config::default());
        let mut store = Store::open(&Storage::memory()).unwrap();
        let mut dev = crate::net::device::tests::lan_devices()
            .into_iter()
            .find(|d| d.airplay.is_some())
            .unwrap();
        dev.airplay.as_mut().unwrap().txt.flags = Some(0x244);
        let device = Some(dev);
        let tv = Target {
            addr: fake.addr,
            device,
        };
        // It takes only PIN pairing and there is none yet.
        let e = check(&tv, &mut store).unwrap_err();
        assert_eq!(e.code(), Some("pairing-required"));
        pair_with(&tv, &mut store, &Stop::new(), None, || Ok("1234".into())).unwrap();
        check(&tv, &mut store).unwrap();
        // It forgot this device.
        fake.state.lock().unwrap().pairings.clear();
        let e = check(&tv, &mut store).unwrap_err();
        assert_eq!(e.code(), Some("pairing-required"));
        // It is off.
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = closed.local_addr().unwrap();
        drop(closed);
        assert!(check(&Target { addr, device: None }, &mut store).is_err());
    }

    #[test]
    fn fixed_pin_skips_pin_start() {
        let fake = FakeReceiver::start(Config::default());
        let path = Storage::dir(temp_dir("pair-fixed-pin"));
        let mut store = Store::open(&path).unwrap();
        pair_with(
            &target(&fake),
            &mut store,
            &Stop::new(),
            Some("1234"),
            || panic!("not asked"),
        )
        .unwrap();
        assert_eq!(fake.state.lock().unwrap().pin_starts, 0);
    }

    #[test]
    fn wrong_pin_is_auth_error() {
        let fake = FakeReceiver::start(Config::default());
        let path = Storage::dir(temp_dir("pair-wrong-pin"));
        let mut store = Store::open(&path).unwrap();
        let err = pair_with(&target(&fake), &mut store, &Stop::new(), None, || {
            Ok("9999".into())
        })
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Auth, "{err}");
        assert!(store.receivers.is_empty());
    }

    #[test]
    fn transient_when_unpaired() {
        let fake = FakeReceiver::start(Config::default());
        let path = Storage::dir(temp_dir("pair-transient"));
        let store = Store::open(&path).unwrap();
        let mut control = connect(&target(&fake), &store).unwrap();
        assert_eq!(control.auth, Auth::Transient);
        assert_eq!(control.shared.secret().len(), 64);
        let info = get_info(&mut control.client).unwrap();
        assert!(info.raw.get("displays").is_some());
        assert_eq!(
            fake.log(),
            [
                "plain POST /pair-setup",
                "plain POST /pair-setup",
                "secure GET /info"
            ]
        );
    }

    fn setups(fake: &FakeReceiver) -> usize {
        fake.log()
            .iter()
            .filter(|l| *l == "plain POST /pair-setup")
            .count()
    }

    /// Transient HKP by receiver family, with one retry each for the
    /// HKP value and the SRP password.
    #[test]
    fn transient_hkp_and_password_retries() {
        let lg = || {
            FakeReceiver::start(Config {
                transient_hkp: "3".into(),
                ..Config::default()
            })
        };
        // Legacy-preferring receiver, HKP 3 first: the plain exchange.
        let fake = lg();
        let mut c = connect_auth(
            fake.addr,
            &Identity::generate().unwrap(),
            Auth::Transient,
            true,
            IO_TIMEOUT,
        )
        .unwrap();
        get_info(&mut c.client).unwrap();
        assert_eq!(setups(&fake), 2);
        // Apple order against it: HKP 4 is rejected at M1, HKP 3 works.
        let fake = lg();
        let mut c =
            connect_with(fake.addr, &Identity::generate().unwrap(), Auth::Transient).unwrap();
        get_info(&mut c.client).unwrap();
        assert_eq!(setups(&fake), 3);
        // Empty transient password: 3939 fails at M4, the retry works.
        let fake = FakeReceiver::start(Config {
            transient_pin: String::new(),
            ..Config::default()
        });
        let mut c =
            connect_with(fake.addr, &Identity::generate().unwrap(), Auth::Transient).unwrap();
        get_info(&mut c.client).unwrap();
        assert_eq!(setups(&fake), 4);
        // Neither HKP accepted: an error after two M1 tries.
        let fake = FakeReceiver::start(Config {
            transient_hkp: "9".into(),
            ..Config::default()
        });
        let err =
            connect_with(fake.addr, &Identity::generate().unwrap(), Auth::Transient).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Auth, "{err}");
        assert_eq!(setups(&fake), 2);
    }

    /// `connect` picks HKP 3 first from the discovered features.
    #[test]
    fn connect_uses_discovered_family() {
        let fake = FakeReceiver::start(Config {
            transient_hkp: "3".into(),
            ..Config::default()
        });
        let mut dev = crate::net::device::tests::lan_devices()
            .into_iter()
            .find(|d| d.airplay.is_some())
            .unwrap();
        dev.airplay.as_mut().unwrap().txt.features = Some(1 << 7 | 1 << 26 | 1 << 48);
        let t = Target {
            addr: fake.addr,
            device: Some(dev),
        };
        let path = Storage::dir(temp_dir("pair-family"));
        let store = Store::open(&path).unwrap();
        assert!(legacy_preferring(&t));
        connect(&t, &store).unwrap();
        assert_eq!(setups(&fake), 2);
        assert!(!legacy_preferring(&target(&fake)));
    }

    #[test]
    fn unpaired_and_no_transient_says_pair() {
        let fake = FakeReceiver::start(Config {
            allow_transient: false,
            ..Config::default()
        });
        let path = Storage::dir(temp_dir("pair-required"));
        let store = Store::open(&path).unwrap();
        let err = connect(&target(&fake), &store).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Auth);
        assert_eq!(err.code(), Some("pairing-required"), "{err}");
    }

    #[test]
    fn forget_by_name_address_or_discovery() {
        let fake = FakeReceiver::start(Config::default());
        let path = Storage::dir(temp_dir("pair-forget"));
        let mut store = Store::open(&path).unwrap();
        pair_with(&target(&fake), &mut store, &Stop::new(), None, || {
            Ok("1234".into())
        })
        .unwrap();
        let no_browse = |_: &str| -> Result<Target> { panic!("should not browse") };
        let removed = forget(&mut store, "fake tv", no_browse).unwrap();
        assert_eq!(removed.len(), 1);
        assert!(Store::open(&path).unwrap().receivers.is_empty());

        pair_with(&target(&fake), &mut store, &Stop::new(), None, || {
            Ok("1234".into())
        })
        .unwrap();
        let ip = fake.addr.ip().to_string();
        assert_eq!(forget(&mut store, &ip, no_browse).unwrap().len(), 1);

        // Unknown name: falls back to discovery, then reports not found.
        let err = forget(&mut store, "Other", |_| Err(Error::not_found("x"))).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound);
    }

    #[test]
    fn repeated_verify_and_repair() {
        let fake = FakeReceiver::start(Config::default());
        let path = Storage::dir(temp_dir("pair-repeat"));
        let mut store = Store::open(&path).unwrap();
        pair_with(&target(&fake), &mut store, &Stop::new(), None, || {
            Ok("1234".into())
        })
        .unwrap();
        let mut secrets = Vec::new();
        for _ in 0..3 {
            let mut c = connect(&target(&fake), &store).unwrap();
            assert!(matches!(c.auth, Auth::Verified(_)));
            get_info(&mut c.client).unwrap();
            secrets.push(c.shared.secret().to_vec());
        }
        // Fresh ephemeral keys every time.
        assert_ne!(secrets[0], secrets[1]);
        // Pairing again replaces the record instead of adding one.
        pair_with(&target(&fake), &mut store, &Stop::new(), None, || {
            Ok("1234".into())
        })
        .unwrap();
        assert_eq!(Store::open(&path).unwrap().receivers.len(), 1);
    }

    #[test]
    fn verify_fails_when_receiver_forgot_us() {
        let fake = FakeReceiver::start(Config::default());
        let path = Storage::dir(temp_dir("pair-forgotten"));
        let mut store = Store::open(&path).unwrap();
        pair_with(&target(&fake), &mut store, &Stop::new(), None, || {
            Ok("1234".into())
        })
        .unwrap();
        fake.state.lock().unwrap().pairings.clear();
        let err = connect(&target(&fake), &store).unwrap_err();
        assert_eq!(err.code(), Some("pairing-required"), "{err}");
        assert!(err.message().contains("re-pair"), "{err}");

        // A stored key that does not match the receiver fails in M2.
        store.receivers[0].public_key = [1; 32];
        let err = connect(&target(&fake), &store).unwrap_err();
        assert_eq!(err.code(), Some("pairing-required"), "{err}");
    }

    /// The receiver has a new identity: its old pairing asks for a new
    /// one, which replaces it.
    #[test]
    fn pairs_again_after_a_receiver_reset() {
        let device = |fake: &FakeReceiver| {
            let mut t = target(fake);
            t.device = crate::net::device::tests::lan_devices()
                .into_iter()
                .find(|d| d.name == "Livingroom (2)");
            t
        };
        let mut store = Store::open(&Storage::memory()).unwrap();
        let old = FakeReceiver::start(Config {
            id: b"old".to_vec(),
            ..Config::default()
        });
        pair_with(
            &device(&old),
            &mut store,
            &Stop::new(),
            Some("1234"),
            || panic!(),
        )
        .unwrap();
        let reset = FakeReceiver::start(Config {
            id: b"new".to_vec(),
            seed: [8; 32],
            ..Config::default()
        });
        let t = device(&reset);
        let err = connect(&t, &store).unwrap_err();
        assert_eq!(err.code(), Some("pairing-required"), "{err}");
        pair_with(&t, &mut store, &Stop::new(), Some("1234"), || panic!()).unwrap();
        assert_eq!(store.receivers.len(), 1);
        assert!(matches!(
            connect(&t, &store).unwrap().auth,
            Auth::Verified(_)
        ));
    }

    /// The address of a paired receiver now belongs to another one.
    #[test]
    fn another_receivers_pairing_is_not_used() {
        let fake = FakeReceiver::start(Config::default());
        let mut dev = crate::net::device::tests::lan_devices().remove(0);
        dev.airplay.as_mut().unwrap().txt.flags = None;
        let mut store = Store::open(&Storage::memory()).unwrap();
        store.upsert(Receiver {
            id: b"other".to_vec(),
            public_key: [1; 32],
            name: "Bedroom TV".into(),
            device_id: Some("11:22:33:44:55:66".into()),
            addr: Some(fake.addr.to_string()),
            raw: false,
        });
        let t = Target {
            addr: fake.addr,
            device: Some(dev),
        };
        assert_eq!(connect(&t, &store).unwrap().auth, Auth::Transient);
    }

    #[test]
    fn a_moved_receiver_is_looked_up_once() {
        let device = crate::net::device::tests::lan_devices().remove(0);
        // At first it is taken where discovery found it.
        let wanted = Wanted::Device(Box::new(device.clone()));
        let found = resolve(&wanted).unwrap();
        assert_eq!(found.addr.ip(), device.addrs()[0]);
        assert_eq!(found.label(), wanted.to_string());

        let at = |port| Target {
            addr: ([127, 0, 0, 1], port).into(),
            device: Some(device.clone()),
        };
        let connect = |t: &Target| match t.addr.port() {
            2 => Ok(()),
            _ => Err(Error::not_found("x").with_code(UNREACHABLE)),
        };
        assert!(reach_with(&at(1), connect, |_| at(2)).is_ok());
        assert!(reach_with(&at(1), connect, |_| at(1)).is_err());
        assert!(reach_with(&at(1), connect, |_| at(3)).is_err());
        // Before that at the other port that it announces.
        let mut two = at(1);
        let device = two.device.as_mut().unwrap();
        let raop = device.airplay.clone().unwrap();
        device.raop.insert(raop).endpoint.port = 2;
        let port = |t: &Target| connect(t).map(|()| t.addr.port());
        assert_eq!(reach_with(&two, port, |_| panic!()).unwrap(), 2);
        // Not for other errors, and not for a plain address.
        let refuse = |_: &Target| Err::<(), _>(Error::auth("x"));
        assert!(reach_with(&at(1), refuse, |_| panic!()).is_err());
        let mut plain = at(1);
        plain.device = None;
        assert!(reach_with(&plain, connect, |_| panic!()).is_err());
    }
}

/// Hardware checks against a real receiver, run by hand (they use the
/// real credential store):
///
/// ```text
/// CRABPLAY_TEST_RECEIVER=192.168.1.34 cargo test hardware_pair -- --ignored --nocapture
/// CRABPLAY_TEST_RECEIVER=192.168.1.34 cargo test hardware_verify -- --ignored --nocapture
/// ```
#[cfg(test)]
mod hardware {
    use super::*;

    fn atv() -> Option<Target> {
        let addr = parse_addr(&std::env::var("CRABPLAY_TEST_RECEIVER").ok()?)?;
        crate::log::to_stderr(crate::log::Level::Trace);
        Some(Target { addr, device: None })
    }

    #[test]
    #[ignore]
    fn hardware_plain_info() {
        let Some(t) = atv() else { return };
        let mut c = open(t.addr).unwrap();
        let info = get_info(&mut c).unwrap();
        eprintln!("{info:#?}");
    }

    /// Interactive: reads the PIN shown on the TV from stdin.
    #[test]
    #[ignore]
    fn hardware_pair() {
        let Some(t) = atv() else { return };
        let mut store = Store::open(&crate::storage::Storage::default()).unwrap();
        let r = pair_with(&t, &mut store, &Stop::new(), None, || {
            eprint!("PIN: ");
            let mut line = String::new();
            std::io::stdin().read_line(&mut line).unwrap();
            Ok(line.trim().to_owned())
        })
        .unwrap();
        eprintln!("paired: {} ({})", r.name, r.id_display());
    }

    /// Pair-verify with the stored credentials, then `/info` over the
    /// encrypted channel; saves the body to `target/appletv-info-verified.bplist`
    /// (scrub it with `tests/fixtures/airplay/scrub_info.py` before committing).
    #[test]
    #[ignore]
    fn hardware_verify() {
        let Some(t) = atv() else { return };
        let store = Store::open(&crate::storage::Storage::default()).unwrap();
        let mut control = connect(&t, &store).unwrap();
        eprintln!(
            "verified with {} at {}",
            match &control.auth {
                Auth::Verified(r) => r.name.as_str(),
                Auth::Transient => "(transient)",
            },
            control.addr
        );
        let resp = control.client.request("GET", "/info", &[], None).unwrap();
        let out = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("appletv-info-verified.bplist");
        std::fs::write(&out, &resp.body).unwrap();
        let info = crate::airplay::info::Info::parse(&resp.body).unwrap();
        eprintln!("{info:#?}");
        eprintln!("saved {}", out.display());
    }
}
