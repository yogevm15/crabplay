//! JNI bindings of `crabplay-core` for the Android client
//! (`io.github.crabplay.Native`).
//!
//! The Android app encodes H.264 itself (MediaCodec: the screen through
//! MediaProjection, files decoded and re-encoded) and hands the access
//! units and PCM to a [`Stream`]; this library does discovery, pairing
//! and the AirPlay session.
//!
//! Handles are `Box` pointers passed to Java as `long`; every `*Free` /
//! `streamStop` releases one. Methods that block (discovery, connecting)
//! must be called off the UI thread. Failures throw `RuntimeException`.

use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use crabplay_core::{
    AudioWriter, ConfigFormat, Options, Pairing, PairingState, Storage, Stream, H264,
};
use jni::objects::{JByteBuffer, JClass, JShortArray, JString};
use jni::sys::{jboolean, jint, jlong, jobjectArray, jstring, JNI_FALSE, JNI_TRUE};
use jni::JNIEnv;

/// Where pairing credentials live (the app's files directory).
static STORAGE_DIR: OnceLock<PathBuf> = OnceLock::new();

fn options() -> Options {
    let mut o = Options::new();
    if let Some(d) = STORAGE_DIR.get() {
        o = o.storage(Storage::dir(d.clone()));
    }
    o
}

fn throw(env: &mut JNIEnv, msg: impl AsRef<str>) {
    let _ = env.throw_new("java/lang/RuntimeException", msg.as_ref());
}

fn string(env: &mut JNIEnv, s: &JString) -> Option<String> {
    env.get_string(s).ok().map(|s| s.into())
}

fn jstr(env: &mut JNIEnv, s: &str) -> jstring {
    env.new_string(s)
        .map(|s| s.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

// ---------------------------------------------------------------------------
// Setup

/// `static native void init(String filesDir)`: storage for pairing
/// credentials and logging to logcat (tag `airplay`).
#[no_mangle]
pub extern "system" fn Java_io_github_crabplay_Native_init(
    mut env: JNIEnv,
    _: JClass,
    files_dir: JString,
) {
    if let Some(dir) = string(&mut env, &files_dir) {
        let _ = STORAGE_DIR.set(PathBuf::from(dir));
    }
    #[cfg(target_os = "android")]
    let _ = crabplay_core::log::set_logger(crabplay_core::log::Level::Info, |r| {
        logcat::write(r.level, &format!("{}: {}", r.module, r.message));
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
            CString::new("airplay"),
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

/// `static native String[] discover(int timeoutMs)`: the AirPlay receivers
/// on the network (names). Blocks for `timeoutMs`.
#[no_mangle]
pub extern "system" fn Java_io_github_crabplay_Native_discover(
    mut env: JNIEnv,
    _: JClass,
    timeout_ms: jint,
) -> jobjectArray {
    let found = match crabplay_core::discover_with(
        &options(),
        Duration::from_millis(timeout_ms.max(100) as u64),
    ) {
        Ok(d) => d,
        Err(e) => {
            throw(&mut env, e.to_string());
            return std::ptr::null_mut();
        }
    };
    let mut names: Vec<String> = found
        .into_iter()
        .filter(|d| d.airplay.is_some())
        .map(|d| d.name)
        .collect();
    names.sort();
    names.dedup();
    let Ok(arr) = env.new_object_array(
        names.len() as i32,
        "java/lang/String",
        jni::objects::JObject::null(),
    ) else {
        return std::ptr::null_mut();
    };
    for (i, n) in names.iter().enumerate() {
        if let Ok(s) = env.new_string(n) {
            let _ = env.set_object_array_element(&arr, i as i32, s);
        }
    }
    arr.into_raw()
}

// ---------------------------------------------------------------------------
// Pairing

/// `static native long pairStart(String receiver)`.
#[no_mangle]
pub extern "system" fn Java_io_github_crabplay_Native_pairStart(
    mut env: JNIEnv,
    _: JClass,
    receiver: JString,
) -> jlong {
    let Some(target) = string(&mut env, &receiver) else {
        return 0;
    };
    match Pairing::start(&target, &options()) {
        Ok(p) => Box::into_raw(Box::new(p)) as jlong,
        Err(e) => {
            throw(&mut env, e.to_string());
            0
        }
    }
}

/// `static native String pairState(long h)`: `connecting`, `pin`,
/// `done` or `failed:<message>`.
#[no_mangle]
pub extern "system" fn Java_io_github_crabplay_Native_pairState(
    mut env: JNIEnv,
    _: JClass,
    h: jlong,
) -> jstring {
    // SAFETY: `h` came from pairStart and was not freed (Java's contract).
    let Some(p) = (unsafe { (h as *const Pairing).as_ref() }) else {
        return jstr(&mut env, "failed:no pairing");
    };
    let s = match p.state() {
        PairingState::Connecting => "connecting".to_owned(),
        PairingState::NeedPin(_) => "pin".to_owned(),
        PairingState::Done(_) => "done".to_owned(),
        PairingState::Failed(e) => format!("failed:{e}"),
        #[allow(unreachable_patterns)]
        _ => "connecting".to_owned(),
    };
    jstr(&mut env, &s)
}

/// `static native void pairSubmit(long h, String pin)`.
#[no_mangle]
pub extern "system" fn Java_io_github_crabplay_Native_pairSubmit(
    mut env: JNIEnv,
    _: JClass,
    h: jlong,
    pin: JString,
) {
    // SAFETY: see pairState.
    let Some(p) = (unsafe { (h as *const Pairing).as_ref() }) else {
        return;
    };
    if let Some(pin) = string(&mut env, &pin) {
        if let Err(e) = p.submit_pin(pin.trim()) {
            throw(&mut env, e.to_string());
        }
    }
}

/// `static native void pairFree(long h)`: cancels a pairing still running.
#[no_mangle]
pub extern "system" fn Java_io_github_crabplay_Native_pairFree(_: JNIEnv, _: JClass, h: jlong) {
    if h != 0 {
        // SAFETY: `h` came from pairStart; Java frees it once.
        let p = unsafe { Box::from_raw(h as *mut Pairing) };
        p.cancel();
    }
}

// ---------------------------------------------------------------------------
// Streaming

struct Handle {
    stream: Mutex<Option<Stream>>,
    audio: Option<AudioWriter>,
}

fn handle<'a>(h: jlong) -> Option<&'a Handle> {
    // SAFETY: `h` came from streamStart and was not stopped (Java's
    // contract: streamStop is the last call on a handle).
    unsafe { (h as *const Handle).as_ref() }
}

/// `static native long streamStart(String receiver, int width, int
/// height, int fps, int latencyMs, int audioRate, int audioChannels)`:
/// connects (blocks; seconds) and returns the stream. `audioRate` 0: no
/// sound. `latencyMs` 0: automatic. Throws with the core's message,
/// which starts with `pairing-required` when the receiver needs a PIN.
#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub extern "system" fn Java_io_github_crabplay_Native_streamStart(
    mut env: JNIEnv,
    _: JClass,
    receiver: JString,
    width: jint,
    height: jint,
    fps: jint,
    latency_ms: jint,
    audio_rate: jint,
    audio_channels: jint,
) -> jlong {
    let Some(target) = string(&mut env, &receiver) else {
        return 0;
    };
    let mut o = options().to(target).h264(
        width.max(16) as u32,
        height.max(16) as u32,
        fps.clamp(1, 120) as u32,
    );
    if latency_ms > 0 {
        o = o.latency(Duration::from_millis(latency_ms as u64));
    }
    if audio_rate > 0 && audio_channels > 0 {
        o = o.audio(audio_rate as u32, audio_channels.clamp(1, 2) as u8);
    } else {
        o = o.no_audio();
    }
    match crabplay_core::stream(o) {
        Ok(s) => {
            let audio = (audio_rate > 0).then(|| s.audio_writer());
            Box::into_raw(Box::new(Handle {
                stream: Mutex::new(Some(s)),
                audio,
            })) as jlong
        }
        Err(e) => {
            let code = e.code().unwrap_or("error").to_owned();
            throw(&mut env, format!("{code}: {e}"));
            0
        }
    }
}

fn direct<'a>(env: &mut JNIEnv, buf: &JByteBuffer, offset: jint, size: jint) -> Option<&'a [u8]> {
    let ptr = env.get_direct_buffer_address(buf).ok()?;
    let cap = env.get_direct_buffer_capacity(buf).ok()?;
    let (off, len) = (offset.max(0) as usize, size.max(0) as usize);
    if off.checked_add(len)? > cap {
        return None;
    }
    // SAFETY: a direct buffer of `cap` bytes that Java keeps alive for
    // the duration of this native call; the range was checked above.
    Some(unsafe { std::slice::from_raw_parts(ptr.add(off), len) })
}

/// `static native void streamConfig(long h, ByteBuffer csd, int offset,
/// int size)`: MediaCodec's codec-config buffer (SPS and PPS, Annex B).
#[no_mangle]
pub extern "system" fn Java_io_github_crabplay_Native_streamConfig(
    mut env: JNIEnv,
    _: JClass,
    h: jlong,
    buf: JByteBuffer,
    offset: jint,
    size: jint,
) {
    let (Some(hd), Some(bytes)) = (handle(h), direct(&mut env, &buf, offset, size)) else {
        return;
    };
    let mut g = hd.stream.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(s) = g.as_mut() {
        if let Err(e) = s.write_h264_config(bytes, ConfigFormat::AnnexB) {
            drop(g);
            throw(&mut env, e.to_string());
        }
    }
}

/// `static native boolean streamVideo(long h, ByteBuffer au, int offset,
/// int size, long ptsUs, boolean keyframe)`: one access unit (Annex B);
/// `false` when it was dropped.
#[no_mangle]
pub extern "system" fn Java_io_github_crabplay_Native_streamVideo(
    mut env: JNIEnv,
    _: JClass,
    h: jlong,
    buf: JByteBuffer,
    offset: jint,
    size: jint,
    pts_us: jlong,
    keyframe: jboolean,
) -> jboolean {
    let (Some(hd), Some(bytes)) = (handle(h), direct(&mut env, &buf, offset, size)) else {
        return JNI_FALSE;
    };
    let mut g = hd.stream.lock().unwrap_or_else(|e| e.into_inner());
    let Some(s) = g.as_mut() else {
        return JNI_FALSE;
    };
    let meta = H264::new(
        Duration::from_micros(pts_us.max(0) as u64),
        keyframe == JNI_TRUE,
        true,
    );
    match s.write_h264(bytes, meta) {
        Ok(crabplay_core::Written::Queued) => JNI_TRUE,
        Ok(_) => JNI_FALSE,
        Err(e) => {
            drop(g);
            throw(&mut env, e.to_string());
            JNI_FALSE
        }
    }
}

/// `static native void streamAudio(long h, short[] pcm, int samples)`:
/// interleaved 16-bit PCM in the stream's rate and channels.
#[no_mangle]
pub extern "system" fn Java_io_github_crabplay_Native_streamAudio(
    env: JNIEnv,
    _: JClass,
    h: jlong,
    pcm: JShortArray,
    samples: jint,
) {
    let Some(a) = handle(h).and_then(|hd| hd.audio.as_ref()) else {
        return;
    };
    let n = samples.max(0) as usize;
    let mut buf = vec![0i16; n];
    if env.get_short_array_region(&pcm, 0, &mut buf).is_ok() {
        a.write(&buf);
    }
}

/// `static native boolean streamWantsKeyframe(long h)`: the receiver asked
/// for a keyframe since the last call (request one from the encoder).
#[no_mangle]
pub extern "system" fn Java_io_github_crabplay_Native_streamWantsKeyframe(
    _: JNIEnv,
    _: JClass,
    h: jlong,
) -> jboolean {
    let Some(hd) = handle(h) else {
        return JNI_FALSE;
    };
    let g = hd.stream.lock().unwrap_or_else(|e| e.into_inner());
    match g.as_ref() {
        Some(s) if s.take_keyframe_request() => JNI_TRUE,
        _ => JNI_FALSE,
    }
}

/// `static native String streamStatus(long h)`: `running <seconds>
/// <frames> <bytes>` or `ended[:<message>]`.
#[no_mangle]
pub extern "system" fn Java_io_github_crabplay_Native_streamStatus(
    mut env: JNIEnv,
    _: JClass,
    h: jlong,
) -> jstring {
    let Some(hd) = handle(h) else {
        return jstr(&mut env, "ended");
    };
    let g = hd.stream.lock().unwrap_or_else(|e| e.into_inner());
    let s = match g.as_ref() {
        None => "ended".to_owned(),
        Some(s) => match s.state() {
            crabplay_core::SessionState::Ended => "ended".to_owned(),
            _ => match s.stats() {
                Some(st) => format!(
                    "running {} {} {}",
                    st.elapsed_ms / 1000,
                    st.video_frames,
                    st.video_bytes
                ),
                None => "running 0 0 0".to_owned(),
            },
        },
    };
    drop(g);
    jstr(&mut env, &s)
}

/// `static native void streamStop(long h)`: tears the session down and
/// frees the handle (the last call on it).
#[no_mangle]
pub extern "system" fn Java_io_github_crabplay_Native_streamStop(_: JNIEnv, _: JClass, h: jlong) {
    if h == 0 {
        return;
    }
    // SAFETY: `h` came from streamStart; Java calls this once, last.
    let hd = unsafe { Box::from_raw(h as *mut Handle) };
    let s = hd.stream.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(s) = s {
        let _ = s.stop();
    }
}
