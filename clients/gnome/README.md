# CrabPlay for GNOME

GTK 4 + libadwaita app on `crabplay-core`:

- **Share screen**: through the desktop's screen-sharing portal and PipeWire
  (Wayland). The desktop asks once which screen or window, and every time with
  the option "Always Ask What to Share". On X11 it is the whole screen.
- **Play video** and **play music**: anything ffmpeg plays, chosen in the app,
  dropped onto its window, or opened with it from the file manager. Music is
  shown on the TV as a title card.

TVs are found automatically or added by address, and paired with their PIN when
they have one. The options are kept in `~/.config/crabplay/gnome.ini`.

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

To translate the app, fill in the file that this makes, and install it with
`msgfmt` as `share/locale/<language>/LC_MESSAGES/crabplay-gnome.mo` beside `bin`:

```sh
xgettext --language=C --from-code=UTF-8 -kgettext -kgettext_with -o crabplay-gnome.pot \
  $(find clients/gnome/src -name '*.rs')
```
