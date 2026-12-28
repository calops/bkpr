"""Verify what a return to Bkpr shows and keeps, on a fresh isolated Android device.

Run like `android_prompts.py`. One boot covers a workspace list that catches up, a pane tapped before its remote is
back, a workspace read that fails after the chat was opened, and a password that is asked for on every visit.
"""

import argparse
import contextlib
import os
from pathlib import Path
import re
import signal
import sqlite3
import subprocess
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))

from run import require, wait_for
from android import PACKAGE
from android_chat import COMPOSER, accepted, send, stored, write
from android_checks import check_result, run
from android_fixes import DRAFTS, LINE, draft_panes, open_drafts, tap_row
from android_keyboard import mask_dots
from android_prompts import SMALL_SCREEN, DeviceKey, display, onboard, set_screen
from push import (app_nodes, background, boot_device, editor, foreground_control, install, labelled, middle,
                  node_labelled, sign_in_with_password, tap_foreground, tap_shown)
from push_host import Host, SESSION, WORKSPACE
from runtime import digest, native

PANE = "draft-01"
ADDED = "Added while away"
PASSWORD = "DisposableFixturePassword29"
CHAT = f"Open chat for {WORKSPACE}"
ASKED = "SSH password"
CATCHES_UP, EARLY_TAP, LATE_FAILURE, ASKED_AGAIN = "catches up", "early tap", "late failure", "asked again"
READ_LIMIT = 30  # seconds until the app gives up on one workspace read
GPU_DEVICES = {"lavapipe": "llvmpipe", "swiftshader": "SwiftShader Device"}


def listed(lab, workspace):
    return labelled(lab, f"Expand {workspace}") or labelled(lab, f"Collapse {workspace}")


def catches_up(lab, host, proof):
    """The open workspace list reads again by itself, and shows what changed meanwhile."""
    open_drafts(lab)
    require(not listed(lab, ADDED), f"{ADDED} is already listed")
    background(lab)
    spec = {"argv": [str(native("bash")), "--noprofile", "--norc"], "cwd": str(host.root), "title": "added",
            "home": str(host.root / "added-home"), "isolated_environment": True,
            "size": {"cols": 80, "rows": 24, "cell_width": 8, "cell_height": 16}}
    host.request(host.session_endpoint, "workspace_create", name=ADDED, initial=spec)
    lab.launch()
    wait_for(lambda: listed(lab, ADDED), "the open list did not show the new workspace", 60)
    require(listed(lab, DRAFTS), "The open list lost a workspace")
    lab.save("list-caught-up", lab.screenshot()[0])
    proof["catches_up"] = True


def enabled_drafts_pane(nodes):
    """The actionable pane row in the expanded Drafts list, not its title on the pane page."""
    if not node_labelled(nodes, f"Collapse {DRAFTS}"):
        return None
    actionable = (node for node in nodes
                  if node["enabled"] == "true" and node["clickable"] == "true" and node["bounds"] != "[0,0][0,0]")
    return node_labelled(actionable, PANE)


def early_tap(lab, out, sshd, proof):
    """A pane tapped while its remote reconnects leaves the list and that connection alone."""
    open_drafts(lab)
    background(lab)
    moves = proof.setdefault("scrolls", [])
    # The kernel still accepts connections for the frozen server, which then says nothing.
    os.kill(sshd.pid, signal.SIGSTOP)
    try:
        logins = accepted(out)
        lab.launch()
        wait_for(lambda: labelled(lab, "Offline"), "the retained view did not show an offline marker", 15)
        tap_row(lab, PANE, moves)
        time.sleep(3)
        lab.save("tapped-early", lab.screenshot()[0])
        offline_pane = labelled(lab, PANE)
        require(offline_pane and listed(lab, DRAFTS), "Tapping a pane early left the workspace list")
        require(offline_pane["enabled"] == "false", "A pane offered a live action while its remote was offline")
        require(editor(lab, LINE) is None, "A pane opened without a connection")
        require(accepted(out) == logins, "Inconclusive: the frozen server accepted a login")
    finally:
        os.kill(sshd.pid, signal.SIGCONT)
    wait_for(lambda: accepted(out) > logins, "the remote did not come back by itself", 60)

    row = wait_for(lambda: enabled_drafts_pane(app_nodes(lab)),
                   "the Drafts pane row did not become available after reconnecting", 60)
    moves.append({"row": PANE, "tapped": row["bounds"]})
    lab.tap({"label": PANE, "tap": middle(row)})
    wait_for(lambda: editor(lab, LINE), "the pane did not open once its remote was back", 60)
    lab.save("opened-after-reconnect", lab.screenshot()[0])
    proof["early_tap"] = {"logins": [logins, accepted(out)]}


def workspace_chat(lab, capture, timeout):
    """Require a rendered workspace and wait for its exact chat action to stop moving."""
    foreground_control(lab, WORKSPACE, save=capture, text_only=True, timeout=timeout)
    previous = None

    def settled():
        nonlocal previous
        chat = labelled(lab, CHAT)
        bounds = chat["bounds"] if chat and chat["enabled"] == "true" else None
        stable = bounds and bounds != "[0,0][0,0]" and bounds == previous
        previous = bounds
        return chat if stable else None

    return wait_for(settled, f"{CHAT} did not settle on the workspace list", timeout)


def late_failure(lab, host, proof):
    """A workspace read that fails after the chat was opened closes nothing and loses no draft."""
    text = "late rowan post"
    tap_foreground(lab, SESSION)
    before_chat = workspace_chat(lab, "list-before-read", 40)
    lab.key("BACK")
    foreground_control(lab, "Manage sessions", edge="bottom")
    time.sleep(3)  # Home reads its own summaries first.
    before = host.dispatches()
    # Every connection names its session first, so those opened now never hear back.
    host.withhold_receipt(SESSION)
    try:
        tap_foreground(lab, SESSION)
        started = time.monotonic()
        wait_for(lambda: host.dispatches() > before, "the app did not read the workspaces again")
        time.sleep(3)
    finally:
        (host.root / "withhold").unlink()
    held_chat = workspace_chat(lab, "read-held", 10)
    require(held_chat["bounds"] == before_chat["bounds"],
            f"The held read moved the cached chat action from {before_chat['bounds']} to {held_chat['bounds']}")
    tap_shown(lab, CHAT)
    foreground_control(lab, COMPOSER, text_only=True)
    opened = time.monotonic() - started
    require(opened < READ_LIMIT - 2, f"Inconclusive: the chat opened only {opened:.0f} s after the read began")
    write(lab, text)
    time.sleep(max(0, started + READ_LIMIT + 8 - time.monotonic()))
    draft = editor(lab, COMPOSER)
    lab.save("read-failed-late", lab.screenshot()[0])
    require(draft and draft["text"] == text, f"The late failure changed the open chat: {draft}")
    require(stored(host, text) == 0, "The draft was posted by itself")
    send(lab, text)
    wait_for(lambda: stored(host, text), "the chat could not post after the late failure")
    time.sleep(3)
    require(stored(host, text) == 1, "The post was stored more than once")
    proof["late_failure"] = {"chat_opened_after_s": round(opened, 1),
                             "withheld_dispatches": host.dispatches() - before,
                             "chat_action_bounds": held_chat["bounds"]}


def asked_again(lab, out, keys, proof):
    """A password typed for one visit is asked for again on the next, and never sent by itself."""
    open_drafts(lab)
    background(lab)
    keys.refuse()
    lab.launch()
    before = keys.passwords(out)
    sign_in_with_password(lab, PASSWORD, save_prompt="password-asked")
    foreground_control(lab, "Connected", save="password-connected", text_only=True, timeout=60)
    first = keys.passwords(out)
    require(first > before, "The visit did not sign in with the password")
    lab.key("BACK")
    open_drafts(lab)
    background(lab)

    left = keys.passwords(out)
    lab.launch()
    foreground_control(lab, ASKED, save="password-asked-again", text_only=True, timeout=60)
    time.sleep(3)
    # Accessibility never tells a password's text, so count the dots drawn for it.
    seen = wait_for(lambda: editor(lab, "Password"), "the password form has no field")
    dots = mask_dots(lab.screenshot()[1], seen["bounds"], lab.display_scale())
    require(dots == 0, f"The password form was already filled in with {dots} characters")
    require(keys.passwords(out) == left, "The app sent the password of an earlier visit")
    proof["asked_again"] = {"password_logins": [before, first, left]}

    # The next return finds the key accepted and asks nothing.
    background(lab)
    keys.allow()
    logins = accepted(out)
    lab.launch()
    foreground_control(lab, "Connected", save="key-accepted-again", text_only=True, timeout=60)
    require(accepted(out) > logins and keys.passwords(out) == left, "The return did not sign in with the device key")


def verify_gpu(requested, log, receipt):
    """Record the emulator's selected renderer and reject a silent fallback."""
    output = log.read_text(errors="replace")
    modes = re.search(r"vulkan_mode_selected:(\S+) gles_mode_selected:(\S+)", output)
    device = re.search(r"Selecting Vulkan device: ([^\r\n]+)", output)
    receipt["gpu"] = {"requested": requested, "vulkan": modes[1] if modes else None,
                      "gles": modes[2] if modes else None, "device": device[1] if device else None}
    require(modes and modes[1] == requested and device and device[1].startswith(GPU_DEVICES[requested]),
            f"Emulator did not confirm {requested}: {receipt['gpu']}")


def exercise(args, root, owned, proof):
    host_root = root / "h"
    ca = host_root / "ca.pem"
    owned.command([native("openssl"), "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
                   "-subj", "/CN=Bkpr private resume fixture", "-keyout", host_root / "ca.key", "-out", ca])
    host = Host(args.pair, owned, host_root, ca, proof)
    keys = DeviceKey(host, PASSWORD)
    lab = boot_device(args, root, owned, args.out, hardware_keyboard=False, gpu=args.gpu)
    proof["emulator"], proof["stages"], failures = lab.receipt, {}, []
    try:
        verify_gpu(args.gpu, args.out / "emulator.log", lab.receipt)
        if args.small_screen:
            set_screen(lab, SMALL_SCREEN)
        proof["display"] = display(lab)
        install(lab, args.apk, PACKAGE)
        proof["apk_sha256"] = digest(args.apk)
        sshd = onboard(lab, host)
        draft_panes(host, 1)
        for name, stage, *arguments in ((CATCHES_UP, catches_up, host), (EARLY_TAP, early_tap, args.out, sshd),
                                        (LATE_FAILURE, late_failure, host), (ASKED_AGAIN, asked_again, args.out, keys)):
            lab.shell("stop Bkpr", "am", "force-stop", PACKAGE)
            lab.launch()
            try:
                stage(lab, *arguments, proof)
            except (RuntimeError, OSError, ValueError, LookupError, AttributeError, sqlite3.Error,
                    subprocess.SubprocessError) as error:
                failures.append(f"{name}: {error}")
                proof["stages"][name] = str(error)
                with contextlib.suppress(RuntimeError, subprocess.SubprocessError):
                    lab.save(f"failed-{name.replace(' ', '-')}", lab.screenshot()[0])
            else:
                proof["stages"][name] = "passed"
            print("stage", name, proof["stages"][name], flush=True)
        require(not failures, "; ".join(failures))
        lab.shell("stop owned foreground app", "am", "force-stop", PACKAGE)
        host.stop()
    finally:
        with contextlib.suppress(RuntimeError, subprocess.SubprocessError):
            proof["last_frame"] = lab.save("last-android", lab.screenshot()[0])
        (args.out / "android.log").write_bytes(
            lab.command("collect owned Android diagnostics", *lab.adb, "logcat", "-d", "-v", "threadtime", timeout=20))


def main():
    options = argparse.ArgumentParser(add_help=False)
    options.add_argument("--gpu", choices=GPU_DEVICES, default="lavapipe",
                         help="emulator renderer (default: lavapipe; use swiftshader to reproduce its presentation issue)")
    options.add_argument("--small-screen", action="store_true",
                         help="run all checks at 720 × 1440 and 280 dpi instead of the usual emulator resolution")
    run(exercise, __doc__, options,
        select=lambda args: check_result(args, (CATCHES_UP, EARLY_TAP, LATE_FAILURE, ASKED_AGAIN),
                                         mode="small-screen" if args.small_screen else "full"))


if __name__ == "__main__":
    main()
