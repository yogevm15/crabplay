# crabplay

An AirPlay screen-mirroring sender in Rust, with native clients:

| Path | What |
|---|---|
| `crates/crabplay-core` | The core: AirPlay discovery (mDNS), HAP pairing, mirroring sessions (H.264 video, ALAC audio), and the inputs that feed them: files and URLs through ffmpeg, raw frames, H.264 from a hardware encoder, and native screen capture (Wayland portal + PipeWire, or ffmpeg's x11grab/ddagrab/avfoundation). |
| `clients/cli` | Linux and Windows command-line client for file and URL playback. |
| `clients/gnome` | GNOME / Wayland app (Rust, GTK 4 + libadwaita). |
| `clients/windows` | Windows app (Rust). |
| `clients/android` | Android app (Kotlin UI, Rust core through JNI). |

The GNOME, Windows, and Android apps also mirror the screen.

Encrypted NTP audio defaults to a 750 ms playout lead. Explicit latency
settings override the default. See `PROGRESS.md` for receiver testing.

## Building

```sh
cargo build --release -p crabplay-cli
./target/release/crabplay discover
./target/release/crabplay video movie.mp4 --to "Living Room"
./target/release/crabplay audio album.flac --to "Living Room"
```

On Windows, run `target\release\crabplay.exe`. File and URL playback needs
ffmpeg on PATH or alongside the binary. See the native clients’ READMEs for
their build instructions.
