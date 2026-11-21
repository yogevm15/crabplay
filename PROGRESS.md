# Overnight work log (autonomous)

Request (2026-11-21 ~00:45): new repo with only the core AirPlay implementation, plus three
UI clients using that Rust core: GNOME/Wayland, Android, Windows. Every client
supports video files, audio files and screen sharing. Audio to the LG TV is
known broken (ignore for now). When idle: review the core for bugs in a loop.

Resume instructions: read this file, `git log`, then continue the first unchecked item.

## Plan
- [x] 1. Toolchain survey (Android SDK/NDK, JDK, mingw, GTK4 dev)
- [x] 2. crabplay-core crate extracted (airplay, net, crypto, codec, util, media pipeline)
- [x] 3. Core public API: discover, pair, Session (push H.264 / PCM), file + raw inputs
- [x] 4. GNOME client (GTK4, portal screen capture, files via ffmpeg)
- [x] 5. Windows client (egui, ddagrab/ffmpeg capture, files) - cross-check with x86_64-pc-windows-gnu
- [x] 6. Android client (verified in the emulator against UxPlay: video file, audio file, screen share + stop) (Kotlin, MediaProjection + MediaCodec, JNI to core)
- [ ] 7. Review loop on core

## Log
- 01:15 Toolchains: Android SDK (platform 36, build-tools 36/37, NDK 28.2) in ~/Android/Sdk, JDK 21/25, Gradle 9.x dists cached; installed rust targets x86_64-pc-windows-gnu, aarch64/x86_64-linux-android, cargo-ndk, mingw-w64. GTK 4.22 + libadwaita 1.9 dev present.
- 01:15 User asked: Linux and Windows clients in Rust (GNOME: gtk4-rs + libadwaita; Windows: Rust UI). Android: Kotlin UI + Rust core via JNI.
- 01:40 crabplay-core: features reduced to airplay/aac/files/ffmpeg/h264/signals/portal, deleted the ~120 files not compiled in that set (cast, browser player, playshare, tunnels, TLS). session/screen.rs rewritten to native engines only (portal on Wayland, ffmpeg elsewhere). FairPlay crate (LGPL) not included. 387 unit tests pass.
  TODO cleanup: leftover cfg(feature = cast/player/share/headless/playshare/tunnel/fairplay) branches (122 warnings), browser/ and cast/ option-type remnants.
- 01:49 Core cleanup: scripts/strip_cfg.py removed code gated on deleted features; clippy clean; 387 tests pass. Core also builds for x86_64-pc-windows-gnu and aarch64-linux-android (cargo ndk).
- 01:55 Core API: screen(ScreenSource, Options), play_audio(path, Options) (lavfi title card as video), example CLI `airplay` (discover/video/audio/screen).
  NOTE: a `git checkout` while reverting the first strip_cfg run had dropped the first screen() edit; re-added and committed in the API commit.
- 01:55 Decision: no streaming to the real TV while the user sleeps (it may switch the TV on at night). Discovery shows the TV is off. End-to-end tests to do in the morning; meanwhile tests use the core's fake receiver.
- 02:00 GNOME client (clients/gnome): GTK4 + libadwaita, discovery, video/audio/screen, options, PIN dialog, stats. Builds, starts cleanly.
- 02:05 Windows client (clients/windows): egui + rfd, same features; screen via core (ddagrab/gdigrab); cross-compiles to .exe; runs on Linux too. wine is installed for smoke tests.
- 02:10 Android: crates/crabplay-ffi (JNI, jni 0.21, logcat logger) + clients/android (Kotlin, AGP 8.13.2, Gradle 9.0 wrapper, minSdk 29/target 36). Screen via MediaProjection+MediaCodec (+AudioPlaybackCapture), video files decoded onto encoder surface, audio files with drawn title card, PIN pairing via Pairing API, share intent. `./gradlew assembleDebug` builds (JAVA_HOME = IntelliJ JBR; system java-21 has no javac). APK 43 MB.
  Next: emulator smoke test (needs cmdline-tools + system image download), then review loop.
- 02:20 Test receiver: UxPlay 1.73 installed (`uxplay -n uxplay-test -nh -vs fakesink -as fakesink -d`), log in target/tmp/uxplay.log. Lets every path be tested without the TV.
- 02:20 BUG FIXED (core): legacy raw pair-verify on a new connection failed with UxPlay ("V2 is 0 bytes") - receivers keep raw pairing per connection; now pair-setup on every connection. FairPlay restored as optional `fairplay` feature (crates/crabplay-fairplay, LGPL) and enabled in the clients.
- 02:25 Verified against UxPlay: core video file, audio file (title card), pre-encoded H.264 + PCM (the Android path, examples/h264-stream.rs); Windows build under wine: UI shows and discovers uxplay-test; airplay.exe streams video and audio files (ffmpeg.exe beside it).
- 02:25 Core: ffmpeg is now also looked up next to the running program (CRABPLAY_FFMPEG env too); own config dir `crabplay`.
- Not verified yet: screen share end to end (GNOME's share dialog needs a click after re-login; it popped up once and was closed when the test exited), Android on a real receiver (emulator NAT blocks receiver->sender connections), the GNOME/Windows UIs driving a session by clicks.
- Android emulator AVD `airplay-test` (android-36 google_apis x86_64) created; app installs, launches, loads the Rust library.
- 02:35 GNOME client fix: select the first receiver when the list fills (row showed nothing; start would have had no receiver).
- 02:35 Android: emulator DOES see UxPlay via mDNS and UxPlay can connect back. Shared video file (app-private copy) streams end to end. Fixes: URI read grant forwarded to the service (ClipData + flag), SecurityException no longer crashes, action bar hidden + system-bar insets (edge-to-edge), "Add receiver by address".
- 02:35 BUG FIXED (core): stream() audio other than 44.1 kHz stereo was refused ("cannot take the game's s16le 48000 Hz 1 ch audio; sending video only"); now Stream/AudioWriter resample to 44.1 kHz stereo (api::stream::Resampler, tests). Android 48 kHz mono video now sends audio (1504 frames). 74 frames "dropped by the sink" at start: to look at.
- 02:36 Android verified in emulator vs UxPlay: audio file (title card ~12 fps + 920 audio frames), screen share (MediaProjection consent automated with uiautomator; 670 video + 3614 audio frames in 31 s; Stop returns to Idle). Emulator stopped (restart: `~/Android/Sdk/emulator/emulator -avd airplay-test -no-window -no-audio -gpu swiftshader_indirect -no-snapshot`).
  Test trick: shared files must be readable by the app: `adb push f /data/local/tmp/ && adb shell run-as io.github.crabplay cp /data/local/tmp/f files/` then SEND file:///data/user/0/io.github.crabplay/files/f.
- Review queue: (a) 45-74 audio frames "dropped by the sink" per session (start?), (b) GNOME screen share e2e (portal dialog; try AT-SPI to click Share), (c) README/doc mentions of the old project names in the core (done 2026-11-21: everything renamed to crabplay).
- 02:44 (a) explained: audio frames dropped by the sink at start = audio before the first video frame is sent (by design, ~0.4-0.6 s).
- 02:44 (b) GNOME screen share: core screen() opens the portal dialog (seen via AT-SPI: "Share Screen", Built-in display preselected, Remember checked). Clicking Share via AT-SPI does not activate GTK4 buttons and Wayland blocks synthetic keys, so the click-through stays for the user. Capture code after the dialog is the same portal.rs that worked tonight before the extraction. scripts/atspi.py kept (dump/click helper).
- 02:50 Core API cleanup: preview/share/Tunnel/QrCode removed; README rewritten for crabplay-core; doc tests pass; 389 unit tests pass.
- 02:50 USAGE LIMIT reached. Next when resuming (review loop):
  1. Retry once when a receiver closes the connection during session setup (LG once failed with "RECORD ... connection closed"; a retry worked). The failure is in airplay::session::start_video (late RECORD), called from MirrorSink::start_inner - retry there or in session.rs connect_all/connect_one; add a fake_mirror test that drops the first RECORD.
  2. Rename/remove CRABPLAY_AP_AUDIO experiment hooks (airplay/policy.rs audio_experiment, sink.rs AAC-LC path) or document them.
  3. Keep reviewing airplay/{session,sink,setup}.rs against UxPlay logs.
- 11:20 USER REPORT: GNOME client to the LG failed "legacy pair-setup answered 403". Cause: the new config dir had no LG pairing, so the core tried raw (legacy) pairing first and treated the LG's 403 as fatal. Fixes: (1) a refused raw pair-setup falls back to HAP; (2) Storage::default() is the shared ~/.config/crabplay (was per-program <exe>/crabplay, which nested); (3) an older pairing file was imported once when ours had none (import since removed). Verified: the example streams the full clip to the LG with the imported pairing; an empty config reaches HAP pair-setup (TV said back off after the earlier failed tries).
- 11:45 USER REPORT: (1) sound late vs video at latency 0, (2) fps < 60, (3) second share needs an app restart.
  (3) FIXED: ashpd caches a process-wide D-Bus connection tied to the first tokio runtime; per-capture runtimes left the second share hanging. Now one process-wide runtime (examples/crabplay screen-twice reproduces; passes).
  (1) FIXED: sound captured while the receiver connected (63 chunks = 1.26 s on the LG) was sent first and, timed by sample count, became a permanent delay; now dropped, and the backlog is capped at 100 ms. Also automatic leads were video 100 / audio 170 ms (sound 70 ms behind); with sound both are 170 ms (Leads::for_session).
  (2) Measured on the LG with a 60 fps animation: 59.6-59.8 fps delivered, 294-298/300 frames evenly spaced. Lower numbers come from content that changes less often (still desktop, 24/30 fps video). No change made.
- 2026-11-21: renamed the project to crabplay (crates crabplay-core/-fairplay/-ffi, app id io.github.crabplay, CRABPLAY_* env vars, config dir ~/.config/crabplay). No migration from older names: existing pairings were moved by hand.

## CLI extraction and core verification

- The `crabplay` binary plays video and audio from files or URLs. Native
  screen sharing uses the core API. The GNOME desktop launcher now runs
  `crabplay-gnome` so both programs can be built and installed together.
- The fake receiver exercises both early and late `RECORD` disconnects.
  Either failure gets one retry on a fresh session. Replay tests cover
  saved and fresh HAP credentials, legacy pairing, and timing fallback.
- UxPlay 1.73.2 on loopback accepted direct-address playback, including the
  first connection and reuse of saved credentials. Linux played an audio
  file and an HTTP audio URL through to EOF. Ctrl-C during Linux video
  playback sent `TEARDOWN` and returned exit status 130. The Windows CLI
  played the same audio file under Wine with Windows ffmpeg. X11 screen
  sharing from Xvfb through the core API ran at 30 fps for 15 seconds with
  no sender drops while streaming.
- The file runs used H.264 video and 44.1 kHz stereo ALAC with a 40 ms
  requested playout lead. Percentiles are the highest observed values
  across completed five-second diagnostic windows. Enqueue-to-write time
  covers the video socket writer.

  | Resolution and rate | Duration | Video frames | Frame interval p95 / p99 | Max enqueue-to-write |
  |---|---:|---:|---:|---:|
  | 320×180 at 30 fps | 5 min | 9,000 | 35.5 / 40.5 ms | 4.7 ms |
  | 320×180 at 60 fps | 5 min | 18,000 | 20.4 / 23.4 ms | 4.5 ms |
  | 1920×1080 at 60 fps | 1 min | 3,601 | 22.3 / 29.9 ms | 1.3 ms |

  All three runs had zero steady-state sender drops and zero late writes
  in the logged timing windows. They discarded two to four audio packets
  before the audio timeline began. UxPlay used GStreamer fakesinks for
  video and audio, so the results cover the sender and receiver software
  path. Display latency, audible playback, and A/V sync require physical
  receiver measurements.
- The LG OLED55C1PVA reported AirPlay source version 377.25.06. Its plain
  `/info` response advertised ALAC, AAC-LC, and AAC-ELD feature bits and
  omitted `supportedFormats` and `audioFormats`. The core selects ALAC
  from the feature bits. The reply provided no evidence about audible
  output, so the LG audio issue remains open.

## GNOME screen audio

- The portal reader previously held monitor audio until the next video
  frame. Audio now wakes the reader independently in 10 ms chunks. The
  queue keeps the newest 100 ms if the reader falls behind and discards
  audio captured before the first video frame. GNOME shows when a screen
  share starts without audio.
- A GNOME Wayland portal test routed a synthetic tone from an isolated
  PipeWire output through the core to UxPlay. The receiver decoded 11.87 s
  of PCM without a silent 100 ms interval. The sender reported zero
  steady-state drops. The LG accepted audio setup in the separate
  nine-second file test, and the sender wrote 1,124 audio frames.
  Audible output from the patched GNOME path on the LG still needs a
  listening check.

### LG OLED55C1PVA playback

- During a silent GNOME share, the monitor was active and outgoing audio
  RTP packets were visible on the sender's Wi-Fi interface. Live tone
  tests on the TV were silent at 170 ms, audible with stutters at 500 ms,
  and continuous at 750 ms. The tests at 500 and 750 ms also worked with
  the original ALAC packet format and key exchange.
- Encrypted NTP sessions with audio now default to a 750 ms playout lead
  for both tracks. Video-only shares, legacy NTP, and PTP use their usual
  defaults. An explicit latency setting takes precedence.
- Initial volume handling uses the reported volume and mute state. It
  preserves valid levels and applies a default to missing or invalid
  values.
- FFmpeg now has a one-microsecond Matroska interleave limit. Its previous
  zero setting let audio wait for the next video packet even if the
  display was still.
