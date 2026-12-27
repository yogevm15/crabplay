# CrabPlay for Windows

A WinUI 3 app in Rust ([windows-reactor](https://docs.rs/windows-reactor)) on
`crabplay-core`, for Windows 11 and Windows 10 (1809 or newer):

- **Share screen**: a screen (ffmpeg `ddagrab`) or a window, chosen from a list
  with previews. For windows, and for screens on a second graphics adapter, use
  ffmpeg 8.1 or newer (`gfxcapture`): older ones (`gdigrab`) get a black
  picture of many windows. The sound stays on the computer: ffmpeg cannot
  record it on Windows.
- **Play a video** and **play music**: anything ffmpeg plays. A file can also
  be dropped onto the window. Music gets a title card on the TV.

The graphics card encodes the video (NVENC, Quick Sync, AMF, or whatever its
driver offers Windows) when a short trial shows that it works, else the
processor does (x264). The settings can turn that off.

Receivers are found automatically, or added by their IP address. One that
needs a PIN is paired the first time.

## Run

Unpack the whole archive and start `crabplay-windows.exe`. The files next to it
are the Windows App Runtime and have to stay there.

It needs ffmpeg (6 or newer). Without it, the app offers to install it (with
`winget install Gyan.FFmpeg.Essentials`). Or put `ffmpeg.exe` and `ffprobe.exe`
of any build next to `crabplay-windows.exe` or on `PATH`.

Windows Firewall may ask to allow incoming connections the first time
(receivers connect back for timing and events): allow them on private networks.

Settings and pairings are in `%APPDATA%\crabplay`.

## Build

On Windows, with Visual Studio's C++ build tools and CMake:

```sh
cargo build --release -p crabplay-windows
powershell -File clients/windows/package.ps1 CrabPlay
```

The first build downloads the Windows App Runtime; the script collects what
the app needs into the directory `CrabPlay`.

`model.rs`, `settings.rs` and `text.rs` hold the logic and are tested on every
system. From Linux, the rest can be type-checked:

```sh
sudo apt install gcc-mingw-w64-x86-64 cmake
rustup target add x86_64-pc-windows-gnu
cargo clippy -p crabplay-windows --target x86_64-pc-windows-gnu
```

To look at the UI in any state without a receiver:

```sh
cargo run -p crabplay-windows --features dev --bin crabplay-windows-states several
```

## Translate

Copy `src/text/english.rs`, translate the texts in it, and add a line to
`LANGUAGES` in `src/text.rs`. Windows' texts in dialogs come from the Windows App
Runtime: `package.ps1` has to copy the directory of the language, too.
