# crabplay

Shows your screen, videos and music on TVs, and plays music on speakers, from
Linux, Windows and Android. It speaks AirPlay, Google Cast, Miracast and DLNA.
Written in Rust.

| Path | What |
|---|---|
| `clients/gnome` | GNOME app (GTK 4, libadwaita): screen, video and audio files. |
| `clients/windows` | Windows app (WinUI 3): the same. |
| `clients/android` | Android app (Kotlin UI, Rust core through JNI): the same. |
| `clients/common` | What the desktop apps share: running a job, what to say when one fails. |
| `clients/cli` | Command line for files and URLs, on Linux and Windows. |
| `crates/crabplay-core` | The library the clients are built on: discovery, pairing, the mirroring session, and the inputs that feed it. |
| `crates/crabplay-ffi` | JNI bindings of the core for the Android app. |
| `crates/crabplay-fairplay` | FairPlay, for receivers without HomeKit pairing (LGPL). |

## Receivers

| | Found on | Screen | Files |
|---|---|---|---|
| AirPlay | Apple TV, TVs of LG and Samsung, UxPlay | 0.1 to 0.75 s behind, up to 60 fps; some ask for a PIN once | sent as a picture |
| Google Cast | Chromecast, Android TV, speakers and groups of them | 0.1 to 0.4 s behind, 30 fps on most | played by the receiver |
| Miracast | TVs and dongles, Windows computers | about 0.1 s behind, up to 60 fps | sent as a picture |
| DLNA | most TVs, network speakers, Kodi | one to several seconds behind, 30 fps: for watching, not for working | played by the receiver |

A TV that speaks several is listed once. crabplay uses what suits the job best,
without a PIN if possible, and tries the next when that does not work. Receivers
that are not found can be added by their IP address: they are asked for all four.

A receiver that plays a file by itself gets it in its own quality, and the app or
its remote control pauses it and goes to another place in it (the command line
cannot do that yet). ffmpeg converts, meanwhile, what it does not play. A DLNA
receiver does not know the length of a converted file: its remote control cannot
go to another place in it, and maybe not even pause it. A film that is larger
than the resolution, frame rate or bitrate that was asked for is sent as a
picture. Linux and Windows do all this; Android has no ffmpeg, and sends what the
receiver does not play as it is as a picture.

What to expect:

- With Google Cast files, Miracast and DLNA, the receiver connects to this
  computer: a firewall has to let it in, at TCP port 7236 (`sudo ufw allow
  7236/tcp`, for example). crabplay says so when that seems to be the reason, and
  names the port: it is another one while something else uses this one.
- Google Cast, Miracast and DLNA are new, and were only tried with receivers that
  are programs, such as Google's own, Kodi and gmediarender. Real TVs may differ.
- A receiver whose connection is lost is looked for again for two minutes. A film
  that is sent as a picture waits for it, and goes on about where it was.
- Miracast receivers must not insist on encryption or a PIN.
- Miracast receivers that are not on the same network need Wi-Fi Direct. The app
  looks for them when asked to: on Linux with a Wi-Fi card that can do it and
  NetworkManager ("Look for Miracast Devices Nearby"); on Android it leads through
  what that takes. Windows lets no program do this, so there the app opens
  Windows' own panel for casting the screen.
- The Windows app sends the screen without the computer's sound: ffmpeg cannot
  record it there.
- Films with copy protection, subtitles and the volume of the receiver are not
  supported.

## Install

The [releases](https://github.com/yogevm15/crabplay/releases) have the apps for
Linux, Windows and Android. On Linux (Ubuntu 24.04, Fedora 40 or anything
newer), for the current user:

```sh
tar -xzf crabplay-*-linux-x86_64.tar.gz --strip-components=1 -C ~/.local
sed -i "s|^Exec=|&$HOME/.local/bin/|" ~/.local/share/applications/io.github.crabplay.Gnome.desktop
update-desktop-database ~/.local/share/applications
```

With that path, the desktop finds the app at once. The command `crabplay` may need
a new login, if there was no `~/.local/bin` before.

All but the Android app need ffmpeg (6 or newer).

## Command line

Playing files needs ffmpeg (6 or newer) on `PATH` or beside the program.

```sh
cargo build --release -p crabplay-cli
./target/release/crabplay discover
./target/release/crabplay video movie.mp4 --to "Living Room"
./target/release/crabplay audio album.flac --to 192.168.1.20 --protocol dlna
```

`discover` says what each receiver speaks. `--to` takes its name, a part of it, or
its address; with a port (`192.168.1.20:7000`) the address is only asked for one
protocol. `--protocol` leaves out the others: `airplay`, `cast`, `miracast` or
`dlna`.

The apps' READMEs say how to build them.

## Screen sharing that stays smooth

A screen share has to keep up with the screen for hours, on a laptop that
gets warm and on Wi-Fi that gets worse. On Linux and Windows crabplay

- encodes on the GPU (VA-API, NVENC; on Windows also QSV, AMF and Media
  Foundation) when that works, else with x264;
- never queues frames: when something is too slow, frames are skipped and the
  delay stays the same;
- switches to a cheaper x264 preset when the computer cannot keep up, and
  lowers the bitrate when the network cannot, raising it again later.

To see what it does, run the app with `CRABPLAY_LOG=debug` (or `info`).

With AirPlay, the picture is shown 0.1 to 0.75 s after it was captured, depending
on the receiver: LG TVs, for example, stutter or stay silent with less than
0.75 s when there is sound. The apps' "Delay" setting overrides that, for the
other protocols as well. Only DLNA receivers decide for themselves: they put
seconds of the picture aside, and crabplay says how many.

## Development

```sh
sudo apt install pkg-config clang cmake libgtk-4-dev libadwaita-1-dev libpipewire-0.3-dev ffmpeg
cargo test --workspace
```

Tests that need ffmpeg skip themselves without it.

A screen share can pass every short test and still get worse over minutes. In
its path (`media/portal.rs`, `media/capture.rs`, `media/monitor.rs`,
`media/desktop.rs`, `media/live.rs`, `airplay/sink.rs`, `cast/mirror.rs`,
`dlna/live.rs`, `miracast/rtp.rs` in the core):

- nothing queues frames without a limit in time: replace or drop them, encoded
  ones only up to the next keyframe;
- timestamps are capture times, never arrival times or counted frames;
- sound and video never wait for each other.

This measures the whole path against a fake receiver, here on a 40 Mbit/s
network that drops to 6 for ten seconds. Run it before and after a change:

```sh
SECS=60 MBIT=40 DIP=6 DIP_FROM=10 DIP_TO=20 LOG=1 \
  cargo test --release -p crabplay-core soak -- --ignored --nocapture
```

The receiver speaks AirPlay; `SINK=cast`, `SINK=miracast` and `SINK=dlna` choose the
others. The DLNA renderer keeps two seconds of the picture in its memory:
after the slow time it has to come back to that.

Google Cast receivers play files with the code of Chrome, so desktop Chrome
shows whether it takes what they get. This prints a URL for it that works for
SECS seconds (HLS, that is a converted file, opens in Chrome 142 or newer):

```sh
FILE=film.mkv SECS=60 cargo test -p crabplay-core play_a_file_for_a_browser \
  -- --ignored --nocapture
```

To try a real session without a TV, run [UxPlay](https://github.com/FDH2/UxPlay).
It pairs differently from TVs, so changes to pairing need a TV as well. For
DLNA there are [gmediarender](https://github.com/hzeller/gmrender-resurrect) and
Kodi (Settings, Services, UPnP / DLNA: allow remote control). Renderers on the
same computer are not listed: give the address of its network interface.
`crates/crabplay-core/tests/receivers.sh` starts UxPlay and gmediarender, and plays
a file and a screen to them, as CI does.

## License

Apache-2.0, except `crates/crabplay-fairplay` (LGPL-3.0-or-later). See
`LICENSE` and `NOTICE`.
