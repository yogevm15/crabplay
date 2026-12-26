# CrabPlay for Android

A Kotlin app (Jetpack Compose, Material 3) on the Rust core through JNI
(`crates/crabplay-ffi`, built with `cargo ndk` into `app/src/main/jniLibs`).

- **Share screen**: MediaProjection into a hardware H.264 encoder
  (MediaCodec, no B-frames, low latency), always as a 16:9 picture, so the
  phone can be turned; the sound other apps play is captured with
  AudioPlaybackCapture, which needs the microphone permission.
- **Play video**: decoded with MediaCodec, drawn upright and fitted into the
  encoder's picture with OpenGL (any codec the phone decodes; re-encoding
  also removes B-frames, which AirPlay mirroring cannot carry), audio
  decoded to PCM.
- **Play music**: decoded to PCM; the picture is a drawn title card with a
  progress bar.
- Files shared from other apps ("Share" → CrabPlay) play on the only
  receiver, or ask which one.

Receivers are found with mDNS (a Wi-Fi multicast lock is held while
looking). A receiver that needs a PIN is asked for it while the session
connects, which then goes on by itself.

## Code

- `State.kt` is what the app can be doing, `Controller` holds the current
  state and the session it is about. The screens in `ui/` and the
  notification only show it.
- `StreamService` keeps the app in the foreground and runs one `Session`
  (`ScreenSession`, `VideoSession`, `AudioSession`) at a time.
- `MainViewModel` finds receivers and remembers choices; `MainActivity` asks
  Android for permissions, files and the screen.
- `Native` is the Rust side. Errors come with a code; `Texts.kt` has the
  words for it. All timestamps are `System.nanoTime()`.

## Build

Needs the Android SDK (platform 37.1) with the NDK, a JDK 21, Rust with the
Android targets and `cargo-ndk`:

```sh
rustup target add aarch64-linux-android x86_64-linux-android
cargo install cargo-ndk
export ANDROID_HOME=~/Android/Sdk ANDROID_NDK_HOME=~/Android/Sdk/ndk/<version>
cd clients/android
./gradlew assembleDebug     # runs cargo ndk first
adb install -r app/build/outputs/apk/debug/app-debug.apk
./gradlew lint testDebugUnitTest
```

minSdk 29 (Android 10), targetSdk 36. The tests run on the computer
(Robolectric), with the core built for it.
