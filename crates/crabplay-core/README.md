# crabplay-core

A screen-mirroring **sender** for AirPlay and Google Cast in Rust: find
receivers (mDNS), pair with AirPlay ones (HAP, with a PIN when the TV asks;
legacy pairing and FairPlay for older receivers with the `fairplay` feature),
and stream H.264 video with audio, from a synchronous Rust API.

What it sends:

- **Files and URLs** through an ffmpeg subprocess ([`play`], [`play_audio`]).
  A Google Cast receiver gets the file itself, or converted by ffmpeg when it
  does not play it, and plays it on its own.
- **The screen** natively ([`screen`]): the desktop's ScreenCast portal and
  PipeWire on Wayland (feature `portal`), ffmpeg's x11grab / ddagrab /
  gfxcapture / avfoundation elsewhere.
- **A program's own frames**: raw pixels (built-in or ffmpeg H.264 encoder)
  or H.264 it encoded itself, e.g. with a hardware encoder ([`stream`]).

Audio given in any rate or channel count is converted to what the receiver
takes.

```rust,no_run
use std::time::Duration;
use crabplay_core::{Options, PixelFormat};

fn main() -> crabplay_core::Result<()> {
    // Receivers on the network.
    for d in crabplay_core::discover(Duration::from_secs(3))? {
        println!("{}", d.name);
    }
    // A file.
    let session = crabplay_core::play(
        crabplay_core::Input::path("movie.mp4"),
        Options::new().to("Living Room"),
    )?;
    session.wait()?;

    // A program's own frames.
    let mut s = crabplay_core::stream(
        Options::new()
            .to("Living Room")
            .video(1280, 720, 60, PixelFormat::Rgba)
            .audio(48_000, 2),
    )?;
    let frame = vec![0u8; 1280 * 720 * 4];
    for _ in 0..600 {
        let pts = s.elapsed();
        let _ = s.write_video(&frame, pts)?; // never blocks; may drop
        std::thread::sleep(Duration::from_millis(16));
    }
    s.finish()?;
    Ok(())
}
```

## Features

| Feature | Default | What |
|---|---|---|
| `ffmpeg` | yes | Files, URLs and screen capture through ffmpeg (found beside the program, via `$CRABPLAY_FFMPEG`, or on `PATH`). |
| `h264` | yes | The built-in H.264 encoder for raw frames. |
| `portal` | no | Linux: Wayland screen capture (xdg-desktop-portal + PipeWire; links libpipewire), and Miracast receivers that are not on the network (Wi-Fi Direct through NetworkManager). |
| `fairplay` | no | FairPlay SAP for legacy-profile receivers (Apple TV 3rd gen, UxPlay); the `crabplay-fairplay` crate is LGPL-3.0-or-later. |

Pairings and settings live in `crabplay`'s config directory
(`$CRABPLAY_CONFIG_DIR` overrides it), or wherever
[`Options::storage`] says.

## License

Apache-2.0; see the repository's LICENSE and NOTICE.
