//! JNI bindings of `crabplay-core` for the Android client
//! (`io.github.crabplay.Native`, which documents the methods).
//!
//! The Android app encodes H.264 itself (MediaCodec) and hands the access
//! units and PCM to a [`Stream`]; this library does discovery, pairing
//! and the AirPlay session.
//!
//! Java holds streams as ids into a [`Table`], so a call that comes after the
//! stream is gone (a thread that ends late) does nothing. Failures throw
//! `CodedException` with a stable code, which the app has words for.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::error::Error;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use crabplay_core::events::{EndReason, ReceiverState};
use crabplay_core::{
    ConfigFormat, Device, Discovery, ErrorKind, Options, SessionState, Stopper, Storage, Stream,
    H264,
};
use jni::objects::{
    GlobalRef, JByteBuffer, JClass, JObject, JShortArray, JString, JThrowable, JValue,
};
use jni::sys::{jboolean, jint, jlong, jlongArray, jobjectArray};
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

/// The receivers found so far that take pictures.
fn screens() -> Vec<Device> {
    let mut found = lock(&DISCOVERY)
        .as_ref()
        .map(Discovery::devices)
        .unwrap_or_default();
    found.retain(Device::plays_video);
    found
}

/// The name of its service, which no two receivers on a network share; a
/// device id can be that of the computer two programs run on.
fn id(d: &Device) -> &str {
    d.airplay.as_ref().map_or("", |a| &a.endpoint.instance)
}

/// Whether the TV will show a PIN, and whether it wants a password.
fn asks_for(d: &Device) -> (bool, bool) {
    let paired = d.paired() == Some(true);
    d.airplay
        .as_ref()
        .map_or((false, false), |a| (a.pin && !paired, a.password))
}

#[no_mangle]
pub extern "system" fn Java_io_github_crabplay_Native_receivers(
    mut env: JNIEnv,
    _: JClass,
) -> jobjectArray {
    throwing(&mut env, std::ptr::null_mut(), |env| {
        let found = screens();
        let class = env.find_class("io/github/crabplay/Receiver")?;
        let array = env.new_object_array(found.len() as i32, &class, JObject::null())?;
        for (i, d) in found.iter().enumerate() {
            let (pin, password) = asks_for(d);
            let (id, name) = (env.new_string(id(d))?, env.new_string(&d.name)?);
            let receiver = env.new_object(
                &class,
                "(Ljava/lang/String;Ljava/lang/String;ZZ)V",
                &[
                    JValue::Object(&id),
                    JValue::Object(&name),
                    pin.into(),
                    password.into(),
                ],
            )?;
            env.set_object_array_element(&array, i as i32, &receiver)?;
            for local in [receiver, id.into(), name.into()] {
                env.delete_local_ref(local)?;
            }
        }
        Ok(array.into_raw())
    })
}

/// The options to reach the receiver with this [`id`], or at this address.
fn options_to(receiver: String) -> Options {
    match screens().iter().find(|d| id(d) == receiver) {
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
) {
    throwing(&mut env, (), |env| {
        let Some(live) = STREAMS.get(id) else {
            return Ok(());
        };
        let (vm, pin) = (env.get_java_vm()?, env.new_global_ref(pin)?);
        let mut o = options_to(env.get_string(&receiver)?.into())
            .h264(
                u32::try_from(width)?,
                u32::try_from(height)?,
                u32::try_from(fps)?,
            )
            .stopper(live.stopper.clone())
            // What Kotlin throws there reaches the caller of this method.
            .on_pin(move |_| ask_pin(&vm, &pin).unwrap_or_default());
        if latency_ms > 0 {
            o = o.latency(Duration::from_millis(latency_ms as u64));
        }
        o = if audio_rate > 0 {
            o.audio(audio_rate as u32, u8::try_from(audio_channels)?)
        } else {
            o.no_audio()
        };
        *lock(&live.stream) = Some(crabplay_core::stream(o)?);
        Ok(())
    });
}

/// Calls Kotlin's `PinSource.ask()`, which waits for the user; `None`: gave up.
fn ask_pin(vm: &JavaVM, source: &GlobalRef) -> Result<Option<String>> {
    let mut env = vm.attach_current_thread()?;
    let pin = env
        .call_method(source, "ask", "()Ljava/lang/String;", &[])?
        .l()?;
    if pin.is_null() {
        return Ok(None);
    }
    Ok(Some(env.get_string(&JString::from(pin))?.into()))
}

#[no_mangle]
pub extern "system" fn Java_io_github_crabplay_Native_streamStarted(
    _: JNIEnv,
    _: JClass,
    id: jlong,
) -> jboolean {
    with_stream(id, |s| s.started().is_some())
        .unwrap_or(false)
        .into()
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
        let _ = with_stream(id, |s| s.write_h264(&padded(au), h264)).transpose()?;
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

/// A picture without changes takes a few bytes only. UxPlay decrypts it wrong
/// if that is less than an AES block, and everything after it, too; so such a
/// picture gets an SEI message of nothing but padding.
fn padded(au: &[u8]) -> Cow<'_, [u8]> {
    const PADDING: [u8; 16] = [
        0, 0, 0, 1, 6, 3, 8, 255, 255, 255, 255, 255, 255, 255, 255, 0x80,
    ];
    if au.len() >= 32 {
        return Cow::Borrowed(au);
    }
    Cow::Owned([&PADDING[..], au].concat())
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
        let Some(stats) = with_stream(id, |s| stats(s)).flatten() else {
            return Ok(std::ptr::null_mut());
        };
        let array = env.new_long_array(stats.len() as i32)?;
        env.set_long_array_region(&array, 0, &stats)?;
        Ok(array.into_raw())
    })
}

/// Milliseconds, pictures sent, their bytes, pictures dropped, and 1 while
/// reconnecting; `None` when the session is over.
fn stats(s: &Stream) -> Option<[jlong; 5]> {
    if s.state() == SessionState::Ended {
        return None;
    }
    let lost = s.receivers().iter().any(|r| r.state == ReceiverState::Lost);
    let stats = s.stats().unwrap_or_default();
    let (sent, bytes, dropped) = stats.receivers.first().map_or((0, 0, 0), |r| {
        (r.video_sent, r.video_bytes_sent, r.video_dropped)
    });
    let numbers = [stats.elapsed_ms, sent, bytes, dropped, lost.into()];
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
        let gone = end?.is_some_and(|e| e.reason == EndReason::ReceiversGone);
        Ok(gone.into())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_picture_is_shorter_than_an_aes_block() {
        let still = [0, 0, 0, 1, 0x41, 0x9a, 0x02, 0x04];
        let sent = padded(&still);
        assert!(sent.len() >= 16 && sent.ends_with(&still));
        assert_eq!(*padded(&[7; 32]), [7; 32]);
    }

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
