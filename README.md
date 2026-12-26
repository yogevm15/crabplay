# crabplay

Mirrors your screen, videos and music to AirPlay receivers (Apple TV, LG,
Samsung and Sonos TVs, UxPlay) from Linux, Windows and Android. Written in
Rust.

| Path | What |
|---|---|
| `clients/gnome` | GNOME app for Wayland (GTK 4, libadwaita): screen, video and audio files. |
| `clients/windows` | Windows app (egui): the same. |
| `clients/android` | Android app (Kotlin UI, Rust core through JNI): the same. |
| `clients/common` | What the desktop apps share: running a job, the statistics line. |
| `clients/cli` | Command line for files and URLs, on Linux and Windows. |
| `crates/crabplay-core` | The library the clients are built on: discovery, pairing, the mirroring session, and the inputs that feed it. |
| `crates/crabplay-ffi` | JNI bindings of the core for the Android app. |
| `crates/crabplay-fairplay` | FairPlay, for receivers without HomeKit pairing (LGPL). |

## Command line

Playing files needs ffmpeg (6 or newer) on `PATH` or beside the program.

```sh
cargo build --release -p crabplay-cli
./target/release/crabplay discover
./target/release/crabplay video movie.mp4 --to "Living Room"
./target/release/crabplay audio album.flac --to "Living Room"
```

The apps' READMEs say how to build them.

## Screen sharing that stays smooth

A screen share has to keep up with the screen for hours, on a laptop that
gets warm and on Wi-Fi that gets worse. On Wayland crabplay

- encodes on the GPU (VA-API, NVENC) when that works, else with x264;
- never queues frames: when something is too slow, frames are skipped and the
  delay stays the same;
- switches to a cheaper x264 preset when the computer cannot keep up, and
  lowers the bitrate when the network cannot, raising it again later.

To see what it does, run the app with `CRABPLAY_LOG=debug` (or `info`).

The picture is shown 0.1 to 0.75 s after it was captured, depending on the
receiver: LG TVs, for example, stutter or stay silent with less than 0.75 s
when there is sound. The apps' "Latency" setting overrides that.

## License

Apache-2.0, except `crates/crabplay-fairplay` (LGPL-3.0-or-later). See
`LICENSE` and `NOTICE`.
