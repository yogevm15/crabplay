# CrabPlay for Android

Kotlin app (plain Android views, no AndroidX) on the Rust core through JNI
(`crates/crabplay-ffi`, built with `cargo ndk` into `app/src/main/jniLibs`).

- **Share screen**: MediaProjection into a hardware H.264 encoder
  (MediaCodec, no B-frames, low latency), always as a 1920x1080 picture, so
  the phone can be turned; the sound other apps play is captured with
  AudioPlaybackCapture (needs the microphone permission). 60 or 30 fps.
- **Video file**: decoded with MediaCodec, drawn upright and fitted into the
  encoder's picture with OpenGL (any codec the phone decodes; re-encoding
  also removes B-frames, which AirPlay mirroring cannot carry), audio
  decoded to PCM.
- **Audio file**: decoded to PCM; the picture is a drawn title card with a
  progress bar.
- Files shared from other apps ("Share" → CrabPlay) play on the first
  receiver found.

Receivers are found with mDNS (a Wi-Fi multicast lock is held while
looking). A receiver that needs a PIN shows a pairing dialog; start again
after pairing.

`StreamService` keeps the app in the foreground and runs one `Session`
(`ScreenSession`, `VideoSession`, `AudioSession`); `Controller` holds what
the activity shows; `Native` is the Rust side. All timestamps are
`System.nanoTime()`.

## Build

Needs the Android SDK (platform 36) with the NDK, a JDK 17+ with `javac`,
Rust with the Android targets and `cargo-ndk`:

```sh
rustup target add aarch64-linux-android x86_64-linux-android
cargo install cargo-ndk
export ANDROID_HOME=~/Android/Sdk ANDROID_NDK_HOME=~/Android/Sdk/ndk/<version>
cd clients/android
./gradlew assembleDebug     # runs cargo ndk first
adb install -r app/build/outputs/apk/debug/app-debug.apk
```

minSdk 29 (Android 10), targetSdk 36. `./gradlew lintDebug` finds calls that
older versions do not have; the compiler does not.
