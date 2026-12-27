# crabplay-core

A **sender** for AirPlay, Google Cast, Miracast and DLNA receivers in Rust: find
them (mDNS, SSDP, or by address with [`probe`]), pair with AirPlay ones (HAP, with
a PIN when the TV asks; legacy pairing and FairPlay for older receivers with the
`fairplay` feature), and send them files, or H.264 video with audio as it is made,
from a synchronous Rust API.

A receiver that speaks several protocols is one [`Device`]. A session uses the one
that suits what is sent, and tries the others when that does not work;
[`choose_protocol`] and [`Options::protocol`] say otherwise.

What it sends:

- **Files and URLs** through an ffmpeg subprocess ([`play`], [`play_audio`]).
  Google Cast and DLNA receivers get the file itself, or converted by ffmpeg when
  they do not play it, and play it on their own: [`Event::Playback`] tells how it
  goes, and a [`Remote`] pauses and moves it. The others get a picture.
  [`Options::start_at`] starts a file part-way.
- **The screen** natively ([`screen`]): the desktop's ScreenCast portal and
  PipeWire on Wayland (feature `portal`), ffmpeg's x11grab / ddagrab /
  gfxcapture / avfoundation elsewhere.
- **A program's own frames**: raw pixels (built-in or ffmpeg H.264 encoder)
  or H.264 it encoded itself, e.g. with a hardware encoder ([`stream`]).
  [`Stream::picture`] says what the receiver takes.

Miracast receivers that are on no network are reached by Wi-Fi Direct, which the
program has to bring ([`DirectLink`]); there is one for Linux with the feature
`portal`.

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
