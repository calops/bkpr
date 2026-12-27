"""Verify role consent and exact clipboard bytes on a fresh isolated Android device.

Run inside private user/mount/network/PID namespaces with the mobile-android-lab
shell. Uses real OpenSSH, AndroidKeyStore, ClipboardManager and the native daemon;
no real harness or model/provider service is invoked.
"""

import argparse
import base64
import contextlib
import io
import json
import os
from pathlib import Path
import shlex
import subprocess
import sys
import tempfile
import threading
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))

from PIL import Image, ImageChops
from run import private_env, require, wait_for
from android import ACTIVITY, PACKAGE, fixture_scripts
from push import (boot_device, foreground_control, install, open_settings, private_network, replace,
                  reveal_pairing, tap_foreground)
from push_host import Host, SESSION, SSH_PORT, WORKSPACE
from runtime import OwnedProcesses, digest, native, write_json
from watch import label_control, label_matches

EXPECTED = "first paragraph\n\nπ 🐝 e\u0301\0last line\n".encode()
BLUR = 17  # points; both apps accept 1 to 24 and start with 4
CHANGED = 0.02  # share of the screen that a dialog alters, but the clock and cursor do not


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


def dialog(words, heading, button, *, beside=None):
    """The `button` of the dialog titled `heading`, if `words` read from one capture show both."""
    return label_control(words, button, beside=beside) if label_matches(words, heading) else None


def answer(lab, heading, button, act, trigger, ended, *, beside=None, timeout=35):
    """Call `trigger`, then `act` on `button` as soon as one capture shows the dialog titled `heading`.

    The screen before the request is captured first, so text is read only from a capture that differs from it, and
    nothing else runs before the action. Returns the last capture and when each step happened, on the monotonic clock:
    `before` is the last capture without the dialog and `captured` the first one with it.
    """
    baseline = lab.screenshot()[1].convert("L")
    steps = dict.fromkeys(("before", "captured", "readable", "acted", "acted_by"))
    steps["started"] = time.monotonic()
    trigger()
    while time.monotonic() < steps["started"] + timeout:
        sampled = time.monotonic()
        png, screen, _ = lab.screenshot()
        changed = sum(ImageChops.difference(baseline, screen.convert("L")).histogram()[16:])
        control = None
        if changed > CHANGED * screen.width * screen.height:
            control = dialog(lab.words(screen), heading, button, beside=beside)
        if control:
            steps |= {"captured": sampled, "readable": time.monotonic()}
        else:
            steps["before"] = sampled
        if ended():
            break
        if control:
            steps["acted"] = time.monotonic()
            act(control)
            steps["acted_by"] = time.monotonic()
            break
    return png, steps


# Runs on the device: press Home once the middle of the screen changed and then held still for two captures.
LEAVE = """cd /data/local/tmp
middle() { screencap $1; tail -c +{skip} $1 | head -c {size} | md5sum; }
before=$(middle blank.raw); echo ready; last=; tries=0
while [ $tries -lt 60 ]; do
  tries=$((tries+1)); now=$(middle asked.raw)
  if [ "$now" != "$before" ] && [ "$now" = "$last" ]; then echo press; input keyevent KEYCODE_HOME; echo pressed; exit; fi
  last=$now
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
    script = LEAVE.replace("{skip}", str(17 + height * 37 // 100 * row)).replace("{size}", str(height * 23 // 100 * row))
    steps = dict.fromkeys(("before", "captured", "readable", "acted", "acted_by"))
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
    require(len(raw) == 16 + height * row, f"The capture has {len(raw)} bytes")
    screen = Image.frombytes("RGBA", (width, height), raw[16:]).convert("RGB")
    png = io.BytesIO()
    screen.save(png, format="PNG")
    lab.save("before-home", png.getvalue())
    require(dialog(lab.words(screen), heading, button), "Inconclusive: the capture before Home does not show the whole dialog")
    lab.shell("remove the captures", "rm", "-f", "/data/local/tmp/blank.raw", "/data/local/tmp/asked.raw")
    return png.getvalue(), steps


def since_start(steps):
    """`steps` as seconds after the request was triggered, for a receipt."""
    return {f"{name}_s": None if at is None else round(at - steps["started"], 2)
            for name, at in steps.items() if name != "started"}


def outcome(limit, started, acted, ended):
    """How a read request ended, given that the daemon ends it itself `limit` seconds after `started`."""
    # File times come from a coarser clock, so an end at the limit can read slightly before it.
    at_limit = ended > started + limit - 0.1
    if acted is None or acted >= ended:
        return "expired" if at_limit else "withdrawn"
    # A reply this late can be the limit's own or the action's; both are empty for anything but an approval.
    return "timing unknown" if at_limit else "ended by action"


def read_clipboard(lab, host, button, act, *, save, beside=None, leave=False):
    """Raise one fresh read request, `act` on its dialog's `button`, and return the contents and evidence.

    A pane holds one request at a time, so once the previous request and dialog are gone, the next dialog
    belongs to the request raised here. The actor stores the reply as it arrives, which times the end.
    """
    def pane():
        return host.request(host.session_endpoint, "pane", pane_id=host.pane, request={"op": "inspect"})

    def dismissed():
        return not pane()["clipboard_pending"] and "share clipboard" not in lab.screen_text(lab.screenshot()[1])

    host.emit("clip-ready")
    wait_for(dismissed, "an earlier clipboard request did not clear")
    limit = pane()["capabilities"]["clipboard_timeout_ms"] / 1000
    receipt = host.fifo.with_name(host.fifo.name + ".clipboard.bin")
    receipt.unlink(missing_ok=True)
    heading, ask = "Share clipboard with this terminal?", lambda: trigger(host, "clip-query")
    png, steps = (leave_when_asked(lab, heading, button, ask) if leave
                  else answer(lab, heading, button, act, ask, receipt.exists, beside=beside))
    processed(host, "clip-query")
    lab.save(save, png)
    steps["ended"] = receipt.stat().st_mtime - time.time() + time.monotonic()
    raw = receipt.read_bytes()
    contents = clipboard_reply(raw)
    return contents, {"outcome": outcome(limit, steps["started"], steps["acted"], steps["ended"]), "limit_s": limit,
                      **since_start(steps), "reply_bytes": len(raw), "content_bytes": len(contents or b""),
                      "exact": contents == EXPECTED}


def onboard(lab, host):
    """Create the device key, save the fixture host and attach its session from Home."""
    lab.launch()

    def managing():
        # Android drops a tap that lands while a fresh device relaunches its first activity.
        with contextlib.suppress(TimeoutError):
            lab.tap(foreground_control(lab, "Manage sessions", edge="bottom", save="before-manage", timeout=5), hold_ms=120)
            return foreground_control(lab, "Device SSH key", text_only=True, save="manage-ready", timeout=8)

    wait_for(managing, "Manage sessions did not open", 60)
    tap_foreground(lab, "Create device key", below=("Device SSH key", 500), save="before-create-key")
    public = wait_for(lab.device_key, "real Android public device key")
    config, pin = host.prepare_ssh(public)
    sshd = host.start_ssh("sshd")
    lab.command("forward owned SSH endpoint", *lab.adb, "reverse", f"tcp:{SSH_PORT}", f"tcp:{SSH_PORT}")
    config["address"] = f"localhost:{SSH_PORT}"
    lab.edit_host(config, pin, replace=False, label="consent-host")
    tap_foreground(lab, "Off")
    foreground_control(lab, SESSION, save="connected-session")
    tap_foreground(lab, SESSION)
    lab.key("BACK")
    # Only Home has this button at the bottom: "Manage sessions" also matches "Sessions" at the top.
    foreground_control(lab, "Manage sessions", edge="bottom", save="home-after-back")
    return sshd


def app_files(lab):
    """SHA-256 of every file in the debuggable app's private files directory."""
    listing = lab.shell("hash private app files", "run-as", PACKAGE, "find", "files", "-type", "f",
                        "-exec", "sha256sum", "{}", "+")
    return {path: digest for digest, path in (line.split(maxsplit=1) for line in listing.splitlines())}


def show_blur(lab, save):
    """Open Settings from Home and require the stored blur radius, which is no app's default."""
    open_settings(lab)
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
    show_blur(lab, "before-upgrade-settings")


def upgrade(lab, old, new, proof):
    """Install `new` over the running `old` and require its key, hosts and choices to survive."""
    before, key = app_files(lab), lab.device_key()
    packages = replace(lab, old, new)
    lab.launch()
    # The session card needs the saved host, its pin, the device key and the attached session.
    foreground_control(lab, SESSION, save="upgraded-home")
    require(lab.device_key() == key, "The upgrade replaced the device key")
    show_blur(lab, "upgraded-settings")
    after = app_files(lab)
    require(after["files/appearance.json"] == before["files/appearance.json"], "The upgrade changed the glass preference")
    proof["upgrade"] = {**packages, "files_before": before, "files_after": after}


def exercise(args, root, owned, proof):
    host_root = root / "h"
    host_root.mkdir(mode=0o700, exist_ok=True)
    ca = host_root / "ca.pem"
    owned.command([native("openssl"), "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
                   "-subj", "/CN=Bkpr private consent fixture", "-keyout", host_root / "ca.key", "-out", ca])
    host = Host(args.pair, owned, host_root, ca, proof)
    lab = boot_device(args, root, owned, args.out)
    proof["emulator"] = lab.receipt
    try:
        first = args.upgrade_from or args.apk
        install(lab, first, PACKAGE)
        proof["apk_sha256"] = digest(first)
        onboard(lab, host)
        if args.upgrade_from:
            foreground_control(lab, SESSION, save="before-upgrade-home")
            choose_appearance(lab)
            upgrade(lab, first, args.apk, proof)

        if not args.background_only:
            proof["role_request"] = host.role("coordinator")
            foreground_control(lab, "Assign workspace Coordinator?", text_only=True, save="android-role-consent")
            tap_foreground(lab, "Assign Coordinator")

            def granted():
                role = host.role("coordinator-status")
                return role if role["grant"] else None

            role = wait_for(granted, "Android consent did not grant the role")
            require(role["grant"]["origin"] == "approval" and role["grant"]["holder"]["launch_id"] == proof["source"]["launch_id"],
                    "Android consent did not grant the exact authenticated requester")
            proof["role"] = role

        host.emit("clip-ready")
        tap_foreground(lab, SESSION)
        tap_foreground(lab, WORKSPACE)
        tap_foreground(lab, "processed-clip-ready")
        foreground_control(lab, "Clipboard fixture ready", text_only=True, save="android-terminal-ready")
        before = host.request(host.session_endpoint, "pane", pane_id=host.pane, request={"op": "inspect"})

        png, steps = answer(lab, "Replace system clipboard?", "Copy to clipboard", lab.tap,
                            lambda: trigger(host, "clip-write"), lambda: False)
        lab.save("android-clipboard-write-consent", png)
        proof["clipboard_write"] = since_start(steps)
        require(steps["acted"], "Android did not show the clipboard write")
        processed(host, "clip-write")
        foreground_control(lab, "Clipboard write completed", text_only=True, save="android-clipboard-written")

        # The clipboard now holds the known text, so a request that ends without contents withheld something.
        for label, button, beside in () if args.background_only else (("deny", "Deny", None), ("allow", "Share clipboard", "Deny")):
            contents, evidence = read_clipboard(lab, host, button, lab.tap, beside=beside,
                                                save=f"android-clipboard-read-{label}")
            proof[f"clipboard_{label}"] = evidence
            if label == "allow":
                require(contents == EXPECTED, f"Approved clipboard request did not return the exact bytes: {evidence}")
            else:
                require(not contents, f"Denied clipboard request disclosed contents: {evidence}")
                require(evidence["outcome"] == "ended by action", f"The denial was not shown to end the request: {evidence}")

        after = host.request(host.session_endpoint, "pane", pane_id=host.pane, request={"op": "inspect"})
        require(before["frame"]["size"] == after["frame"]["size"] and before["size_owner"] == after["size_owner"],
                "Clipboard consent changed terminal sizing ownership")
        proof["sizing_unchanged"] = {"size": after["frame"]["size"], "size_owner": after["size_owner"]}

        contents, evidence = read_clipboard(lab, host, "Deny", None, save="android-clipboard-background-consent", leave=True)

        def away():
            shown = {"focused": lab.focused_activity(), "top_resumed": lab.top_resumed_activity()}
            return all(name and PACKAGE not in name for name in shown.values()) and shown

        left = wait_for(away, "Android Home did not background Bkpr")
        proof["clipboard_background"] = evidence | {"foreground_after_home": left}
        require(not contents, f"Backgrounded clipboard request disclosed contents: {evidence}")
        # The time limit also ends a request without contents, so only an earlier end shows a cancellation.
        require(left and evidence["outcome"] == "ended by action",
                f"Inconclusive: the request was not shown to end because the app went to the background: {evidence}")
        lab.launch()

        proof["final_frame"] = lab.save("android-consent-complete", lab.screenshot()[0])
        proof["passed"] = True
        lab.shell("stop owned foreground app", "am", "force-stop", PACKAGE)
        host.stop()
    finally:
        with contextlib.suppress(RuntimeError, subprocess.SubprocessError):
            proof["last_frame"] = lab.save("last-android", lab.screenshot()[0])
        diagnostics = lab.command("collect owned Android diagnostics", *lab.adb, "logcat", "-d", "-v", "threadtime", timeout=20)
        (args.out / "android.log").write_bytes(diagnostics)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("sdk", "pair", "apk", "out"):
        parser.add_argument(f"--{name}", type=lambda path: Path(path).absolute(), required=True)
    parser.add_argument("--upgrade-from", type=lambda path: Path(path).absolute(),
                        help="onboard with this APK, then install --apk over it and continue")
    parser.add_argument("--background-only", action="store_true",
                        help="check only that a clipboard request ends when the app goes to the background")
    parser.add_argument("--ocr", default="tesseract")
    args = parser.parse_args()
    os.umask(0o077)
    args.out.mkdir(mode=0o700, parents=True, exist_ok=False)
    proof = {"passed": False, "network": private_network(), "authority": "real SSH, native role approval and OS clipboard; no model services",
             "scripts": fixture_scripts()}
    with tempfile.TemporaryDirectory(prefix="bkc.", dir="/tmp") as directory:
        root = Path(directory)
        (root / "h").mkdir(mode=0o700)
        owned = OwnedProcesses(private_env(root / "h/e"), args.out)
        try:
            exercise(args, root, owned, proof)
        except BaseException as error:
            proof["failure"] = str(error)
            raise
        finally:
            proof["cleanup"] = owned.close()
            jail = root / "h/jail"
            if jail.exists():
                subprocess.run([native("umount"), "--lazy", jail], check=True, timeout=15)
            write_json(args.out / "acceptance.json", proof)


if __name__ == "__main__":
    main()
