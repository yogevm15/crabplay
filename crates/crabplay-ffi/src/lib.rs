//! JNI bindings of `crabplay-core` for the Android client
//! (`io.github.crabplay.Native`, which documents the methods).
//!
//! The Android app encodes H.264 itself (MediaCodec) and hands the access
//! units and PCM to a [`Stream`]; this library does discovery, pairing
//! and the session with the receiver.
//!
//! Java holds streams as ids into a [`Table`], so a call that comes after the
//! stream is gone (a thread that ends late) does nothing. Failures throw
//! `CodedException` with a stable code, which the app has words for.

mod file;

use std::collections::BTreeMap;
use std::error::Error;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use crabplay_core::events::{ConnectedEvent, EndReason, ReceiverState};
use crabplay_core::{
    ConfigFormat, Device, DirectGroup, DirectLink, DirectPeer, Discovery, ErrorKind, Event, Kind,
    Need, Options, Picture, Protocol, Remote, SessionState, Stopper, Storage, Stream, H264,
};
use jni::objects::{
    GlobalRef, JByteBuffer, JClass, JObject, JObjectArray, JShortArray, JString, JThrowable, JValue,
};
use jni::sys::{jboolean, jint, jintArray, jlong, jlongArray, jobject, jobjectArray, jstring};
use jni::{JNIEnv, JavaVM};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// Where pairing credentials live (the app's files directory).
static STORAGE_DIR: OnceLock<PathBuf> = OnceLock::new();

fn options() -> Options {
    match STORAGE_DIR.get() {
        Some(d) => Options::new().storage(Storage::dir(d.clone())),
        None => Options::new(),
    }
}

/// Runs a method's body; an error becomes an exception and the method
/// returns `failed`, which Java then ignores.
fn throwing<T>(env: &mut JNIEnv, failed: T, body: impl FnOnce(&mut JNIEnv) -> Result<T>) -> T {
    body(env).unwrap_or_else(|e| {
        // A failed JNI call may have thrown already.
        if !env.exception_check().unwrap_or(false) {
            let _ = throw(env, &*e);
        }
        failed
    })
}

fn throw(env: &mut JNIEnv, e: &(dyn Error + 'static)) -> jni::errors::Result<()> {
    let code = env.new_string(code(e))?;
    let message = env.new_string(e.to_string())?;
    let exception = env.new_object(
        "io/github/crabplay/CodedException",
        "(Ljava/lang/String;Ljava/lang/String;)V",
        &[JValue::Object(&code), JValue::Object(&message)],
    )?;
    env.throw(JThrowable::from(exception))
}

/// What the app tells errors apart by: the core's own code, or a coarse one.
fn code(e: &(dyn Error + 'static)) -> &'static str {
    let Some(e) = e.downcast_ref::<crabplay_core::Error>() else {
        return "other";
    };
    e.code().unwrap_or(match e.kind() {
        ErrorKind::Io | ErrorKind::Closed | ErrorKind::Timeout => "connection-lost",
        ErrorKind::Unsupported => "unsupported",
        _ => "other",
    })
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The objects Java holds, by id. Ids are never reused.
struct Table<T> {
    next: AtomicI64,
    items: Mutex<BTreeMap<jlong, Arc<T>>>,
}

impl<T> Table<T> {
    const fn new() -> Table<T> {
        Table {
            next: AtomicI64::new(1),
            items: Mutex::new(BTreeMap::new()),
        }
    }

    fn add(&self, item: T) -> jlong {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        lock(&self.items).insert(id, Arc::new(item));
        id
    }

    fn get(&self, id: jlong) -> Option<Arc<T>> {
        lock(&self.items).get(&id).cloned()
    }

    fn remove(&self, id: jlong) -> Option<Arc<T>> {
        lock(&self.items).remove(&id)
    }
}

static STREAMS: Table<Live> = Table::new();

// ---------------------------------------------------------------------------
// Setup

#[no_mangle]
pub extern "system" fn Java_io_github_crabplay_Native_init(
    mut env: JNIEnv,
    _: JClass,
    files_dir: JString,
) {
    throwing(&mut env, (), |env| {
        let dir: String = env.get_string(&files_dir)?.into();
        let _ = STORAGE_DIR.set(PathBuf::from(dir));
        #[cfg(target_os = "android")]
        let _ = crabplay_core::log::set_logger(crabplay_core::log::Level::Info, |r| {
            logcat::write(r.level, &format!("{}: {}", r.module, r.message));
        });
        Ok(())
    });
}

#[cfg(target_os = "android")]
mod logcat {
    use std::ffi::CString;
    use std::os::raw::{c_char, c_int};

    #[link(name = "log")]
    extern "C" {
        fn __android_log_write(prio: c_int, tag: *const c_char, text: *const c_char) -> c_int;
    }

    pub fn write(level: crabplay_core::log::Level, line: &str) {
        use crabplay_core::log::Level;
        // android/log.h priorities.
        let prio = match level {
            Level::Error => 6,
            Level::Warn => 5,
            Level::Info => 4,
            Level::Debug => 3,
            Level::Trace => 2,
        };
        let (Ok(tag), Ok(text)) = (
            CString::new("crabplay"),
            CString::new(line.replace('\0', " ")),
        ) else {
            return;
        };
        // SAFETY: both are valid NUL-terminated strings for the call.
        unsafe {
            __android_log_write(prio, tag.as_ptr(), text.as_ptr());
        }
    }
}

// ---------------------------------------------------------------------------
// Discovery

/// Browses while the app looks for receivers; paused in between.
static DISCOVERY: Mutex<Option<Discovery>> = Mutex::new(None);

#[no_mangle]
pub extern "system" fn Java_io_github_crabplay_Native_discover(
    mut env: JNIEnv,
    _: JClass,
    on: jboolean,
) {
    throwing(&mut env, (), |_| {
        let mut discovery = lock(&DISCOVERY);
        match &*discovery {
            Some(d) if on != 0 => d.resume(),
            Some(d) => d.pause(),
            None if on != 0 => *discovery = Some(Discovery::start(&options())?),
            None => {}
        }
        Ok(())
    });
}

#[no_mangle]
pub extern "system" fn Java_io_github_crabplay_Native_forgetReceivers(_: JNIEnv, _: JClass) {
    *lock(&DISCOVERY) = None;
}

#[no_mangle]
pub extern "system" fn Java_io_github_crabplay_Native_directPeers(
    mut env: JNIEnv,
    _: JClass,
    names: JObjectArray,
    macs: JObjectArray,
) {
    throwing(&mut env, (), |env| {
        let mut peers = Vec::new();
        for i in 0..env.get_array_length(&names)? {
            // Frees what it makes for each.
            env.with_local_frame(4, |env| -> Result<()> {
                let name = JString::from(env.get_object_array_element(&names, i)?);
                let mac = JString::from(env.get_object_array_element(&macs, i)?);
                let (name, mac): (String, String) =
                    (env.get_string(&name)?.into(), env.get_string(&mac)?.into());
                peers.extend(DirectPeer::new(&name, &mac));
                Ok(())
            })?;
        }
        if let Some(discovery) = &*lock(&DISCOVERY) {
            discovery.set_direct(peers);
        }
        Ok(())
    });
}

fn devices() -> Vec<Device> {
    let discovery = lock(&DISCOVERY);
    discovery
        .as_ref()
        .map(Discovery::devices)
        .unwrap_or_default()
}

/// In the order of Kotlin's `Kind`.
const KINDS: [Kind; 3] = [Kind::Screen, Kind::Video, Kind::Audio];

/// A Kotlin `Receiver`.
fn receiver<'local>(env: &mut JNIEnv<'local>, d: &Device) -> Result<JObject<'local>> {
    let protocols = KINDS.map(|kind| {
        let names = d.protocols(kind).into_iter().map(Protocol::as_str);
        names.collect::<Vec<_>>().join(",")
    });
    let needs = KINDS.map(|kind| match d.needs(kind) {
        Some(Need::Pin) => "pin",
        Some(Need::Password) => "password",
        Some(Need::WifiDirect) => "wifi-direct",
        None => "",
    });
    let (id, name) = (env.new_string(d.id())?, env.new_string(&d.name)?);
    let others = strings(env, &d.ids()[1..])?;
    let (protocols, needs) = (strings(env, &protocols)?, strings(env, &needs)?);
    let chosen = env.new_string(d.chosen().map_or("", Protocol::as_str))?;
    let receiver = env.call_static_method(
        "io/github/crabplay/Receiver",
        "of",
        "(Ljava/lang/String;Ljava/lang/String;[Ljava/lang/String;[Ljava/lang/String;\
         [Ljava/lang/String;Ljava/lang/String;)Lio/github/crabplay/Receiver;",
        &[
            JValue::Object(&id),
            JValue::Object(&name),
            JValue::Object(&others),
            JValue::Object(&protocols),
            JValue::Object(&needs),
            JValue::Object(&chosen),
        ],
    )?;
    Ok(receiver.l()?)
}

/// A Java array of `texts`.
fn strings<'local>(
    env: &mut JNIEnv<'local>,
    texts: &[impl AsRef<str>],
) -> Result<JObjectArray<'local>> {
    let array = env.new_object_array(texts.len() as i32, "java/lang/String", JObject::null())?;
    for (i, text) in texts.iter().enumerate() {
        let text = env.new_string(text)?;
        env.set_object_array_element(&array, i as i32, text)?;
    }
    Ok(array)
}

#[no_mangle]
pub extern "system" fn Java_io_github_crabplay_Native_receivers(
    mut env: JNIEnv,
    _: JClass,
) -> jobjectArray {
    throwing(&mut env, std::ptr::null_mut(), |env| {
        let mut found = devices();
        found.retain(|d| KINDS.iter().any(|kind| !d.protocols(*kind).is_empty()));
        let class = "io/github/crabplay/Receiver";
        let array = env.new_object_array(found.len() as i32, class, JObject::null())?;
        for (i, d) in found.iter().enumerate() {
            // Frees what it makes for each.
            env.with_local_frame(32, |env| -> Result<()> {
                let receiver = receiver(env, d)?;
                Ok(env.set_object_array_element(&array, i as i32, receiver)?)
            })?;
        }
        Ok(array.into_raw())
    })
}

#[no_mangle]
pub extern "system" fn Java_io_github_crabplay_Native_choose(
    mut env: JNIEnv,
    _: JClass,
    receiver: JString,
    protocol: JString,
) {
    throwing(&mut env, (), |env| {
        let id: String = env.get_string(&receiver)?.into();
        let protocol = match protocol.is_null() {
            true => None,
            false => {
                let name: String = env.get_string(&protocol)?.into();
                Some(Protocol::from_name(&name).ok_or("an unknown protocol")?)
            }
        };
        crabplay_core::choose_protocol(&device(&id)?, protocol, &options())?;
        Ok(())
    });
}

#[no_mangle]
pub extern "system" fn Java_io_github_crabplay_Native_probe(
    mut env: JNIEnv,
    _: JClass,
    address: JString,
) -> jobject {
    throwing(&mut env, std::ptr::null_mut(), |env| {
        let address: String = env.get_string(&address)?.into();
        let device = crabplay_core::probe(&address, &options())?;
        Ok(receiver(env, &device)?.into_raw())
    })
}

/// The receiver with this id, or at this address, which is asked what it is.
fn device(receiver: &str) -> crabplay_core::Result<Device> {
    match devices().into_iter().find(|d| d.is(receiver)) {
        Some(device) => Ok(device),
        None => crabplay_core::probe(receiver, &options()),
    }
}

/// The options to reach the receiver with this id, or at this address.
fn options_to(receiver: String) -> Options {
    match devices().iter().find(|d| d.is(&receiver)) {
        Some(d) => options().to_device(d),
        None => options().to(receiver),
    }
}

// ---------------------------------------------------------------------------
// Streaming

/// A stream Java holds.
#[derive(Default)]
struct Live {
    /// `None` until it is connected and once it is ending.
    stream: Mutex<Option<Stream>>,
    /// Stops it at any time, also while it connects or plays out its end.
    stopper: Stopper,
    /// For a file that the receiver plays by itself.
    remote: Remote,
    /// The receiver ended such a file.
    left: AtomicBool,
    /// The receiver could not fetch such a file: how to send it a picture
    /// instead.
    other: Mutex<Option<Device>>,
    /// How many milliseconds later than others the receiver shows the picture.
    behind: Arc<AtomicI64>,
    /// How the receiver was reached that plays such a file.
    protocol: Arc<OnceLock<Protocol>>,
}

/// Notes in `protocol` how the receiver was reached; there is only one.
fn note(protocol: &OnceLock<Protocol>, connected: &ConnectedEvent) {
    if let Some(receiver) = connected.receivers.first() {
        let _ = protocol.set(receiver.protocol);
    }
}

/// Runs `f` on the stream while it is connected.
fn with_stream<R>(id: jlong, f: impl FnOnce(&mut Stream) -> R) -> Option<R> {
    let live = STREAMS.get(id)?;
    let mut stream = lock(&live.stream);
    stream.as_mut().map(f)
}

#[no_mangle]
pub extern "system" fn Java_io_github_crabplay_Native_streamNew(_: JNIEnv, _: JClass) -> jlong {
    STREAMS.add(Live::default())
}

#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub extern "system" fn Java_io_github_crabplay_Native_streamConnect(
    mut env: JNIEnv,
    _: JClass,
    id: jlong,
    receiver: JString,
    width: jint,
    height: jint,
    fps: jint,
    latency_ms: jint,
    audio_rate: jint,
    audio_channels: jint,
    pin: JObject,
    link: JObject,
) -> jintArray {
    throwing(&mut env, std::ptr::null_mut(), |env| {
        let live = STREAMS.get(id).ok_or("the stream has ended")?;
        let (pin, tv) = (Kotlin::new(env, &pin)?, Kotlin::new(env, &pin)?);
        let link = Kotlin::new(env, &link)?;
        let behind = live.behind.clone();
        let (width, height) = (u32::try_from(width)?, u32::try_from(height)?);
        let o = match &*lock(&live.other) {
            Some(device) => options().to_device(device),
            None => options_to(env.get_string(&receiver)?.into()),
        };
        let mut o = o
            .h264(width, height, u32::try_from(fps)?)
            // The user chose it: all that the receiver decodes will do.
            .size(width, height)
            .stopper(live.stopper.clone())
            .direct(link)
            // What Kotlin throws there reaches the caller of this method.
            .on_pin(move |_| ask_pin(&pin).unwrap_or_default())
            .on_event(move |event| match event {
                Event::Behind(b) => behind.store(b.by.as_millis() as i64, Ordering::Relaxed),
                Event::Receiver(r) if r.state == ReceiverState::Asks => {
                    let _ =
                        tv.call(|env| Ok(env.call_method(&tv.object, "asks", "()V", &[])?.v()?));
                }
                _ => {}
            });
        if latency_ms > 0 {
            o = o.latency(Duration::from_millis(latency_ms as u64));
        }
        o = if audio_rate > 0 {
            o.audio(audio_rate as u32, u8::try_from(audio_channels)?)
        } else {
            o.no_audio()
        };
        let stream = crabplay_core::stream(o)?;
        let connected = stream.connected().ok_or("it is not connected")?;
        let picture = connected.picture.ok_or("no picture is wanted")?;
        *lock(&live.stream) = Some(stream);
        let array = env.new_int_array(5)?;
        env.set_int_array_region(&array, 0, &numbers(&picture))?;
        Ok(array.into_raw())
    })
}

/// Width, height, pictures a second, 1 for no more than Constrained Baseline,
/// and the highest bitrate in kbit/s (0: any).
fn numbers(p: &Picture) -> [jint; 5] {
    let max_kbps = p.max_kbps.unwrap_or(0);
    [p.width, p.height, p.fps, p.baseline.into(), max_kbps].map(|n| n as jint)
}

/// Calls Kotlin's `PinSource.ask()`, which waits for the user; `None`: gave up.
fn ask_pin(source: &Kotlin) -> Result<Option<String>> {
    let mut env = source.vm.attach_current_thread()?;
    let pin = env
        .call_method(&source.object, "ask", "()Ljava/lang/String;", &[])?
        .l()?;
    if pin.is_null() {
        return Ok(None);
    }
    Ok(Some(env.get_string(&JString::from(pin))?.into()))
}

/// An object of the app that the core calls.
struct Kotlin {
    vm: JavaVM,
    object: GlobalRef,
}

/// The codes of the exceptions that `DirectLink.open` throws.
const LINK_CODES: [&str; 8] = [
    "stopped",
    "wifi-off",
    "needs-permission",
    "location-off",
    "needs-shizuku",
    "needs-android-14",
    "direct-busy",
    "direct-failed",
];

impl DirectLink for Kotlin {
    fn open(
        &self,
        mac: &str,
        port: u16,
        // Kotlin's session knows it by itself.
        _: &dyn Fn() -> bool,
    ) -> crabplay_core::Result<DirectGroup> {
        self.call(|env| {
            let mac = env.new_string(mac)?;
            let arguments = [JValue::Object(&mac), JValue::Int(port.into())];
            let signature = "(Ljava/lang/String;I)Lio/github/crabplay/DirectGroup;";
            let group = env.call_method(&self.object, "open", signature, &arguments)?;
            let group = group.l()?;
            let address = text(env, &group, "getAddress")?;
            let mhz = env.call_method(&group, "getMhz", "()I", &[])?.i()?;
            Ok(DirectGroup {
                address: address.parse()?,
                mhz: u32::try_from(mhz).ok().filter(|mhz| *mhz > 0),
            })
        })
    }

    fn close(&self) {
        // Whatever Kotlin throws, there is nothing left to do.
        let _ = self.call(|env| Ok(env.call_method(&self.object, "close", "()V", &[])?.v()?));
    }
}

impl Kotlin {
    fn new(env: &JNIEnv, object: &JObject) -> Result<Kotlin> {
        Ok(Kotlin {
            vm: env.get_java_vm()?,
            object: env.new_global_ref(object)?,
        })
    }

    /// Runs `f`, on a thread of the core. What Kotlin throws there becomes the
    /// error.
    fn call<T>(&self, f: impl FnOnce(&mut JNIEnv) -> Result<T>) -> crabplay_core::Result<T> {
        let other = |message| crabplay_core::Error::new(ErrorKind::Unsupported, message);
        let mut env = self
            .vm
            .attach_current_thread()
            .map_err(|e| other(e.to_string()))?;
        let mut thrown = None;
        let result = env.with_local_frame(16, |env| {
            f(env).inspect_err(|_| thrown = take_exception(env))
        });
        result.map_err(|e| match thrown {
            Some((Some(code), message)) => other(message).with_code(code),
            Some((None, message)) => other(message),
            None => other(e.to_string()),
        })
    }
}

/// What `object.method()` returns, a string.
fn text(env: &mut JNIEnv, object: &JObject, method: &str) -> Result<String> {
    let text = env.call_method(object, method, "()Ljava/lang/String;", &[])?;
    Ok(env.get_string(&JString::from(text.l()?))?.into())
}

/// Clears the exception that Kotlin threw, or no other JNI call would work.
/// Returns its code, if it is one of [`LINK_CODES`], and what it says.
fn take_exception(env: &mut JNIEnv) -> Option<(Option<&'static str>, String)> {
    if !env.exception_check().ok()? {
        return None;
    }
    let exception = env.exception_occurred().ok()?;
    env.exception_clear().ok()?;
    let mut read = |method| {
        let text = text(env, &exception, method);
        if text.is_err() {
            // Other exceptions have no code, which is one more.
            let _ = env.exception_clear();
        }
        text.ok()
    };
    let code = read("getCode");
    let message = read("getMessage").or_else(|| read("toString"));
    let code = code.and_then(|code| LINK_CODES.into_iter().find(|known| *known == code));
    Some((code, message.unwrap_or_default()))
}

/// Whether the connection to the receiver is lost and being restored.
fn is_lost(s: &Stream) -> bool {
    s.receivers().iter().any(|r| r.lost)
}

#[no_mangle]
pub extern "system" fn Java_io_github_crabplay_Native_streamReady(
    _: JNIEnv,
    _: JClass,
    id: jlong,
) -> jboolean {
    with_stream(id, |s| s.started().is_some() && !is_lost(s))
        .unwrap_or(false)
        .into()
}

#[no_mangle]
pub extern "system" fn Java_io_github_crabplay_Native_streamProtocol(
    mut env: JNIEnv,
    _: JClass,
    id: jlong,
) -> jstring {
    throwing(&mut env, std::ptr::null_mut(), |env| {
        // It may turn out that the picture has to go another way.
        let connected = with_stream(id, |s| s.connected()).flatten();
        let protocol = connected
            .and_then(|c| Some(c.receivers.first()?.protocol))
            .or_else(|| STREAMS.get(id)?.protocol.get().copied());
        match protocol {
            Some(protocol) => Ok(env.new_string(protocol.as_str())?.into_raw()),
            None => Ok(std::ptr::null_mut()),
        }
    })
}

/// The bytes of a direct buffer that `offset` and `size` select.
fn direct<'a>(
    env: &mut JNIEnv,
    buf: &'a JByteBuffer,
    offset: jint,
    size: jint,
) -> Result<&'a [u8]> {
    let ptr = env.get_direct_buffer_address(buf)?;
    let capacity = env.get_direct_buffer_capacity(buf)?;
    let (offset, size) = (usize::try_from(offset)?, usize::try_from(size)?);
    if offset + size > capacity {
        return Err("the range is outside the buffer".into());
    }
    // SAFETY: `buf` is a direct buffer of `capacity` bytes that Java keeps
    // alive, and does not write to, during this native call.
    Ok(unsafe { std::slice::from_raw_parts(ptr.add(offset), size) })
}

#[no_mangle]
pub extern "system" fn Java_io_github_crabplay_Native_streamConfig(
    mut env: JNIEnv,
    _: JClass,
    id: jlong,
    buf: JByteBuffer,
    offset: jint,
    size: jint,
) {
    throwing(&mut env, (), |env| {
        let config = direct(env, &buf, offset, size)?;
        with_stream(id, |s| s.write_h264_config(config, ConfigFormat::AnnexB)).transpose()?;
        Ok(())
    });
}

#[no_mangle]
pub extern "system" fn Java_io_github_crabplay_Native_streamVideo(
    mut env: JNIEnv,
    _: JClass,
    id: jlong,
    buf: JByteBuffer,
    offset: jint,
    size: jint,
    pts_us: jlong,
    keyframe: jboolean,
) {
    throwing(&mut env, (), |env| {
        let au = direct(env, &buf, offset, size)?;
        let h264 = H264::new(micros(pts_us), keyframe != 0, true);
        // A frame the session has no room for is dropped; the stream then
        // asks for a keyframe.
        let _ = with_stream(id, |s| s.write_h264(au, h264)).transpose()?;
        Ok(())
    });
}

#[no_mangle]
pub extern "system" fn Java_io_github_crabplay_Native_streamAudio(
    mut env: JNIEnv,
    _: JClass,
    id: jlong,
    pcm: JShortArray,
    samples: jint,
    pts_us: jlong,
) {
    throwing(&mut env, (), |env| {
        let mut buf = vec![0i16; usize::try_from(samples)?];
        env.get_short_array_region(&pcm, 0, &mut buf)?;
        with_stream(id, |s| s.write_audio(&buf, micros(pts_us))).transpose()?;
        Ok(())
    });
}

fn micros(us: jlong) -> Duration {
    Duration::from_micros(us.max(0) as u64)
}

#[no_mangle]
pub extern "system" fn Java_io_github_crabplay_Native_streamWantsKeyframe(
    _: JNIEnv,
    _: JClass,
    id: jlong,
) -> jboolean {
    with_stream(id, |s| s.take_keyframe_request())
        .unwrap_or(false)
        .into()
}

#[no_mangle]
pub extern "system" fn Java_io_github_crabplay_Native_streamStats(
    mut env: JNIEnv,
    _: JClass,
    id: jlong,
) -> jlongArray {
    throwing(&mut env, std::ptr::null_mut(), |env| {
        let Some(live) = STREAMS.get(id) else {
            return Ok(std::ptr::null_mut());
        };
        let Some(stats) = lock(&live.stream).as_ref().and_then(stats) else {
            return Ok(std::ptr::null_mut());
        };
        let behind = live.behind.load(Ordering::Relaxed);
        let array = env.new_long_array(stats.len() as i32 + 1)?;
        env.set_long_array_region(&array, 0, &stats)?;
        env.set_long_array_region(&array, stats.len() as i32, &[behind])?;
        Ok(array.into_raw())
    })
}

/// The numbers of `Native.streamStats`, but how far the receiver is behind;
/// `None` when the session is over.
fn stats(s: &Stream) -> Option<[jlong; 6]> {
    if s.state() == SessionState::Ended {
        return None;
    }
    let stats = s.stats().unwrap_or_default();
    let (sent, bytes, dropped) = stats.receivers.first().map_or((0, 0, 0), |r| {
        (r.video_sent, r.video_bytes_sent, r.video_dropped)
    });
    let missed = stats.shown.map_or(0, |at| at.elapsed().as_millis() as u64);
    let lost = is_lost(s).into();
    let numbers = [stats.elapsed_ms, sent, bytes, dropped, lost, missed];
    Some(numbers.map(|n| n as jlong))
}

#[no_mangle]
pub extern "system" fn Java_io_github_crabplay_Native_streamStop(_: JNIEnv, _: JClass, id: jlong) {
    if let Some(live) = STREAMS.get(id) {
        live.stopper.stop();
    }
}

#[no_mangle]
pub extern "system" fn Java_io_github_crabplay_Native_streamEnd(
    mut env: JNIEnv,
    _: JClass,
    id: jlong,
) -> jboolean {
    throwing(&mut env, 0, |_| {
        let Some(live) = STREAMS.get(id) else {
            return Ok(0);
        };
        // The id stays valid meanwhile, so that streamStop can cut it short.
        let stream = lock(&live.stream).take();
        let end = stream.map(Stream::finish).transpose();
        STREAMS.remove(id);
        let gone = end?.is_some_and(|e| e.reason == EndReason::ReceiversGone)
            || live.left.load(Ordering::Relaxed);
        Ok(gone.into())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_calls_find_nothing() {
        let table = Table::new();
        let a = table.add("a");
        let held = table.get(a).unwrap();
        assert!(table.remove(a).is_some());
        // The one who still holds it can go on.
        assert_eq!(*held, "a");
        assert!(table.get(a).is_none());
        assert!(table.remove(a).is_none());
        // Its id does not come back for the next object.
        let b = table.add("b");
        assert_ne!(a, b);
        assert!(table.get(a).is_none());
    }

    #[test]
    fn errors_have_codes() {
        let e = |kind| crabplay_core::Error::new(kind, "x");
        assert_eq!(
            code(&e(ErrorKind::Io).with_code("unreachable")),
            "unreachable"
        );
        assert_eq!(code(&e(ErrorKind::Timeout)), "connection-lost");
        assert_eq!(code(&e(ErrorKind::Unsupported)), "unsupported");
        assert_eq!(code(&e(ErrorKind::Crypto)), "other");
        assert_eq!(code(&std::fmt::Error), "other");
    }
}
