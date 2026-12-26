# CrabPlay for GNOME

GTK 4 + libadwaita app on `crabplay-core`:

- **Share screen**: through the desktop's screen-sharing portal and PipeWire
  (Wayland); the desktop asks which screen or window once and remembers it
  ("Ask what to share every time" asks again). 60 fps by default.
- **Video file**: anything ffmpeg plays.
- **Audio file**: anything ffmpeg plays, shown on the TV as a title card.

Receivers are found automatically; receivers that need a PIN ask for it in a
dialog. While it sends, the app shows the frame rate and the bitrate of the last
second, and how many frames were dropped, if any. The options are kept in
`~/.config/crabplay/gnome.ini`.

"Hardware encoding" lets the graphics card compress the picture when it can.
Turn it off if the picture is broken or the frame rate is too low.

## Build and run

Needs GTK ≥ 4.12, libadwaita ≥ 1.5, libpipewire-0.3 and ffmpeg/ffprobe at
runtime.

```sh
sudo apt install pkg-config clang libgtk-4-dev libadwaita-1-dev libpipewire-0.3-dev ffmpeg
cargo run --release -p crabplay-gnome
# install for the current user:
install -Dm755 target/release/crabplay-gnome ~/.local/bin/crabplay-gnome
install -Dm644 clients/gnome/data/io.github.crabplay.Gnome.desktop \
  ~/.local/share/applications/io.github.crabplay.Gnome.desktop
```

On GNOME 50 a 60 Hz display delivers at most ~44 screen frames per second to
any screencast client; GNOME 51 (or mutter with upstream commit a11392612b)
removes that limit, and the app asks for unlimited frame rate when available.
