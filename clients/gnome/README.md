# CrabPlay for GNOME

GTK 4 + libadwaita app on `crabplay-core`:

- **Share screen**: through the desktop's screen-sharing portal and PipeWire
  (Wayland). The desktop asks once which screen or window, and every time with
  the option "Always Ask What to Share". On X11 it is the whole screen.
- **Play video** and **play music**: anything ffmpeg plays, chosen in the app,
  dropped onto its window, or opened with it from the file manager. If the
  receiver plays the file by itself, it can be paused (Space) and moved (Left,
  Right), also with the media controls and keys of the desktop (MPRIS). Else it
  is sent as a picture, music as a title card. Either can go on from where the
  connection was lost.

TVs and speakers are found automatically or added by address, and paired with
their PIN when they have one. The button beside a receiver that speaks several
protocols chooses one of them; crabplay does that by itself otherwise.

With a Wi-Fi card that can do Wi-Fi Direct and NetworkManager, "Look for Miracast
Devices Nearby" finds TVs that are not on the network. TVs that only answer to
senders are not found that way.

The options are kept in `~/.config/crabplay/gnome.ini`.

## Build and run

Needs GTK ≥ 4.14, libadwaita ≥ 1.5, libpipewire-0.3 and ffmpeg/ffprobe at
runtime.

```sh
sudo apt install pkg-config clang cmake libgtk-4-dev libadwaita-1-dev libpipewire-0.3-dev ffmpeg
cargo run --release -p crabplay-gnome
# install for the current user:
install -Dm755 target/release/crabplay-gnome ~/.local/bin/crabplay-gnome
install -Dm644 -t ~/.local/share/applications clients/gnome/data/*.desktop
install -Dm644 -t ~/.local/share/metainfo clients/gnome/data/*.metainfo.xml
cp -r clients/gnome/data/icons ~/.local/share/
# the desktop's PATH may lack ~/.local/bin:
sed -i "s|^Exec=|&$HOME/.local/bin/|" ~/.local/share/applications/io.github.crabplay.Gnome.desktop
# offer it in the file manager's "Open With":
update-desktop-database ~/.local/share/applications
```

On GNOME 50 a 60 Hz display delivers at most ~44 screen frames per second to
any screencast client; GNOME 51 (or mutter with upstream commit a11392612b)
removes that limit, and the app asks for unlimited frame rate when available.

## Development

`src/model.rs` says what there is to show, `src/ui` shows it, `src/app.rs` does
the work. This draws every state into pictures, to look at after a change:

```sh
GSK_RENDERER=cairo xvfb-run dbus-run-session \
  cargo run -p crabplay-gnome --example states -- /tmp/states
```

Tests of the views need a display, too, and skip themselves without one:
`xvfb-run cargo test -p crabplay-gnome`.

To translate the app, fill in the file that this makes, and install it with
`msgfmt` as `share/locale/<language>/LC_MESSAGES/crabplay-gnome.mo` beside `bin`:

```sh
xgettext --language=C --from-code=UTF-8 -kgettext -kgettext_with -kngettext_with:1,2 \
  -o crabplay-gnome.pot $(find clients/gnome/src -name '*.rs')
```
