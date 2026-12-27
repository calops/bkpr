"""Show a posted PNG inside its Chat message, open it full screen and return, for either mobile app.

Uses a private emulator, SSH server and daemon; no model services, live sessions or user files.
Run it like android_prompts.py, inside the same private namespace wrapper. `--pair` must also hold
the `channel_file_fixture` example of `bkpr-client`.
"""

import contextlib
import json
import socketserver
import subprocess
import sys
import threading
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from run import require, wait_for
from android import PACKAGE
from android_chat import COMPOSER
from android_checks import run
from android_prompts import onboard
from download import make_png
from push import ACTIVITY, boot_device, foreground_control, install, tap_foreground
from push_host import Host, SESSION, WORKSPACE
from runtime import digest, native
from labels import label_control

BODY = "Fixture picture below"
FILE = "bkpr-inline.png"
OUTSIDE = "Outside picture stays closed"


@contextlib.contextmanager
def web_server():
    """A listener the emulator reaches at 10.0.2.2, yielding its port and the connections it saw."""
    seen = []

    class Record(socketserver.BaseRequestHandler):
        def handle(self):
            self.request.settimeout(2)
            with contextlib.suppress(OSError):
                seen.append(self.request.recv(200).decode(errors="replace").splitlines()[:1])

    with socketserver.ThreadingTCPServer(("127.0.0.1", 0), Record) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            yield server.server_address[1], seen
        finally:
            server.shutdown()


def picture_box(screen):
    """Bounds of the one `make_png` gradient on `screen`, or None unless its pixels are really there."""
    step = 4
    small = screen.resize((screen.width // step, screen.height // step), 0)
    pixels = small.load()
    # Red grows rightwards, green downwards and blue is their mean, which no interface colour is.
    found = [(x, y) for y in range(small.height) for x in range(small.width)
             if abs(pixels[x, y][0] - pixels[x, y][1]) > 60
             and abs(sum(pixels[x, y][:2]) / 2 - pixels[x, y][2]) < 8]
    if not found:
        return None
    (left, right), (top, bottom) = ((min(axis) * step, max(axis) * step + step) for axis in zip(*found))
    width, height = right - left, bottom - top
    if min(width, height) < 100 or abs(width - height) > 0.05 * width:
        return None
    for row in range(1, 8):
        for column in range(1, 8):
            x, y = column / 8, row / 8
            wanted = (252 * x, 252 * y, 126 * (x + y))
            actual = screen.getpixel((round(left + width * x), round(top + height * y)))
            if max(abs(a - b) for a, b in zip(actual, wanted)) > 20:
                return None
    return left, top, right, bottom


def body_picture(screen, words):
    """The picture's bounds when it sits between its message's text and the closed attachment card."""
    box, text, card = picture_box(screen), label_control(words, BODY), label_control(words, "Attachments")
    if not (box and text and card) or any(FILE in word["text"] for word in words):
        return None
    above, below = text["text_bounds"], card["text_bounds"]
    return box if above[1] + above[3] <= box[1] and box[3] <= below[1] else None


def viewer_picture(screen, words):
    """The picture's bounds when the app's own full-screen viewer shows it on black under its file name."""
    box = picture_box(screen)
    if not (box and label_control(words, FILE) and label_control(words, "Zoom in")):
        return None
    edges = (screen.getpixel((x, y)) for x in (4, screen.width - 5) for y in (box[1] - 40, box[3] + 40))
    return box if all(max(edge) < 12 for edge in edges) else None


def await_picture(lab, find, name, label):
    """Wait until `find` holds for one capture of the app, keep that capture as `name` and return the bounds."""
    def look():
        if lab.focused_activity() != ACTIVITY:
            return None
        png, screen, _ = lab.screenshot()
        box = find(screen, lab.words(screen))
        return box and (box, png)

    box, png = wait_for(look, label, 40)
    lab.save(name, png)
    return box


def seed_picture(host, seeder, source):
    """Post `source` to #desk with an `attachment:` reference in the body; return the committed attachment."""
    workspace, = (item["id"] for item in host.request(host.session_endpoint, "inspect")["registry"]["workspaces"]
                  if item["name"] == WORKSPACE)
    seeded = json.loads(host.owned.command([seeder, host.session_endpoint, SESSION, workspace, source, FILE,
                                            "image/png", BODY, "--inline-image"], timeout=60).stdout)
    require(seeded["file"]["sha256"] == digest(source), "The posted picture differs from the fixture")
    return seeded["attachment"]


def exercise(args, root, owned, proof):
    host_root = root / "h"
    ca = host_root / "ca.pem"
    seeder = args.pair / "channel_file_fixture"
    require(seeder.is_file(), f"No picture seeder at {seeder}")
    owned.command([native("openssl"), "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
                   "-subj", "/CN=Bkpr private image fixture", "-keyout", host_root / "ca.key", "-out", ca])
    host = Host(args.pair, owned, host_root, ca, proof)
    source = root / FILE
    make_png(source, 0)
    lab = boot_device(args, root, owned, args.out)
    proof["emulator"] = lab.receipt
    try:
        install(lab, args.apk, PACKAGE)
        proof["apk_sha256"] = digest(args.apk)
        onboard(lab, host)
        with web_server() as (port, seen):
            proof["listener"] = seen
            # Without this, no request at all could only mean that the emulator cannot reach the listener.
            lab.shell("reach the listener from Android", f"echo control | nc -w 3 10.0.2.2 {port}")
            wait_for(lambda: seen == [["control"]], "Android could not reach the listener")
            # A report starts notification work in the daemon, which can lock its store against the upload.
            proof["picture"] = {"sha256": digest(source), "attachment": seed_picture(host, seeder, source)}
            host.post_report(f"{OUTSIDE}\n\n![remote](http://10.0.2.2:{port}/outside.png)")

            tap_foreground(lab, SESSION)
            tap_foreground(lab, "Open chat")
            foreground_control(lab, COMPOSER, text_only=True)
            before = await_picture(lab, body_picture, "image-in-body", "the picture did not show inside its message")
            foreground_control(lab, OUTSIDE, save="image-outside", text_only=True)

            center = ((before[0] + before[2]) // 2, (before[1] + before[3]) // 2)
            lab.tap({"label": "the picture", "tap": center})
            shown = await_picture(lab, viewer_picture, "image-viewer", "the picture did not open full screen")
            require(shown[2] - shown[0] > before[2] - before[0], f"The viewer did not enlarge the picture: {shown}")
            lab.key("BACK")
            after = await_picture(lab, body_picture, "image-returned", "Back did not return to the message")
            require(max(abs(a - b) for a, b in zip(before, after)) <= 4,
                    f"Back returned to another position: {before} then {after}")
            proof["bounds"] = {"body": before, "viewer": shown, "returned": after}
            require(seen == [["control"]], f"The app fetched an outside picture: {seen[1:]}")
        proof["passed"] = True
        lab.shell("stop owned foreground app", "am", "force-stop", PACKAGE)
        host.stop()
    finally:
        with contextlib.suppress(RuntimeError, subprocess.SubprocessError):
            proof["last_frame"] = lab.save("last-android", lab.screenshot()[0])
        with contextlib.suppress(RuntimeError, subprocess.SubprocessError):
            (args.out / "android.log").write_bytes(lab.command(
                "collect owned Android diagnostics", *lab.adb, "logcat", "-d", "-v", "threadtime", timeout=20))


if __name__ == "__main__":
    run(exercise, __doc__)
