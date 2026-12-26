# CrabPlay for Windows

A Rust (egui) app on `crabplay-core`:

- **Share screen**: a monitor (ffmpeg `ddagrab`, the Desktop Duplication
  API) or a window by a part of its title (ffmpeg `gdigrab`), 60 or 30 fps,
  without sound: ffmpeg cannot record it on Windows.
- **Video file** and **audio file**: anything ffmpeg plays; audio is shown on
  the TV as a title card.

Receivers are found automatically (mDNS); a PIN dialog appears for receivers
that need pairing.

## Runtime

Needs `ffmpeg.exe` and `ffprobe.exe`: put them next to
`crabplay-windows.exe` (preferred) or on `PATH`. A static build from
https://www.gyan.dev/ffmpeg/builds/ or https://github.com/BtbN/FFmpeg-Builds
works. Windows Firewall may ask to allow incoming connections the first time
(AirPlay receivers connect back for timing and events): allow on private
networks.

## Build

On Windows:

```sh
cargo build --release -p crabplay-windows
```

Cross-compiling from Linux (Debian/Ubuntu):

```sh
sudo apt install gcc-mingw-w64-x86-64
rustup target add x86_64-pc-windows-gnu
cargo build --release -p crabplay-windows --target x86_64-pc-windows-gnu
x86_64-w64-mingw32-strip target/x86_64-pc-windows-gnu/release/crabplay-windows.exe
```

The same app also builds and runs on Linux and macOS (`cargo run -p crabplay-windows`),
which is useful for working on the UI.
