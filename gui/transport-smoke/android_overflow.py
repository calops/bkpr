#!/usr/bin/env python3
"""Verify on a fresh isolated Android device that a refused key stops its terminal pane until the user continues.

Run like `android_prompts.py`. A frozen daemon takes no keys, so a real burst fills the app's input queue.
"""

import contextlib
import subprocess
import time

from run import require, wait_for
from android import PACKAGE
from android_chat import BENCH, bench_shell, frozen, inspect_pane, open_shell, shell_line, type_into_shell
from android_checks import check_result, run
from android_prompts import onboard
from push import boot_device, close_keyboard, foreground_control, install, labelled, tap_foreground, tap_shown
from push_host import Host, SESSION
from runtime import digest, native

STOPS, REOPENED = "a refused key stops the pane", "the reopened pane is still stopped"
OTHER, RESUMES = "another pane still takes input", "Continue takes a new command once"
OTHER_BENCH = "Other bench"
NOTICE, CONTINUE = "Some input was not sent", "Continue"
# More keys than the app and its transport hold together, and harmless even if a part of it ran.
BURST = "echo lost cedar birch maple willow alder $((40+2))"
# What the queue holds at least, as the screen shows it.
START = "echo lost"


def selection(args):
    return check_result(args, (STOPS, REOPENED, OTHER, RESUMES))


def screen_rows(host, pane):
    """The rows of the pane that hold anything."""
    rows = ("".join(cell["text"] or " " for cell in row["cells"]).strip()
            for row in inspect_pane(host, pane)["frame"]["rows"])
    return [row for row in rows if row]


def settled_rows(host, pane):
    """The rows of the pane once unchanged for a second: a shell shows keys only after the daemon accepted them."""
    rows, since = None, 0

    def settled():
        nonlocal rows, since
        if (seen := screen_rows(host, pane)) != rows:
            rows, since = seen, time.monotonic()
        return rows if time.monotonic() - since >= 1 else None

    return wait_for(settled, "the shell did not come to rest")


def unchanged(host, pane, expected, seconds=3):
    """Require the pane to show exactly `expected` for `seconds`."""
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        require((rows := screen_rows(host, pane)) == expected, f"The stopped pane changed from {expected} to {rows}")
        time.sleep(0.2)


def keys(lab, text):
    lab.shell("type a burst into the pane", "input", "text", f"'{text.replace(' ', '%s')}'")


def require_stopped(lab, host, pane, rows, save):
    """Require the open pane to show what it kept and to offer Continue, and the shell to get no key, not even Enter."""
    foreground_control(lab, NOTICE, text_only=True)
    foreground_control(lab, START, save=save, text_only=True)
    wait_for(lambda: (node := labelled(lab, CONTINUE)) and node["enabled"] == "true", "Continue stayed disabled")
    keys(lab, "more")
    lab.key("ENTER")
    unchanged(host, pane, rows)
    foreground_control(lab, NOTICE, text_only=True)


def show_only(lab, workspace):
    """Leave the pane and expand only `workspace`, so that its shell is the one `bash` row."""
    close_keyboard(lab)
    lab.key("BACK")
    foreground_control(lab, "New workspace", edge="bottom")
    for name in (BENCH, OTHER_BENCH):
        verbs = ("Expand", "Collapse") if name == workspace else ("Collapse", "Expand")
        shown, wanted = (f"{verb} {name}" for verb in verbs)
        if labelled(lab, shown):
            tap_shown(lab, shown)
        wait_for(lambda: labelled(lab, wanted), f"{name} was not ready to {wanted.split()[0].lower()}")


def check_overflow(lab, host, pane, other, proof):
    """Fill the queue, press Enter, then require that only keys from before the refusal reached the shell."""
    with frozen(host):
        stalled = time.monotonic()
        keys(lab, BURST)
        lab.key("ENTER")
        foreground_control(lab, NOTICE, save="overflow-refused", text_only=True, timeout=5)
    # An accepted key that waits longer than 10 s ends as an unknown delivery instead.
    proof["stalled_seconds"] = round(time.monotonic() - stalled, 1)
    # Continue takes taps once the daemon has answered for everything accepted, so the queue has drained by then.
    wait_for(lambda: (node := labelled(lab, CONTINUE)) and node["enabled"] == "true", "Continue stayed disabled")
    rows = settled_rows(host, pane)
    kept = rows[-1].partition("$")[2].strip()
    require(kept.startswith(START) and kept != BURST and BURST.startswith(kept),
            f"The shell holds {kept!r}, not the start of the burst")
    require(len(rows) == 1, f"The shell ran a line although its Enter came after the refusal: {rows}")
    require_stopped(lab, host, pane, rows, "overflow-stopped")

    show_only(lab, OTHER_BENCH)
    open_shell(lab, host, other, OTHER_BENCH, save="overflow-other")
    type_into_shell(lab, host, other, "echo ", "other", "-$((40+2))")
    lab.key("ENTER")
    foreground_control(lab, "other-42", save="overflow-other-ran", text_only=True)
    unchanged(host, pane, rows)
    show_only(lab, BENCH)
    tap_foreground(lab, "bash", below=(BENCH, 400))
    require_stopped(lab, host, pane, rows, "overflow-reopened")

    tap_shown(lab, CONTINUE)
    wait_for(lambda: not labelled(lab, CONTINUE), "Continue did not go away")
    unchanged(host, pane, rows)
    lab.shell("clear the shell's line", "input", "keycombination", "KEYCODE_CTRL_LEFT", "KEYCODE_U")
    wait_for(lambda: shell_line(host, pane) == "", "the pane took no key after Continue")
    type_into_shell(lab, host, pane, "echo ", "kept", "-$((40+2))")
    lab.key("ENTER")
    foreground_control(lab, "kept-42", save="overflow-continued", text_only=True)
    after = settled_rows(host, pane)
    require(after.count("kept-42") == 1 and not any("lost" in row or "more" in row for row in after),
            f"Expected one new command and nothing replayed: {after}")
    unchanged(host, pane, after)
    proof["overflow"] = {"typed": len(BURST), "reached_the_shell": len(kept), "rows": after}


def exercise(args, root, owned, proof):
    host_root = root / "h"
    ca = host_root / "ca.pem"
    owned.command([native("openssl"), "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
                   "-subj", "/CN=Bkpr private overflow fixture", "-keyout", host_root / "ca.key", "-out", ca])
    host = Host(args.pair, owned, host_root, ca, proof)
    lab = boot_device(args, root, owned, args.out)
    proof["emulator"] = lab.receipt
    try:
        install(lab, args.apk, PACKAGE)
        proof["apk_sha256"] = digest(args.apk)
        onboard(lab, host)
        # Both exist before the session is opened, so that its list has them.
        pane, other = bench_shell(host), bench_shell(host, OTHER_BENCH)
        tap_foreground(lab, SESSION)
        tap_foreground(lab, BENCH)
        open_shell(lab, host, pane, BENCH, save="overflow-ready")
        check_overflow(lab, host, pane, other, proof)
        lab.shell("stop owned foreground app", "am", "force-stop", PACKAGE)
        host.stop()
    finally:
        with contextlib.suppress(RuntimeError, subprocess.SubprocessError):
            proof["last_frame"] = lab.save("last-android", lab.screenshot()[0])
        (args.out / "android.log").write_bytes(
            lab.command("collect owned Android diagnostics", *lab.adb, "logcat", "-d", "-v", "threadtime", timeout=20))


def main():
    run(exercise, __doc__, select=selection)


if __name__ == "__main__":
    main()
