# Working on crabplay

An AirPlay mirroring sender. `README.md` lists the crates and apps.

## Build and test

```sh
sudo apt install pkg-config clang libgtk-4-dev libadwaita-1-dev libpipewire-0.3-dev ffmpeg
cargo test -p crabplay-core --features portal,fairplay   # most tests; ~30 s
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all
```

- Tests that need ffmpeg skip themselves without it, so install it.
- The core also has to build with fewer features (`--no-default-features`,
  alone and with `h264` or `ffmpeg`); CI checks that.
- Only the Rust half of the Android app builds without the Android SDK.

## The core (`crates/crabplay-core/src`)

- `api/`: the public API. Everything else is private.
- `session.rs`: connects the receivers, picks an input, pumps frames.
- `media/`: inputs. `portal.rs` (Wayland capture) and `live.rs` (its encoder)
  are the screen share; `input.rs` + `ffmpeg.rs` play files; `builtin.rs` +
  `h264enc/` encode a program's frames without ffmpeg.
- `media/fanout.rs`: one thread and queue per receiver. `media/clock.rs`: when
  a frame is due.
- `airplay/`: the protocol. `sink.rs` sends video (TCP) and sound (UDP).
- `net/`, `codec/`, `crypto/`: mDNS, HTTP/RTSP, plists, TLV8, SRP.

## Rules of the live path

Breaking one of these makes a share decay over minutes, which short tests do
not show:

- Nothing may queue raw or encoded frames without a bound in *time*. Replace
  or drop instead, and drop encoded frames only up to the next keyframe.
- Live timestamps are capture times. Do not derive them from arrival or from
  counting frames or samples.
- Sound must not wait for video, and neither may block the other's thread.
- Do not hold a lock while copying a frame (8 to 33 MB, 60 times a second).

`session/soak.rs` measures the whole path against a fake receiver behind a
simulated network. Run it before and after changing anything there:

```sh
SECS=60 MBIT=40 DIP=6 DIP_FROM=10 DIP_TO=20 LOG=info \
  cargo test --release -p crabplay-core --features portal soak -- --ignored --nocapture
```

## Trying it for real

[UxPlay](https://github.com/FDH2/UxPlay) is a receiver for the computer:
`uxplay -n test -nh -vs fakesink -as fakesink -d`, then connect to `test`. It
uses the legacy profile (FairPlay); TVs use HomeKit pairing, so changes to the
session also need a real one.

## Style

- Comments say why, briefly. Do not cite documents that are not in the
  repository.
- Prefer deleting code to configuring it. No feature nobody uses, no
  test-only methods on production types if a test can do without.
