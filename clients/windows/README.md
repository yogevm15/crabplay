# CrabPlay for Windows

A WinUI 3 app in Rust ([windows-reactor](https://docs.rs/windows-reactor)) on
`crabplay-core`, for Windows 11 and Windows 10 (1809 or newer):

- **Share screen**: a screen (ffmpeg `ddagrab`) or a window, chosen from a list
  with previews. For windows, and for screens on a second graphics adapter, use
  ffmpeg 8.1 or newer (`gfxcapture`): older ones (`gdigrab`) get a black
  picture of many windows. The sound stays on the computer: ffmpeg cannot
  record it on Windows.
- **Play a video** and **play music**: anything ffmpeg plays. A file can also
  be dropped onto the window. Many TVs and speakers play the file by themselves:
  then Space pauses it, and the arrow keys go 10 seconds back or forward. The
  others get a picture of it, and a title card with music. A file that broke off
  can go on where it was.

The graphics card encodes the video (NVENC, Quick Sync, AMF, or whatever its
driver offers Windows) when a short trial shows that it works, else the
processor does (x264). The settings can turn that off.

TVs and speakers are found automatically, or added by their IP address. One that
needs a PIN is paired the first time. How to reach one that speaks several
protocols is in the menu beside its name; "Automatic" uses what works best.

Windows lets no program send to Miracast receivers that are not on the network.
"Look for Miracast devices nearby" opens Windows' own panel for them (Windows + K).

## Run

Unpack the whole archive and start `crabplay-windows.exe`. The files next to it
are the Windows App Runtime and have to stay there.

It needs ffmpeg (6 or newer). Without it, the app offers to install it (with
`winget install Gyan.FFmpeg.Essentials`). Or put `ffmpeg.exe` and `ffprobe.exe`
of any build next to `crabplay-windows.exe` or on `PATH`.

Windows may ask the first time whether CrabPlay may use the network: allow it.
TVs connect back to this PC to get a file, or the screen with DLNA and Miracast.
Whoever said no can allow it in Windows Security, "Firewall & network
protection", "Allow an app through firewall". It has to be allowed for the kind
of network the PC is on, which the first of these pages calls active: Windows
takes many home networks for public ones.

Settings and pairings are in `%APPDATA%\crabplay`.

## Build

On Windows, with Visual Studio's C++ build tools and CMake:

```sh
cargo build --release -p crabplay-windows
powershell -File clients/windows/package.ps1 CrabPlay
```

The first build downloads the Windows App Runtime; the script collects what
the app needs into the directory `CrabPlay`.

`model.rs`, `receiver.rs`, `player.rs`, `settings.rs` and `text.rs` hold the logic
and are tested on every system. From Linux, the rest can be type-checked:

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
