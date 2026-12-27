# crabplay

Mirrors your screen, videos and music to AirPlay receivers (Apple TV, LG,
Samsung and Sonos TVs, UxPlay) from Linux, Windows and Android. Written in
Rust.

| Path | What |
|---|---|
| `clients/gnome` | GNOME app for Wayland (GTK 4, libadwaita): screen, video and audio files. |
| `clients/windows` | Windows app (WinUI 3): the same. |
| `clients/android` | Android app (Kotlin UI, Rust core through JNI): the same. |
| `clients/common` | What the desktop apps share: running a job, what to say when one fails. |
| `clients/cli` | Command line for files and URLs, on Linux and Windows. |
| `crates/crabplay-core` | The library the clients are built on: discovery, pairing, the mirroring session, and the inputs that feed it. |
| `crates/crabplay-ffi` | JNI bindings of the core for the Android app. |
| `crates/crabplay-fairplay` | FairPlay, for receivers without HomeKit pairing (LGPL). |

## Install

The [releases](https://github.com/yogevm15/crabplay/releases) have the apps for
Linux, Windows and Android. On Linux (Ubuntu 24.04, Fedora 40 or anything
newer), for the current user:

```sh
tar -xzf crabplay-*-linux-x86_64.tar.gz --strip-components=1 -C ~/.local
update-desktop-database ~/.local/share/applications
```

All but the Android app need ffmpeg (6 or newer).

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
when there is sound. The apps' "Delay" setting overrides that.

## Development

```sh
sudo apt install pkg-config clang cmake libgtk-4-dev libadwaita-1-dev libpipewire-0.3-dev ffmpeg
cargo test --workspace
```

Tests that need ffmpeg skip themselves without it.

A screen share can pass every short test and still get worse over minutes. In
its path (`media/portal.rs`, `media/live.rs`, `airplay/sink.rs`, `dlna/live.rs`
in the core):

- nothing queues frames without a limit in time: replace or drop them, encoded
  ones only up to the next keyframe;
- timestamps are capture times, never arrival times or counted frames;
- sound and video never wait for each other.

This measures the whole path against a fake receiver, here on a 40 Mbit/s
network that drops to 6 for ten seconds. Run it before and after a change:

```sh
SECS=60 MBIT=40 DIP=6 DIP_FROM=10 DIP_TO=20 LOG=1 \
  cargo test --release -p crabplay-core --features portal soak -- --ignored --nocapture
```

`SINK=dlna` in front measures a DLNA renderer that keeps two seconds of the
picture in its memory: after the slow time it has to come back to that.

To try a real session without a TV, run [UxPlay](https://github.com/FDH2/UxPlay).
It pairs differently from TVs, so changes to pairing need a TV as well. For
DLNA there are [gmediarender](https://github.com/hzeller/gmrender-resurrect) and
Kodi (Settings, Services, UPnP / DLNA: allow remote control). They have to run on
another computer or in a network namespace: renderers at our own address are not
listed.

## License

Apache-2.0, except `crates/crabplay-fairplay` (LGPL-3.0-or-later). See
`LICENSE` and `NOTICE`.
