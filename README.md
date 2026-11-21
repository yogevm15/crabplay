# crabplay

An AirPlay screen-mirroring sender in Rust, with native clients:

| Path | What |
|---|---|
| `crates/crabplay-core` | The core: AirPlay discovery (mDNS), HAP pairing, mirroring sessions (H.264 video, ALAC audio), and the inputs that feed them: files and URLs through ffmpeg, raw frames, H.264 from a hardware encoder, and native screen capture (Wayland portal + PipeWire, or ffmpeg's x11grab/ddagrab/avfoundation). |
| `clients/gnome` | GNOME / Wayland app (Rust, GTK 4 + libadwaita). |
| `clients/windows` | Windows app (Rust). |
| `clients/android` | Android app (Kotlin UI, Rust core through JNI). |

Every client plays video files, audio files and mirrors the screen.

Known issue: audio does not play on some third-party receivers (an LG webOS
TV tested); see `PROGRESS.md`.

## Building

```sh
cargo build --release -p crabplay-core
```

See each client's README for its own build.
