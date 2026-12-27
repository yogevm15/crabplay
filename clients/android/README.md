# CrabPlay for Android

A Kotlin app (Jetpack Compose, Material 3) on the Rust core through JNI
(`crates/crabplay-ffi`, built with `cargo ndk` into `app/src/main/jniLibs`).

- **Share screen**: MediaProjection into a hardware H.264 encoder
  (MediaCodec, no B-frames, low latency), always as a 16:9 picture, so the
  phone can be turned; a still screen is sent again ten times a second, so
  that a receiver always has a picture to start with; the sound other apps
  play is captured with AudioPlaybackCapture, which needs the microphone
  permission.
- **Play video**: a receiver that can plays the file by itself, in its own
  quality; the app has the controls of a player then, and so have the lock screen
  and the shade (a platform `MediaSession`). For the others, and for files they
  do not take, it is decoded with MediaCodec, drawn upright and fitted into the
  encoder's picture with OpenGL (any codec the phone decodes; re-encoding
  also removes B-frames, which AirPlay mirroring cannot carry), audio
  decoded to PCM. It starts once the receiver is ready for pictures. A phone
  too slow for it skips pictures; the sound goes on.
- **Play music**: the same; the picture for receivers that do not play it by
  themselves is a drawn title card with a progress bar.
- When a file breaks off, it can go on from there, whoever plays it.
- Files shared from other apps ("Share" → CrabPlay) ask which receiver,
  unless the only one around is the one that played last.

While the network drops pictures, the encoder's bitrate goes down, and slowly
up again after that. Android ends the capture of the screen when the phone
locks, so it stays on while it is shared; files play on with the screen off.

Receivers are found with mDNS and SSDP (a Wi-Fi multicast lock is held while
looking), or asked at an address that the user gives. The app does not say how
it talks to them, but one that knows several ways has a menu to choose one, for
when the automatic choice does not do well. A receiver that needs a PIN is asked for it while the session
connects, which then goes on by itself.

### Miracast without a network

Miracast receivers on the same network need nothing special. Those that are not
are reached by Wi-Fi Direct (`WifiDirect.kt`), which the user has to ask for.
Such a receiver only connects to a phone that announces itself as a Miracast
sender, and Android keeps that from apps. From Android 14 on, the shell may do
it, so the app borrows its rights through
[Shizuku](https://github.com/RikkaApps/Shizuku): `WfdService` runs in a process
of the shell, sets the announcement and takes it back. All the rest, the search,
the connection and the stream, is the app's own. What is in the way at the
moment, and in which order to remove it, is in `Nearby`; `NearbySheet` leads
through that, when the user asks for these receivers or sends something to one.

The tests only cover this with a phone, a Shizuku and a receiver that are not
real; try changes on a phone.

## Code

- `State.kt` is what the app can be doing, `Controller` holds the current
  state and the session it is about. The screens in `ui/` and the
  notification only show it.
- `StreamService` keeps the app in the foreground and runs one `Session`
  (`ScreenSession`, `VideoSession`, `AudioSession`) at a time.
- `MainViewModel` finds receivers and remembers choices; `MainActivity` asks
  Android for permissions, files and the screen.
- The licences in the settings are the repository's `NOTICE` and licence files,
  and those of the crates that `crabplay-ffi` links, which `clients/licences.py`
  collects, as it does for the other releases.
- `Native` is the Rust side. Errors come with a code; `Texts.kt` has the
  words for it. All timestamps are `System.nanoTime()`.

## Build

Needs the Android SDK (platform 37.1) with the NDK, a JDK 21, CMake, Python 3, Rust
with the Android targets and `cargo-ndk`:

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
(Robolectric), with the core built for it. `smoke.py` goes through the app on an
emulator and shares its screen with a receiver, as CI does with
[UxPlay](https://github.com/FDH2/UxPlay).

## Releases

An update only installs over an app signed with the same key. Make one once,
keep it safe, and give it to the release workflow as repository secrets:

```sh
keytool -genkeypair -storetype PKCS12 -keystore release.p12 -alias crabplay \
    -keyalg RSA -keysize 4096 -validity 20000
gh secret set ANDROID_KEYSTORE --body "$(base64 -w0 release.p12)"
gh secret set ANDROID_KEYSTORE_PASSWORD
```

Without them the APK is signed with the debug key of the computer that builds
it.
