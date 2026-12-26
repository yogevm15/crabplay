# CrabPlay for Windows

A WinUI 3 app in Rust ([windows-reactor](https://docs.rs/windows-reactor)) on
`crabplay-core`, for Windows 11 and Windows 10 (1809 or newer):

- **Share screen**: a screen (ffmpeg `ddagrab`) or a window, chosen from a list
  with previews. For windows, use ffmpeg 8.1 or newer (`gfxcapture`): older
  ones (`gdigrab`) get a black picture of many. The sound stays on the
  computer: ffmpeg cannot record it on Windows.
- **Play a video** and **play music**: anything ffmpeg plays. A file can also
  be dropped onto the window. Music gets a title card on the TV.

Receivers are found automatically, or added by their IP address. One that
needs a PIN is paired the first time.

## Run

Unpack the whole archive and start `crabplay-windows.exe`. The files next to it
are the Windows App Runtime and have to stay there.

It needs `ffmpeg.exe` and `ffprobe.exe` (6 or newer), next to
`crabplay-windows.exe` or on `PATH`: `winget install Gyan.FFmpeg`, or a build
from https://www.gyan.dev/ffmpeg/builds/.

Windows Firewall may ask to allow incoming connections the first time
(receivers connect back for timing and events): allow them on private networks.

Settings and pairings are in `%APPDATA%\crabplay`.

## Build

On Windows, with Visual Studio's C++ build tools:

```sh
cargo build --release -p crabplay-windows
powershell -File clients/windows/package.ps1 CrabPlay
```

The first build downloads the Windows App Runtime; the script collects what
the app needs into the directory `CrabPlay`.

`model.rs` and `settings.rs` hold the logic and are tested on every system.
From Linux, the rest can be type-checked:

```sh
sudo apt install gcc-mingw-w64-x86-64
rustup target add x86_64-pc-windows-gnu
cargo clippy -p crabplay-windows --target x86_64-pc-windows-gnu
```

To look at the UI in any state without a receiver:

```sh
cargo run -p crabplay-windows --features states --bin crabplay-windows-states several
```
