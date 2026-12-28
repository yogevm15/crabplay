#!/bin/bash
# Plays a file and a screen to receivers that others have written: gmediarender
# (DLNA) and UxPlay (AirPlay), which run on this computer meanwhile. Needs these
# two, Xvfb, ffmpeg and a running avahi-daemon:
#
#   sudo apt install gmediarender uxplay avahi-daemon xvfb ffmpeg \
#     gstreamer1.0-libav gstreamer1.0-plugins-{good,bad}
set -eu
cd "$(dirname "$0")/../../.."

dir=$(mktemp -d)
trap 'kill $(jobs -p) 2> /dev/null || true; rm -rf "$dir"' EXIT

# Renderers take no connection at 127.0.0.1.
read -r interface address < <(ip -4 -o route get 192.0.2.1 | sed -E 's/.* dev (\S+).* src (\S+).*/\1 \2/')

# These sinks take the time that a screen and speakers would.
gmediarender -f "Test renderer" -I "$interface" --logfile="$dir/gmediarender.log" \
  --gstout-videosink=fakevideosink --gstout-audiosink=fakeaudiosink > /dev/null &
# It listens on the port after the one it is given.
# What it shows goes into a file.
uxplay -n "Test TV" -nh -p 7100 -vs "filesink location=$dir/shown" -as fakesink > "$dir/uxplay.log" 2>&1 &
Xvfb :98 -screen 0 1280x720x24 2> /dev/null &

ffmpeg -v error -f lavfi -i testsrc2=size=640x360:rate=30:duration=20 \
  -f lavfi -i sine=duration=20 -c:v libx264 -pix_fmt yuv420p -c:a aac "$dir/film.mp4"
timeout 20 bash -c 'until nc -z 127.0.0.1 7101; do sleep 0.2; done'

unset WAYLAND_DISPLAY
if ! RENDERER=$address AIRPLAY=127.0.0.1:7101 SHOWN=$dir/shown FILE=$dir/film.mp4 DISPLAY=:98 \
  cargo test --workspace --test receivers -- --ignored --test-threads=1; then
  tail -n 50 "$dir"/*.log
  exit 1
fi
