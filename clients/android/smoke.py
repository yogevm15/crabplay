#!/usr/bin/env python3
"""Opens the app's screens on a new emulator and shares its screen with a receiver.

    smoke.py app-release.apk 10.0.2.2:7001 pictures

CI runs it with UxPlay on the computer, which the emulator sees as 10.0.2.2.
Texts are those of the app and of Android 15.
"""

import html
import re
import subprocess
import sys
import time
from pathlib import Path

APP = "io.github.crabplay"
DUMP = "/data/local/tmp/ui.xml"
PATIENCE = 120
# On a new emulator other apps can be this slow; the app itself must not.
SLOW = " isn't responding"
NEARBY = "Look for Miracast devices nearby"


def adb(*args):
    return subprocess.run(["adb", *args], stdout=subprocess.PIPE, check=True).stdout


def shell(command):
    return adb("shell", command).decode()


def on_screen():
    """Every text and where its middle is."""
    dump = shell(f"rm -f {DUMP}; uiautomator dump {DUMP} > /dev/null 2>&1; cat {DUMP}; true")
    for node in re.findall(r"<node [^>]*>", dump):
        a = dict(re.findall(r'([\w-]+)="([^"]*)"', node))
        x1, y1, x2, y2 = map(int, re.findall(r"\d+", a["bounds"]))
        for text in {a["text"], a["content-desc"]} - {""}:
            yield html.unescape(text), (x1 + x2) // 2, (y1 + y2) // 2


def wait_for(text, tapping=None, typing=None):
    """Waits until `text` shows; until then taps what says `tapping`, or types `typing`."""
    end = time.monotonic() + PATIENCE
    while time.monotonic() < end:
        found = {shown.lower(): (x, y) for shown, x, y in on_screen()}
        slow = any(t.endswith(SLOW) and not t.startswith("crabplay") for t in found)
        if text.lower() in found and not slow:
            print("saw", text, flush=True)
            return
        tap = "wait" if slow else tapping and tapping.lower()
        if tap in found:
            x, y = found[tap]
            shell(f"input tap {x} {y}")
        elif typing:
            # That message can swallow keys: begin again.
            shell(f"input keyevent KEYCODE_MOVE_END {'KEYCODE_DEL ' * len(typing)}; input text {typing}")
        time.sleep(2)
    sys.exit(f"{text!r} did not appear, but {sorted(found)}")


def scroll_to_end():
    """For lists of a few screens."""
    width, height = map(int, re.findall(r"\d+", shell("wm size"))[:2])
    x = width // 2
    for _ in range(5):
        shell(f"input swipe {x} {height * 11 // 20} {x} {height // 4} 200")


def main(apk, receiver, pictures):
    def picture(name):
        Path(pictures, f"{name}.png").write_bytes(adb("exec-out", "screencap", "-p"))

    Path(pictures).mkdir(parents=True, exist_ok=True)
    adb("install", "-r", apk)
    # A launcher that hangs would come back with its message again and again. If the
    # app itself does, its texts are missing.
    shell("settings put global hide_error_dialogs 1")
    # The tree of texts is only read once nothing moves.
    shell("settings put global animator_duration_scale 0")
    shell(f"am start -W -n {APP}/.MainActivity")

    wait_for("Connect by address")
    picture("home")

    wait_for("Resolution", tapping="Settings")
    picture("settings")
    scroll_to_end()
    # Most are that.
    wait_for("MIT", tapping="Open-source licences")
    picture("licences")
    wait_for("Share screen", tapping="Back")

    # Not every emulator has Wi-Fi Direct.
    scroll_to_end()
    if any(text == NEARBY for text, _, _ in on_screen()):
        wait_for("Miracast devices nearby", tapping=NEARBY)
        picture("nearby")
        shell("input keyevent KEYCODE_BACK")
        # With something in the way, the app does not look for them.
        wait_for(NEARBY)

    wait_for("Add", tapping="Connect by address")
    wait_for(receiver, typing=receiver)
    picture("address")
    # What lies behind a dialog does not count as shown.
    wait_for("Share screen", tapping="Add")

    wait_for("Before you start", tapping="Share screen")
    picture("permissions")
    wait_for("While using the app", tapping="Continue")
    wait_for("Allow", tapping="While using the app")
    wait_for("Start", tapping="Allow")
    wait_for("Entire screen", tapping="A single app")
    # While the list is open, only its texts are there.
    wait_for("Start", tapping="Entire screen")
    wait_for("Sharing your screen", tapping="Start")
    time.sleep(5)
    picture("sharing")
    wait_for("Share screen", tapping="Stop")
    picture("stopped")


if __name__ == "__main__":
    main(*sys.argv[1:])
