"""Verify role and channel join consent and exact clipboard bytes on a fresh isolated Android device.

Run inside private user/mount/network/PID namespaces with the mobile-android-lab
shell. Uses real OpenSSH, AndroidKeyStore, ClipboardManager and the native daemon;
no real harness or model/provider service is invoked.
"""

import argparse
import base64
import contextlib
from concurrent.futures import ThreadPoolExecutor
import io
import json
from pathlib import Path
import re
import shlex
import struct
import subprocess
import sys
import threading
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))

from PIL import Image, ImageChops
from run import require, wait_for
from android import ACTIVITY, PACKAGE
from android_checks import check_result, run
from push import (app_nodes, boot_device, choose_download_folder, close_keyboard, foreground_control,
                  glass_unavailable, install, labelled, launch_visible_home, middle, node_labelled, open_settings, replace,
                  reveal_pairing, tap_foreground, tap_shown)
from push_host import Host, SESSION, SSH_PORT, WORKSPACE
from runtime import digest, native
from labels import label_control, label_matches

EXPECTED = "first paragraph\n\nπ 🐝 e\u0301\0last line\n".encode()
BLUR = 17  # points; both apps accept 1 to 24 and start with 4
CHANGED = 0.02  # share of the screen that a dialog alters, but the clock and cursor do not
FOLDER = "BkprUpgrade"
MANAGE, DEVICE_KEY = "Manage sessions", "Device SSH key"
STILL = 0.5  # seconds without a new frame after which a dialog has come to rest: it takes 0.3 to appear
MARGIN = 1  # seconds that must be left before the daemon's own limit for a tap
DIALOG = 33, 65  # percent of the screen's height that holds a clipboard dialog, for a faster reading
DENY_BUTTON, COPY_BUTTON, SHARE_BUTTON = "Deny", "Copy to clipboard", "Share clipboard"
WRITE_HEADING, READ_HEADING = "Replace system clipboard?", "Share clipboard with this terminal?"
APPROVES = {WRITE_HEADING: COPY_BUTTON, READ_HEADING: SHARE_BUTTON}
# Pixels, density and font scale: the same layout as the usual 1080 x 2160 at 420 dpi on 44% of the pixels. Without a
# GPU, an emulator can take over 4 of a clipboard request's 5 seconds to draw its dialog at the usual size.
SMALL_SCREEN = 720, 1440, 280, 1.0
USUAL_SCREEN = "clipboard consent within its time limit at 1080 x 2160"
REFUSE, ROLE, REFUSE_JOIN, JOIN, WRITE, ALLOW, DENY, SHADE, BACKGROUND, RESUME, DELETE, UPGRADE = (
    "Coordinator refusal", "Coordinator approval", "channel join set aside, then refused", "channel join approval",
    "clipboard write", "allow clipboard read", "deny clipboard read",
    "notification shade keeps the live pane", "background clipboard cancellation", "resume live pane and type a key",
    "delete a remote and keep the device key", "preserve Slint settings in Rune")
ROLE_HEADING, JOIN_HEADING = "Assign workspace Coordinator?", "Join channel?"
SHADE_SECONDS = 3  # how long the shade stays open over the pane


def selection(args):
    """The checks of this run. On the small screen it is never a full one, and its receipt names what it leaves open."""
    chosen = mode_selection(args)
    if args.small_screen:
        chosen["mode"] = "small-screen" if chosen["mode"] == "full" else f"{chosen['mode']}-small-screen"
        chosen["skipped_checks"].append(USUAL_SCREEN)
    return chosen


def mode_selection(args):
    upgrade_checks = (UPGRADE,) if args.upgrade_from else ()
    not_applicable = () if args.upgrade_from else (UPGRADE,)
    if args.upgrade_only:
        require(upgrade_checks, "--upgrade-only needs --upgrade-from")
        return check_result(args, upgrade_checks, mode="upgrade-only",
                            skipped=(REFUSE, ROLE, REFUSE_JOIN, JOIN, WRITE, ALLOW, DENY, SHADE, BACKGROUND, RESUME, DELETE),
                            not_applicable=not_applicable)
    if args.role_only:
        return check_result(args, (*upgrade_checks, REFUSE, ROLE, REFUSE_JOIN, JOIN), mode="role-only",
                            skipped=(WRITE, ALLOW, DENY, SHADE, BACKGROUND, RESUME, DELETE),
                            not_applicable=not_applicable)
    if args.background_only:
        return check_result(args, (*upgrade_checks, WRITE, ALLOW, BACKGROUND), mode="background-only",
                            skipped=(REFUSE, ROLE, REFUSE_JOIN, JOIN, DENY, SHADE, RESUME, DELETE), not_applicable=not_applicable)
    return check_result(args, (*upgrade_checks, REFUSE, ROLE, REFUSE_JOIN, JOIN, WRITE, ALLOW, DENY, SHADE, BACKGROUND,
                               RESUME, DELETE),
                        not_applicable=not_applicable)


def trigger(host, command):
    with host.fifo.open("w") as stream:
        stream.write(command + "\n")


def processed(host, command):
    return wait_for(lambda: host.pane_state().get("title") == f"processed-{command}",
                    f"native actor completion for {command}", 30)


def clipboard_reply(raw):
    if not raw:
        return None
    require(raw.startswith(b"\x1b]52;"), f"Unexpected framing in a device response of {len(raw)} bytes")
    _, separator, encoded = raw[5:].partition(b";")
    require(separator, "Clipboard response omitted its selection separator")
    if encoded.endswith(b"\x07"):
        encoded = encoded[:-1]
    elif encoded.endswith(b"\x1b\\"):
        encoded = encoded[:-2]
    else:
        raise RuntimeError("Clipboard response was not completely framed")
    return base64.b64decode(encoded, validate=True)


def set_screen(lab, screen):
    """Stop the app and change the owned emulator's screen; Rune misses a new density while it runs."""
    width, height, density, text = screen
    lab.shell("stop Bkpr", "am", "force-stop", PACKAGE)
    lab.shell("set the screen size", "wm", "size", f"{width}x{height}")
    lab.shell("set the screen density", "wm", "density", density)
    lab.shell("set the text size", "settings", "put", "system", "font_scale", text)
    wait_for(lambda: lab.screenshot()[1].size == (width, height) and lab.display_scale() == density / 160,
             f"Android did not apply {screen}", 30)


def display(lab):
    """The screen and animation speed that Android reports. Rune takes a speed of zero as Reduce Motion."""
    width, height = lab.screenshot()[1].size
    speed = lab.shell("read the animation speed", "settings", "get", "global", "animator_duration_scale")
    return {"width": width, "height": height, "density": round(lab.display_scale() * 160),
            "animator_duration_scale": float(speed)}


def dialog(words, heading, button, *, top=0):
    """The `button` of the clipboard dialog titled `heading`, if `words` read from one capture below `top` show it all."""
    approve = APPROVES[heading]
    # A read's title starts like its button, which only the other button's row tells apart.
    buttons = {approve: label_control(words, approve, 0, top, beside=DENY_BUTTON),
               DENY_BUTTON: label_control(words, DENY_BUTTON, 0, top)}
    return buttons[button] if label_matches(words, heading) and all(buttons.values()) else None


def raw_screen(raw):
    """The picture in the output of Android's `screencap` without `-p`."""
    require(len(raw) > 16, f"The capture has {len(raw)} bytes")
    width, height = struct.unpack("<2I", raw[:8])
    require(len(raw) == 16 + width * height * 4, f"The capture of {width}x{height} has {len(raw)} bytes")
    return Image.frombytes("RGBA", (width, height), raw[16:]).convert("RGB")


def save_screen(lab, label, screen):
    png = io.BytesIO()
    screen.save(png, format="PNG")
    return lab.save(label, png.getvalue())


def clipboard_limit(host):
    """After how many seconds the daemon ends a clipboard request itself."""
    return pane_state(host)["capabilities"]["clipboard_timeout_ms"] / 1000


def presentations(lab, layer, *, timeout=10):
    """When Android showed each recent frame of `layer`, in nanoseconds on the device's clock. This captures nothing."""
    output = lab.shell("read frame times", "dumpsys", "SurfaceFlinger", "--latency", shlex.quote(layer), timeout=timeout)
    rows = [line.split() for line in output.splitlines()[1:]]
    # Zero means no frame, and the largest number a frame that is not on the screen yet.
    return sorted(int(row[1]) for row in rows if len(row) == 3 and 0 < int(row[1]) < 2**63 - 1)


def app_layer(lab):
    """The name of the layer that shows Bkpr's newest frame, as `presentations` takes it."""
    listing = lab.shell("list the surfaces", "dumpsys", "SurfaceFlinger", "--list")
    # Android 15 wraps each name as `RequestedLayerState{NAME parentId=...}`.
    names = {re.sub(r"^RequestedLayerState\{(.*?) parentId=.*$", r"\1", line.strip())
             for line in listing.splitlines() if PACKAGE in line}
    shown = {name: times[-1] for name in names if (times := presentations(lab, name))}
    require(shown, f"No surface of Bkpr has shown a frame: {sorted(names)}")
    return max(shown, key=shown.get)


def await_dialog(lab, host, heading, button, trigger, limit):
    """Call `trigger` and find `button` in the dialog titled `heading`, for at most `limit` seconds.

    A capture can hold the app's drawing up, so each one waits for a frame newer than those of the capture before it.
    A new frame is only a reason to look: the capture must show the whole dialog, and no newer frame may follow for
    `STILL` seconds. The dialog fades and slides in, and Bkpr ignores an approval that starts before it is at rest.
    Android can also hold an answer back. One that is not here by the limit ends the search as `unanswered` and
    shows nothing, least of all that the dialog was at rest.
    The focus is read along with the text.
    Returns the last capture, the button or None, the focused window, and when each step happened on the monotonic clock.
    """
    def capture(timeout):
        return raw_screen(lab.command("capture screen", *lab.adb, "exec-out", "screencap", timeout=timeout))

    def left():
        return max(steps["started"] + limit - time.monotonic(), 0.001)

    def newest():
        return presentations(lab, layer, timeout=left())[-1]

    layer = app_layer(lab)
    screen = capture(10)
    baseline, control, focus = screen.convert("L"), None, None
    top, bottom = (screen.height * percent // 100 for percent in DIALOG)
    seen = presentations(lab, layer)[-1]
    steps = {"started": time.monotonic(), "looks": []}
    trigger()
    wait_for(lambda: pane_state(host)["clipboard_pending"], "the daemon did not hold the clipboard request", limit)
    steps["pending"] = time.monotonic()
    with ThreadPoolExecutor(1) as beside_reading:
        try:
            while not control and time.monotonic() < steps["started"] + limit and pane_state(host)["clipboard_pending"]:
                frame = newest()
                if frame == seen:
                    continue
                look = {"frame": frame - seen, "noticed": time.monotonic()}
                steps["looks"].append(look)
                seen, screen = frame, capture(left())
                look["captured"] = time.monotonic()
                changed = sum(ImageChops.difference(baseline, screen.convert("L")).histogram()[16:])
                if changed > CHANGED * screen.width * screen.height:
                    focused = beside_reading.submit(lab.focused_activity)
                    words = lab.words(screen.crop((0, top, screen.width, bottom)))
                    found, focus = dialog(words, heading, button, top=top), focused.result()
                    look["read"] = time.monotonic()
                    while found and time.monotonic() < look["noticed"] + STILL and newest() == seen:
                        pass
                    if found and newest() == seen:
                        control = found
                    look["settled"] = time.monotonic()
                    look["at_rest"] = control is not None
        except subprocess.TimeoutExpired:
            control, steps["unanswered"] = None, time.monotonic()
    return screen, control, focus, steps


def answer(lab, host, heading, button, trigger, limit):
    """Call `trigger`, then tap `button` once when a capture shows the dialog titled `heading`.

    It does not tap a window without the focus, once the daemon stopped waiting, or within `MARGIN` seconds of `limit`:
    the dialog may be gone. Returns the last capture, when each step happened, and where it tapped with which focus.
    """
    screen, control, focus, steps = await_dialog(lab, host, heading, button, trigger, limit)
    steps |= {"acted": None, "acted_by": None}
    tapped = {**(control or {}), "focused_before": focus}
    if (control and focus == ACTIVITY and pane_state(host)["clipboard_pending"]
            and time.monotonic() < steps["started"] + limit - MARGIN):
        steps["acted"] = time.monotonic()
        lab.shell(f"tap {button}", "input", "tap", *control["tap"])
        steps["acted_by"] = time.monotonic()
    return screen, steps, tapped


# Runs on the device: press Home once the middle of the screen changed and the app drew nothing more for
# `STILL` seconds. Captures can hold the app's drawing up, so none is taken before that. `now` counts
# hundredths of a second, because Android's shell has 32-bit numbers.
LEAVE = """cd /data/local/tmp
middle() { screencap $1; tail -c +{skip} $1 | head -c {size} | md5sum; }
frames() { dumpsys SurfaceFlinger --latency {layer} | md5sum; }
now() { read -r up _ < /proc/uptime; echo ${up%.*}${up#*.}; }
before=$(middle blank.raw); seen=$(frames); echo ready; fresh=; until=$(($(now) + 3000))
while [ $(now) -lt $until ]; do
  newest=$(frames)
  if [ "$newest" != "$seen" ]; then seen=$newest; fresh=1; since=$(now); continue; fi
  if [ -z "$fresh" ] || [ $(($(now) - since)) -lt {still} ]; then continue; fi
  fresh=; shown=$(middle asked.raw)
  if [ "$shown" != "$before" ] && [ "$(frames)" = "$seen" ]; then echo press; input keyevent KEYCODE_HOME; echo pressed; exit; fi
done; echo unchanged"""


def leave_when_asked(lab, heading, button, trigger):
    """Call `trigger`, then go Home as soon as its dialog is up, and return that capture and when each step happened.

    Capturing and reading the screen from the host takes most of the request's time limit on a busy machine, so the
    device watches its own screen. Home answers nothing, so the capture before it is read afterwards, and must show the
    whole dialog. `acted` is when the host heard that Home was about to be pressed.
    """
    width, height = lab.screenshot()[1].size
    require(lab.focused_activity() == ACTIVITY, "Refusing to press Home outside the foreground fixture")
    row = width * 4  # RGBA after a header of 16 bytes
    script = LEAVE
    for name, value in (("layer", shlex.quote(app_layer(lab))), ("still", round(STILL * 100)),
                        ("skip", 17 + height * 37 // 100 * row), ("size", height * 23 // 100 * row)):
        script = script.replace(f"{{{name}}}", str(value))
    steps = dict.fromkeys(("acted", "acted_by"))
    with subprocess.Popen([*lab.adb, "shell", "-T", script], env=lab.env, stdin=subprocess.DEVNULL,
                          stdout=subprocess.PIPE, text=True) as watcher:
        limit = threading.Timer(60, watcher.kill)
        limit.start()
        try:
            heard = lambda: watcher.stdout.readline().strip()
            require(heard() == "ready", "The device could not watch its screen")
            steps["started"] = time.monotonic()
            trigger()
            require(heard() == "press", "Android did not show the request")
            steps["acted"] = time.monotonic()
            require(heard() == "pressed", "Android did not go Home")
            steps["acted_by"] = time.monotonic()
        finally:
            limit.cancel()
            watcher.kill()
    raw = lab.command("read the capture before Home", *lab.adb, "exec-out", "cat", "/data/local/tmp/asked.raw", timeout=30)
    screen = raw_screen(raw)
    save_screen(lab, "before-home", screen)
    require(dialog(lab.words(screen), heading, button), "Inconclusive: the capture before Home does not show the whole dialog")
    lab.shell("remove the captures", "rm", "-f", "/data/local/tmp/blank.raw", "/data/local/tmp/asked.raw")
    return screen, steps, {}


def since_start(steps):
    """`steps` as seconds after the request was triggered, for a receipt."""
    def after(at):
        return None if at is None else round(at - steps["started"], 2)

    times = {f"{name}_s": after(at) for name, at in steps.items() if name not in ("started", "looks")}
    looks = [{"frame_after_ms": look["frame"] // 10**6, "at_rest": look.get("at_rest", False)}
             | {f"{name}_s": after(look[name]) for name in ("noticed", "captured", "read", "settled") if name in look}
             for look in steps.get("looks", ())]
    return times | {"looks": looks}


def outcome(limit, started, acted, ended):
    """How a read request ended, given that the daemon ends it itself `limit` seconds after `started`."""
    # File times come from a coarser clock, so an end at the limit can read slightly before it.
    at_limit = ended > started + limit - 0.1
    if acted is None or acted >= ended:
        return "expired" if at_limit else "withdrawn"
    # A reply this late can be the limit's own or the action's; both are empty for anything but an approval.
    return "timing unknown" if at_limit else "ended by action"


def in_time(steps, limit):
    """Whether the tap had returned before the daemon's own limit."""
    return steps["acted_by"] is not None and steps["acted_by"] < steps["started"] + limit


def approved(evidence):
    """Whether a tap in time ended the request, clearly before the daemon would have."""
    return evidence["acted_in_time"] and evidence["outcome"] == "ended by action"


def write_clipboard(lab, host):
    """Approve one request to put `EXPECTED` on the clipboard. Only a later exact read proves that it arrived."""
    limit = clipboard_limit(host)
    screen, steps, tapped = answer(lab, host, WRITE_HEADING, COPY_BUTTON,
                                   lambda: trigger(host, "clip-write"), limit)
    wait_for(lambda: not pane_state(host)["clipboard_pending"], "the clipboard write request did not end")
    steps["ended"] = time.monotonic()
    save_screen(lab, "android-clipboard-write-consent", screen)
    return {"outcome": outcome(limit, steps["started"], steps["acted"], steps["ended"]),
            "acted_in_time": in_time(steps, limit), "limit_s": limit, **since_start(steps), "tap": tapped}


def read_clipboard(lab, host, button, *, save, leave=False):
    """Raise one fresh read request, tap `button` in its dialog or `leave` for Home, and return the contents and evidence.

    A pane holds one request at a time, so once the previous request and dialog are gone, the next dialog
    belongs to the request raised here. The actor stores the reply as it arrives, which times the end.
    """
    def dismissed():
        return not pane_state(host)["clipboard_pending"] and "share clipboard" not in lab.screen_text(lab.screenshot()[1])

    host.emit("clip-ready")
    wait_for(dismissed, "an earlier clipboard request did not clear")
    limit = clipboard_limit(host)
    receipt = host.fifo.with_name(host.fifo.name + ".clipboard.bin")
    receipt.unlink(missing_ok=True)
    heading, ask = READ_HEADING, lambda: trigger(host, "clip-query")
    screen, steps, tapped = (leave_when_asked(lab, heading, button, ask) if leave
                             else answer(lab, host, heading, button, ask, limit))
    processed(host, "clip-query")
    if not leave:
        # Bkpr also refuses to read the clipboard for a window without the focus.
        tapped["focused_after"] = lab.focused_activity()
    save_screen(lab, save, screen)
    steps["ended"] = receipt.stat().st_mtime - time.time() + time.monotonic()
    raw = receipt.read_bytes()
    contents = clipboard_reply(raw)
    return contents, {"outcome": outcome(limit, steps["started"], steps["acted"], steps["ended"]), "limit_s": limit,
                      "acted_in_time": in_time(steps, limit), **since_start(steps), "tap": tapped,
                      "reply_bytes": len(raw), "content_bytes": len(contents or b""), "exact": contents == EXPECTED}


def check_clipboard(lab, host, proof, *, deny):
    """Approve a write and read the exact text back, then with `deny` refuse one more read."""
    proof["clipboard_write"] = written = write_clipboard(lab, host)
    require(approved(written), f"Inconclusive: the clipboard write was not shown to end by a timely approval: {written}")
    processed(host, "clip-write")
    show_line(lab, "Clipboard write completed", save="android-clipboard-written")

    # The exact text must come back first: only then does a later request without contents show that they were withheld.
    contents, evidence = read_clipboard(lab, host, SHARE_BUTTON, save="android-clipboard-read-allow")
    proof["clipboard_allow"] = evidence
    require(not contents or evidence["outcome"] not in ("expired", "withdrawn"),
            f"The clipboard was shared without an approval: {evidence}")
    require(approved(evidence), f"Inconclusive: the clipboard read was not shown to end by a timely approval: {evidence}")
    require(contents == EXPECTED, f"Approved clipboard request did not return the exact bytes: {evidence}")

    if deny:
        contents, evidence = read_clipboard(lab, host, DENY_BUTTON, save="android-clipboard-read-deny")
        proof["clipboard_deny"] = evidence
        require(not contents, f"Denied clipboard request disclosed contents: {evidence}")
        require(evidence["outcome"] == "ended by action", f"The denial was not shown to end the request: {evidence}")


def open_manage_sessions(lab):
    """Open Manage sessions from Home, tapping again only while Home is still open.

    Android drops a tap that lands while a fresh device relaunches its first activity. The times stay in the receipt.
    """
    began, tapped = time.monotonic(), None
    steps = lab.receipt["manage_sessions"] = {"taps_s": [], "recognized_s": None}

    def opened():
        nonlocal tapped
        nodes = app_nodes(lab)
        if node_labelled(nodes, DEVICE_KEY):
            steps["recognized_s"] = round(time.monotonic() - began, 2)
            lab.save("manage-ready", lab.screenshot()[0])
            return True
        button = node_labelled(nodes, MANAGE)
        if not button or (tapped and time.monotonic() - tapped < 8):
            return False
        lab.save("before-manage", lab.screenshot()[0])
        tapped = time.monotonic()
        steps["taps_s"].append(round(tapped - began, 2))
        lab.tap({"label": MANAGE, "tap": middle(button)}, hold_ms=120)
        return False

    wait_for(opened, "Manage sessions did not open", 60)


def onboard(lab, host, *, slint=False):
    """Create the device key, save the fixture host and attach its session from Home."""
    lab.launch()
    if slint:
        # The upgrade starts on the old app. Don't require Rune's accessibility tree there.
        lab.tap(foreground_control(lab, MANAGE, edge="bottom", save="before-manage"), hold_ms=120)
        foreground_control(lab, DEVICE_KEY, text_only=True, save="manage-ready")
        tap_foreground(lab, "Create device key", below=(DEVICE_KEY, 500), save="before-create-key")
    else:
        open_manage_sessions(lab)
        tap_shown(lab, "Create device key")
    public = wait_for(lab.device_key, "real Android public device key")
    config, pin = host.prepare_ssh(public)
    host.remote = config, pin
    sshd = host.start_ssh("sshd")
    lab.command("forward owned SSH endpoint", *lab.adb, "reverse", f"tcp:{SSH_PORT}", f"tcp:{SSH_PORT}")
    config["address"] = f"localhost:{SSH_PORT}"
    lab.add_host(config, pin, label="consent-host")
    if slint:
        tap_foreground(lab, "Off")
        foreground_control(lab, SESSION, save="connected-session")
        tap_foreground(lab, SESSION)
        lab.key("BACK")
        foreground_control(lab, MANAGE, edge="bottom", save="home-after-back")
        return sshd
    close_keyboard(lab)
    identity = f"{config['username']}@{config['address']}"
    tap_shown(lab, f"Connect to {identity}")
    session_switch = f"{SESSION} on {identity}, running"
    tap_shown(lab, session_switch, timeout=90)
    wait_for(lambda: (node := labelled(lab, session_switch)) and node["checked"] == "true",
             "Fixture session switch did not become checked")
    lab.key("BACK")
    wait_for(lambda: labelled(lab, f"Open session {SESSION}"), "Session did not appear on Home")
    return sshd


class DeviceKey:
    """The device key's place on a fixture server that also takes `password`. Make it before `onboard`."""

    def __init__(self, host, password):
        self.path = Path(host.owned.env["HOME"]) / ".ssh/authorized_keys"
        self.path.parent.mkdir(mode=0o700, exist_ok=True)
        prepare = host.prepare_ssh

        def prepare_ssh(public):
            self.line = b"restrict " + public + b"\n"
            self.allow()
            return prepare(public, password=password)

        host.prepare_ssh = prepare_ssh

    def allow(self):
        self.path.write_bytes(self.line)

    def refuse(self):
        self.path.unlink()

    @staticmethod
    def passwords(out):
        """How many SSH logins the server has accepted with the password."""
        return (out / "sshd.log").read_text(errors="replace").count("Accepted password")


def upgrade_settings(lab):
    """Hash the saved profiles (including their pins), glass and document tree preferences."""
    listing = lab.shell("hash settings to preserve", "run-as", PACKAGE, "sha256sum",
                        "files/host-profile.json", "files/appearance.json", "shared_prefs/attachment-downloads.xml")
    return {path: value for value, path in (line.split(maxsplit=1) for line in listing.splitlines())}


def show_blur(lab, save, *, slint=False):
    """Open Settings from Home and require the stored blur radius, which is no app's default."""
    open_settings(lab, slint=slint)
    for remaining in reversed(range(4)):
        try:
            foreground_control(lab, f"{BLUR} px", save=save, text_only=True, timeout=6)
            break
        except TimeoutError:
            require(remaining, "The app did not show the stored blur radius")
            reveal_pairing(lab)
    lab.key("BACK")
    foreground_control(lab, SESSION)


def choose_appearance(lab):
    """Store a glass preference in the installed app's own format and restart it to read the choice."""
    stored = json.dumps({"glass": True, "blur": BLUR, "tint_percent": 100})
    lab.shell("store a glass preference", "run-as", PACKAGE, "sh", "-c",
              shlex.quote(f"umask 077; printf %s {shlex.quote(stored)} > files/appearance.json"))
    lab.restart()
    show_blur(lab, "before-upgrade-settings", slint=True)


def upgrade(lab, old, new, proof, screen=None):
    """Install `new` over the running `old` and require its key, hosts and choices to survive.

    With `screen`, `new` starts for the first time on that one.
    """
    before, key = upgrade_settings(lab), lab.device_key()
    require(key, "The Slint app did not export a device key before upgrade")
    packages = replace(lab, old, new)
    after_install = upgrade_settings(lab)
    evidence = proof["upgrade"] = {**packages, "files_before": before, "files_after_install": after_install}
    require(before == after_install, "The in-place APK install changed saved preference bytes")
    if screen:
        set_screen(lab, screen)
    proof["display_before_upgrade"], proof["display"] = proof["display"], display(lab)
    # The workspace summary needs the saved host, pin, device key and attachment.
    launch_visible_home(lab, WORKSPACE, save="upgraded-home")
    require(lab.device_key() == key, "The upgrade replaced the device key")
    if int(lab.receipt["sdk"]) < 37:
        open_settings(lab)
        glass_unavailable(lab, "upgraded-glass-unavailable")
        appearance_ui = "unavailable on this device"
    else:
        show_blur(lab, "upgraded-settings")
        open_settings(lab)
        appearance_ui = f"{BLUR} px"
    foreground_control(lab, FOLDER, save="upgraded-download-folder", text_only=True)
    lab.key("BACK")
    foreground_control(lab, SESSION)
    after = upgrade_settings(lab)
    evidence.update(files_after=after, device_key_preserved=True, download_folder=FOLDER, appearance_ui=appearance_ui)
    changed = sorted(path for path, value in before.items() if after.get(path) != value)
    require(not changed, f"The upgrade changed persisted settings: {changed}")


def show_line(lab, line, *, save, timeout=35):
    """Require `line` on the open pane. Read as scattered words, a full pane falls apart at its wide spaces."""
    return foreground_control(lab, line, save=save, text_only=True, form=True, timeout=timeout)


def pane_state(host):
    return host.request(host.session_endpoint, "pane", pane_id=host.pane, request={"op": "inspect"})


def pane_views(state):
    return {view["id"] for view in state["views"] if view["spec"]["visible"] and view["spec"]["input"]}


def resume_pane(lab, host, previous, proof):
    """Require a new input-capable watch after Home and one rendered reply to a key on that pane."""
    show_line(lab, "Clipboard query completed", save="android-pane-resumed", timeout=60)
    views = wait_for(lambda: pane_views(pane_state(host)) - previous,
                     "the resumed pane did not get a fresh input-capable watch", 30)
    # The actor's PTY is raw and does not echo unless it actually receives the key.
    trigger(host, "resume-echo")
    lab.key("X")
    processed(host, "resume-echo")
    show_line(lab, "Pane echoed x", save="android-pane-resumed-echo")
    rows = pane_state(host)["frame"]["rows"]
    echoes = sum("".join(cell["text"] or " " for cell in row["cells"]).strip() == "Pane echoed x" for row in rows)
    require(echoes == 1, f"Expected exactly one echo in the resumed pane, got {echoes}")
    proof["pane_resume"] = {"pane": host.pane, "views_before": sorted(previous),
                            "views_after": sorted(views), "typed": "x", "echoes": echoes}


def decide_role(lab, host, proof):
    """Refuse one Coordinator request, then approve another; the daemon must record exactly those answers."""
    def ask(name):
        request = proof[f"{name}_request"] = host.role("coordinator")
        require(request["state"] == "pending", f"The daemon did not ask for approval: {request}")
        foreground_control(lab, ROLE_HEADING, text_only=True, save=f"android-{name}-consent")
        return request["request_id"]

    def answered(request, state):
        def status():
            role = host.role("coordinator-status")
            return role if role["request"]["state"] != "pending" else None

        role = wait_for(status, f"the daemon got no answer to the request to be {state}")
        require(role["request"]["request_id"] == request and role["request"]["state"] == state,
                f"Expected the request to be {state}: {role}")
        return role

    refused = ask("refusal")
    tap_foreground(lab, DENY_BUTTON)
    proof["refusal"] = answered(refused, "denied")
    require(proof["refusal"]["grant"] is None, "Refusing on Android granted the role")

    request = ask("role")
    require(request != refused, "The daemon asked again with the refused request")
    tap_foreground(lab, "Assign Coordinator")
    role = proof["role"] = answered(request, "approved")
    require(role["grant"] and role["grant"]["origin"] == "approval"
            and role["grant"]["holder"]["launch_id"] == proof["source"]["launch_id"],
            "Android consent did not grant the exact authenticated requester")


def decide_join(lab, host, proof):
    """Set one channel join aside with Back, then refuse it once it is asked anew, and approve another; check the members."""
    user = host.channel_user()
    workspace_id = host.pane_state()["workspace_id"]

    def channels(method, **fields):
        return user(method, [{"method": method, **fields}])[0]

    roster = channels("user_roster", workspace_id=workspace_id, channel_id=None, after=None, limit=8)
    member, = (entry["participant"]["id"] for entry in roster["participants"]
               if (entry.get("binding") or {}).get("launch_id") == proof["source"]["launch_id"])
    proof["channel_join"] = {}
    for approve, name in ((False, "orchard"), (True, "harbor")):
        channel = channels("create", workspace_id=workspace_id, name=name, membership="explicit", members=[],
                           settings={"user_wake": "none", "agent_wake": "none", "attention_questions": False,
                                     "attention_reports": False})["channel"]

        def members():
            return channels("list_explicit_members", channel_id=channel["id"], after=None, limit=8)["members"]

        def join():
            return host.agent_request({"method": "channel_join", "channel_id": channel["id"],
                                       "reason": "Please share fixture history"})

        before = members()
        pending = join()
        require(pending["state"] == "pending" and pending["channel_id"] == channel["id"],
                f"The agent did not get a pending receipt for the exact channel: {pending}")
        require(before == members() == [], "A pending join changed the members")
        foreground_control(lab, JOIN_HEADING, text_only=True, save=f"android-join-{name}-consent")
        foreground_control(lab, name, text_only=True)
        if not approve:
            lab.key("BACK")
            foreground_control(lab, SESSION, save="android-join-set-aside")
            require(join() == pending, "Back answered the join request")
            # Leaving the foreground forgets what was set aside, and the request is still open.
            lab.key("HOME")
            wait_for(lambda: PACKAGE not in (lab.top_resumed_activity() or PACKAGE), "Android Home did not background Bkpr")
            lab.launch()
            foreground_control(lab, JOIN_HEADING, text_only=True, save=f"android-join-{name}-again")
        tap_foreground(lab, "Allow join" if approve else DENY_BUTTON)

        def settled():
            reply = join()
            if reply["state"] == "pending":
                require(reply == pending, "The join request changed while it waited for its answer")
                return None
            return reply

        decision = wait_for(settled, f"the daemon got no answer to the join of #{name}", 30)
        require(decision == ({"state": "member", "channel_id": channel["id"]} if approve
                             else {**pending, "state": "denied"}), f"Unexpected join receipt: {decision}")
        after = members()
        require(after == ([member] if approve else []), f"The join decision changed the wrong members: {after}")
        proof["channel_join"]["approved" if approve else "denied"] = {
            "channel": channel["id"], "request": pending, "decision": decision, "before": before, "after": after}


def check_shade(lab, host, proof):
    """Open and close the notification shade over the pane, whose watch must go on throughout."""
    before = pane_views(pane_state(host))
    require(before, "The pane had no input-capable watch before the notification shade")
    lab.shell("expand the fixture notification shade", "cmd", "statusbar", "expand-notifications")
    focus = wait_for(lambda: (focus := lab.focused_activity()) and "NotificationShade" in focus and focus,
                     "the notification shade did not open")
    resumed = lab.top_resumed_activity()
    require(resumed == ACTIVITY, f"The notification shade left {resumed} resumed")
    seen, end = [], time.monotonic() + SHADE_SECONDS
    while time.monotonic() < end:
        seen.append(pane_views(pane_state(host)))
        time.sleep(0.2)
    lab.save("android-shade", lab.screenshot()[0])
    lab.shell("collapse the fixture notification shade", "cmd", "statusbar", "collapse")
    wait_for(lambda: lab.focused_activity() == ACTIVITY, "Bkpr did not get the focus back from the shade")
    show_line(lab, "Clipboard fixture ready", save="android-shade-closed")
    seen.append(pane_views(pane_state(host)))
    proof["notification_shade"] = {"focused": focus, "top_resumed": resumed, "views": sorted(before),
                                   "samples": len(seen)}
    require(all(views == before for views in seen), f"The notification shade changed the pane's watch: {seen}")


def delete_remote(lab, host, proof):
    """Delete the only remote from its open pane. The device key must stay, and still sign in once it is added again."""
    key = lab.device_key()
    require(key, "There was no device key before deleting the remote")

    # The pane, then the workspaces.
    lab.key("BACK")
    foreground_control(lab, WORKSPACE, save="android-workspaces-before-delete")
    lab.key("BACK")
    foreground_control(lab, MANAGE, edge="bottom")
    open_manage_sessions(lab)
    # The device key's card has a button that starts with the same word.
    tap_foreground(lab, "Delete", beside="Edit", save="android-before-delete")
    tap_foreground(lab, "Delete remote", beside="Cancel", save="android-confirm-delete")
    foreground_control(lab, "No saved remotes", text_only=True, save="android-deleted")
    lab.restart()
    open_manage_sessions(lab)
    foreground_control(lab, "No saved remotes", text_only=True, save="android-deleted-after-restart")
    require(lab.device_key() == key, "Deleting the remote changed the device key")
    config, pin = host.remote
    lab.add_host(config, pin, label="android-readd")
    tap_foreground(lab, "Off")
    # The fixture's server accepts no other key.
    foreground_control(lab, SESSION, save="android-readded-session")
    require(lab.device_key() == key, "Adding the remote again changed the device key")
    proof["remote_delete"] = {"kept_after_restart": True, "device_key_preserved": True,
                              "authenticated_with_original_key": True}


def close(lab, host, proof):
    proof["final_frame"] = lab.save("android-consent-complete", lab.screenshot()[0])
    lab.shell("stop owned foreground app", "am", "force-stop", PACKAGE)
    host.stop()


def exercise(args, root, owned, proof):
    host_root = root / "h"
    host_root.mkdir(mode=0o700, exist_ok=True)
    ca = host_root / "ca.pem"
    owned.command([native("openssl"), "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
                   "-subj", "/CN=Bkpr private consent fixture", "-keyout", host_root / "ca.key", "-out", ca])
    host = Host(args.pair, owned, host_root, ca, proof)
    lab = boot_device(args, root, owned, args.out, api=args.api, gpu=args.gpu)
    proof["emulator"] = lab.receipt
    try:
        screen = SMALL_SCREEN if args.small_screen else None
        # The Slint app stays on the usual screen, where its labels are known to be readable.
        if screen and not args.upgrade_from:
            set_screen(lab, screen)
        proof["display"] = display(lab)
        first = args.upgrade_from or args.apk
        install(lab, first, PACKAGE)
        proof["apk_sha256"] = digest(first)
        onboard(lab, host, slint=bool(args.upgrade_from))
        if args.upgrade_from:
            foreground_control(lab, SESSION, save="before-upgrade-home")
            choose_appearance(lab)
            lab.shell("make the upgrade fixture download folder", "mkdir", "-p", f"/sdcard/{FOLDER}")
            choose_download_folder(lab, FOLDER, save="before-upgrade", slint=True)
            lab.key("BACK")
            foreground_control(lab, SESSION)
            upgrade(lab, first, args.apk, proof, screen)
            if args.upgrade_only:
                close(lab, host, proof)
                return

        if not args.background_only:
            decide_role(lab, host, proof)
            decide_join(lab, host, proof)

        if args.role_only:
            close(lab, host, proof)
            return

        host.emit("clip-ready")
        tap_foreground(lab, SESSION)
        tap_foreground(lab, WORKSPACE)
        tap_foreground(lab, "processed-clip-ready")
        show_line(lab, "Clipboard fixture ready", save="android-terminal-ready")
        if not args.background_only:
            check_shade(lab, host, proof)
        before = pane_state(host)

        check_clipboard(lab, host, proof, deny=not args.background_only)
        after = pane_state(host)
        require(before["frame"]["size"] == after["frame"]["size"] and before["size_owner"] == after["size_owner"],
                "Clipboard consent changed terminal sizing ownership")
        proof["sizing_unchanged"] = {"size": after["frame"]["size"], "size_owner": after["size_owner"]}

        contents, evidence = read_clipboard(lab, host, DENY_BUTTON, save="android-clipboard-background-consent", leave=True)

        def away():
            shown = {"focused": lab.focused_activity(), "top_resumed": lab.top_resumed_activity()}
            return all(name and PACKAGE not in name for name in shown.values()) and shown

        left = wait_for(away, "Android Home did not background Bkpr")
        proof["clipboard_background"] = evidence | {"foreground_after_home": left}
        require(not contents, f"Backgrounded clipboard request disclosed contents: {evidence}")
        # The time limit also ends a request without contents, so only an earlier end shows a cancellation.
        require(left and evidence["outcome"] == "ended by action",
                f"Inconclusive: the request was not shown to end because the app went to the background: {evidence}")
        previous = pane_views(after)
        if not args.background_only:
            require(previous, "The pane did not have input authority before Home")
            wait_for(lambda: not pane_views(pane_state(host)), "the pane kept its input watch after Home")
        lab.launch()
        if not args.background_only:
            resume_pane(lab, host, previous, proof)
            delete_remote(lab, host, proof)

        close(lab, host, proof)
    finally:
        with contextlib.suppress(RuntimeError, subprocess.SubprocessError):
            proof["last_frame"] = lab.save("last-android", lab.screenshot()[0])
        diagnostics = lab.command("collect owned Android diagnostics", *lab.adb, "logcat", "-d", "-v", "threadtime", timeout=20)
        (args.out / "android.log").write_bytes(diagnostics)


def main():
    options = argparse.ArgumentParser(add_help=False)
    options.add_argument("--upgrade-from", type=lambda path: Path(path).absolute(),
                         help="onboard with this Slint APK, then install the Rune APK given to --apk")
    options.add_argument("--api", default="35", help="Android API level of the system image in --sdk")
    options.add_argument("--gpu", choices=("swiftshader", "lavapipe"), default="swiftshader",
                         help="owned emulator renderer; check the actual selection in emulator.log")
    only = options.add_mutually_exclusive_group()
    only.add_argument("--upgrade-only", action="store_true",
                      help="verify only the Slint-to-Rune upgrade and the preferences it preserves")
    only.add_argument("--role-only", action="store_true",
                      help="check only that finger taps refuse and approve a Coordinator and a channel join")
    only.add_argument("--background-only", action="store_true",
                      help="check that a clipboard request ends when the app goes to the background")
    options.add_argument("--small-screen", action="store_true",
                         help="keep the layout but draw 44%% of the pixels; leaves clipboard timing at the usual size open")
    run(exercise, __doc__, options, select=selection,
        authority="real SSH, native role and channel join approval and OS clipboard; no model services")


if __name__ == "__main__":
    main()
