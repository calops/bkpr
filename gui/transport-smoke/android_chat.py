"""Verify chat delivery, reconnection and terminal input on a fresh isolated Android device.

Run like `android_prompts.py`, whose fixture and onboarding it shares. Posts are counted in the
private daemon's own store, so a duplicate or lost post can't hide behind the rendered chat.
"""

import argparse
import contextlib
import os
from pathlib import Path
import re
import shlex
import signal
import sqlite3
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))

from run import private_env, require, wait_for
from android import PACKAGE, fixture_scripts, normalized_text
from android_prompts import onboard
from push import background, boot_device, foreground_control, install, private_network, tap_foreground
from push_host import Host, SESSION, WORKSPACE
from runtime import OwnedProcesses, digest, native, write_json

COMPOSER = "Message #desk"
UNCONFIRMED = "Delivery unconfirmed"
BENCH = "Typing bench"


def store_path(host):
    path, = (Path(host.owned.env["XDG_STATE_HOME"]) / "bkpr").rglob("channels.sqlite3")
    return path


def stored(host, text):
    """How many durable posts have exactly this body."""
    with contextlib.closing(sqlite3.connect(f"file:{store_path(host)}?mode=ro", uri=True, timeout=10)) as store:
        return store.execute("SELECT count(*) FROM posts WHERE CAST(body AS TEXT)=?", (text,)).fetchone()[0]


def descendants(root):
    """PIDs below one owned process, deepest first."""
    children = {}
    for entry in Path("/proc").iterdir():
        if entry.name.isdecimal():
            with contextlib.suppress(OSError):
                parent = int((entry / "stat").read_text().rpartition(")")[2].split()[1])
                children.setdefault(parent, []).append(int(entry.name))
    found, queue = [], [root]
    while queue:
        below = children.get(queue.pop(), [])
        found += below
        queue += below
    return found[::-1]


def accepted(out):
    """How many SSH logins the fixture server has accepted."""
    return (out / "sshd.log").read_text(errors="replace").count("Accepted publickey")


def sever(sshd):
    """Drop every live SSH connection without stopping the listener."""
    sessions = descendants(sshd.pid)
    require(sessions, "No foreground SSH connection to sever")
    for pid in sessions:
        with contextlib.suppress(ProcessLookupError):
            os.kill(pid, signal.SIGKILL)
    return len(sessions)


def panes(host):
    return host.request(host.session_endpoint, "inspect")["registry"]["panes"]


def inspect_pane(host, pane):
    return host.request(host.session_endpoint, "pane", pane_id=pane, request={"op": "inspect"})


def input_views(state):
    """IDs of the displayed views the daemon lets type into this pane."""
    return {view["id"] for view in state["views"] if view["spec"]["visible"] and view["spec"]["input"]}


def shell_ready(text, header, state, earlier):
    """Whether screen `text` shows a waiting shell under `header`, in a pane that now takes the app's keys.

    `state` is the daemon's own view of that exact pane. Views in `earlier` predate this opening.
    """
    # Both apps draw the pane before its input grant, and say so in these notices.
    if any(notice in text for notice in ("opening pane", "enabling input", "input is not ready")):
        return False
    rows = ["".join(cell["text"] or " " for cell in row["cells"]).strip() for row in state["frame"]["rows"]]
    prompt = next((row for row in reversed(rows) if row), "")
    return (re.fullmatch(r"bash-[\d.]+\$", prompt) is not None and normalized_text(prompt) in text
            and normalized_text(header) in text and bool(input_views(state) - earlier))


def open_shell(lab, host, pane, workspace, save=None):
    """Open the `bash` row of an expanded workspace and wait until that pane takes keys."""
    row = foreground_control(lab, "bash", below=(workspace, 400), save=save)
    earlier = input_views(inspect_pane(host, pane))
    lab.tap(row)
    wait_for(lambda: shell_ready(lab.screen_text(lab.screenshot()[1]), f"{workspace} bash", inspect_pane(host, pane), earlier),
             "the pane did not become ready for input", 30)


def write(lab, text, label=COMPOSER):
    """Focus the composer named `label` and type `text`."""
    tap_foreground(lab, label)
    lab.shell("type into the composer", "input", "text", text.replace(" ", "%s"))


def send(lab, text, save=None):
    # The keyboard underlines the last word and the caret follows it, which OCR misreads.
    draft = foreground_control(lab, text.rpartition(" ")[0], save=save)
    width = lab.screenshot()[1].width
    lab.tap({"label": "Send", "tap": (round(width - 40 * lab.display_scale()), draft["tap"][1])})


def check_chat(args, lab, host, sshd, proof):
    """Post from an open, empty chat through lost connections, and count what the daemon stored."""
    write(lab, "plain cedar post")
    send(lab, "plain cedar post", save="chat-draft")
    wait_for(lambda: stored(host, "plain cedar post"), "the first post was not stored")
    foreground_control(lab, COMPOSER, save="chat-posted", text_only=True)
    host.post_report("agent birch reply")
    foreground_control(lab, "agent birch reply", save="chat-live", text_only=True)

    proof["severed_idle"] = sever(sshd)
    foreground_control(lab, "backend confirmations", save="confirmations-lost", text_only=True)
    tap_foreground(lab, "Close")
    host.post_report("agent maple reply while away")
    tap_foreground(lab, "Retry", save="chat-stopped")
    foreground_control(lab, "agent maple reply while away", save="chat-reconnected", text_only=True, timeout=60)

    # A frozen daemon can't accept the connection a post needs, so nothing was dispatched.
    write(lab, "frozen alder post")
    os.kill(host.daemon.pid, signal.SIGSTOP)
    try:
        send(lab, "frozen alder post")
        time.sleep(1.5)
        proof["severed_connecting"] = sever(sshd)
        time.sleep(0.5)
    finally:
        os.kill(host.daemon.pid, signal.SIGCONT)
    foreground_control(lab, "early eof", save="chat-not-sent", text_only=True, timeout=60)
    require(stored(host, "frozen alder post") == 0, "A post reported as not sent was stored")
    proof["not_sent"] = True
    tap_foreground(lab, "frozen alder")
    lab.shell("select the draft", "input", "keycombination", "KEYCODE_CTRL_LEFT", "KEYCODE_A")
    lab.key("DEL")
    tap_foreground(lab, "Retry")

    # The daemon commits this post, but its receipt never reaches the app.
    host.withhold_receipt("held willow post")
    write(lab, "held willow post")
    send(lab, "held willow post")
    wait_for(lambda: stored(host, "held willow post"), "the held post was not committed")
    lab.save("chat-sending", lab.screenshot()[0])
    proof["severed_sending"] = sever(sshd)
    foreground_control(lab, UNCONFIRMED, save="chat-unconfirmed", text_only=True, timeout=60)
    logins = accepted(args.out)
    time.sleep(6)
    require(accepted(args.out) == logins, "An unconfirmed post opened another connection by itself")
    tap_foreground(lab, "Discard draft")
    tap_foreground(lab, "Retry", save="chat-discarded")
    write(lab, "later aspen post")
    send(lab, "later aspen post")
    wait_for(lambda: stored(host, "later aspen post"), "posting did not resume after the reconnect", 60)

    background(lab)
    host.post_report("agent rowan reply in background")
    lab.launch()
    foreground_control(lab, "agent rowan reply in background", save="chat-resumed", text_only=True, timeout=60)
    proof["stored"] = {text: stored(host, text) for text in
                       ("plain cedar post", "held willow post", "later aspen post")}
    proof["dispatches"] = host.dispatches()
    require(proof["dispatches"] == 1, f"The held post was dispatched {proof['dispatches']} times")
    require(set(proof["stored"].values()) == {1}, f"Posts were not stored exactly once: {proof['stored']}")


def check_held_keys(lab, host, pane, out):
    """A held letter repeats until its release, and a held Backspace then erases all of it."""
    def line():
        rows = ["".join(cell["text"] or " " for cell in row["cells"]).strip()
                for row in inspect_pane(host, pane)["frame"]["rows"]]
        return next((row for row in reversed(rows) if row), "").partition("$")[2].strip()

    def settled():
        seen = line()
        time.sleep(1)
        return seen if line() == seen else None

    require(line() == "", f"The shell already holds {line()!r}")
    letter = lab.hold_hardware("KEY_X", 1.5, out / "held-letter-kernel.txt")
    # Android's own recent key events show whether it repeated the key, whatever the app made of them.
    (out / "held-letter-android.txt").write_text(lab.shell("read Android's recent input", "dumpsys", "input", timeout=20))
    lab.save("held-letter", lab.screenshot()[0])
    held = wait_for(settled, "the shell shows no letter, or the held one went on after its release")
    require(len(held) >= 5 and set(held) == {"x"}, f"Holding x typed {held!r}")
    erase = lab.hold_hardware("KEY_BACKSPACE", 3, out / "held-backspace-kernel.txt")
    left = wait_for(lambda: (seen := settled()) is not None and [seen], "the held Backspace went on after its release")[0]
    lab.save("held-backspace", lab.screenshot()[0])
    require(left == "", f"Holding Backspace left {left!r}")
    return {"letter": letter, "typed": len(held), "backspace": erase, "left_after_backspace": len(left)}


def held_keys_pane(host):
    """Start the shell for the held keys through the daemon, as making one in the app is checked elsewhere."""
    spec = {"argv": [str(native("bash")), "--noprofile", "--norc"], "cwd": str(host.root), "title": "bash",
            "home": str(host.root / "bench-home"), "isolated_environment": True,
            "size": {"cols": 80, "rows": 24, "cell_width": 8, "cell_height": 16}}
    known = {pane["id"] for pane in panes(host)}
    host.request(host.session_endpoint, "workspace_create", name=BENCH, initial=spec)
    pane, = {pane["id"] for pane in panes(host)} - known
    return pane


def check_shells(args, lab, host, sshd, proof):
    """From a session, start a shell and a workspace, and type into its pane before and after a lost connection."""
    # The chat's own title has this name too, and can still be drawn while Back leaves it.
    tap_foreground(lab, WORKSPACE, beside="Open chat")
    tap_foreground(lab, "New shell", save="workspace-before-shell")
    wait_for(lambda: len(panes(host)) == 2, "New shell did not start a pane")
    foreground_control(lab, "2 running panes", save="shell-created", text_only=True)
    known = {pane["id"] for pane in panes(host)}
    tap_foreground(lab, "New workspace", edge="bottom")
    name = foreground_control(lab, "Workspace name")
    name["tap"][1] += round(28 * lab.display_scale())
    lab.tap(name)
    lab.shell("name the workspace", "input", "text", BENCH.replace(" ", "%s"))
    tap_foreground(lab, "Create")
    foreground_control(lab, "1 running pane", save="workspace-created", text_only=True)
    bench, = {pane["id"] for pane in panes(host)} - known
    tap_foreground(lab, BENCH)
    for attempt in ("first", "after-cut"):
        # The fixture's hardware keyboard types straight into the terminal.
        open_shell(lab, host, bench, BENCH, save=f"bench-{attempt}")
        # Injected keys have no gaps, and the shared transport refuses more than 16 at once.
        for part in ("echo%s", attempt, "-$((40+2))"):
            lab.shell("type into the pane", "input", "text", shlex.quote(part))
        lab.key("ENTER")
        foreground_control(lab, f"{attempt}-42", save=f"terminal-{attempt}", text_only=True)
        if attempt == "first":
            proof["held_keys"] = check_held_keys(lab, host, bench, args.out)
        sever(sshd)
        # The confirmation watch reports its own loss, over the page, if it ends before the pane's.
        def ended():
            seen = lab.screen_text(lab.screenshot()[1])
            return next((text for text in ("backend confirmations", "pane watch ended") if text in seen), None)

        if wait_for(ended, "the pane did not report its lost connection") == "backend confirmations":
            tap_foreground(lab, "Close")
        foreground_control(lab, "Pane watch ended: native", save=f"terminal-cut-{attempt}", text_only=True)
        foreground_control(lab, "Connected", save=f"reconnected-{attempt}", text_only=True)
        lab.key("BACK")
        # Each page lists the next one's names, so first wait for the button only that page has.
        foreground_control(lab, "Manage sessions", edge="bottom")
        tap_foreground(lab, SESSION)
        foreground_control(lab, "New workspace", edge="bottom")
        if attempt == "first":
            tap_foreground(lab, BENCH, save="session-reopened")


def exercise(args, root, owned, proof):
    host_root = root / "h"
    ca = host_root / "ca.pem"
    owned.command([native("openssl"), "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
                   "-subj", "/CN=Bkpr private chat fixture", "-keyout", host_root / "ca.key", "-out", ca])
    host = Host(args.pair, owned, host_root, ca, proof)
    lab = boot_device(args, root, owned, args.out, machine=root / "qmp")
    proof["emulator"] = lab.receipt
    try:
        install(lab, args.apk, PACKAGE)
        proof["apk_sha256"] = digest(args.apk)
        sshd = onboard(lab, host)
        if args.held_keys_only:
            pane = held_keys_pane(host)
            tap_foreground(lab, SESSION)
            tap_foreground(lab, BENCH)
            open_shell(lab, host, pane, BENCH, save="held-workspace")
            proof["held_keys"] = check_held_keys(lab, host, pane, args.out)
        else:
            tap_foreground(lab, SESSION)
            tap_foreground(lab, "Open chat")
            foreground_control(lab, COMPOSER, save="chat-empty", text_only=True)
            if not args.shells_only:
                check_chat(args, lab, host, sshd, proof)
            lab.key("BACK")
            check_shells(args, lab, host, sshd, proof)
        proof["passed"] = True
        lab.shell("stop owned foreground app", "am", "force-stop", PACKAGE)
        host.stop()
    finally:
        with contextlib.suppress(RuntimeError, subprocess.SubprocessError):
            proof["last_frame"] = lab.save("last-android", lab.screenshot()[0])
        (args.out / "android.log").write_bytes(
            lab.command("collect owned Android diagnostics", *lab.adb, "logcat", "-d", "-v", "threadtime", timeout=20))


def run(exercise, description, *options):
    """Run `exercise(args, root, owned, proof)` against an owned fixture root and keep its receipt."""
    parser = argparse.ArgumentParser(description=description, parents=options)
    for name in ("sdk", "pair", "apk", "out"):
        parser.add_argument(f"--{name}", type=lambda path: Path(path).absolute(), required=True)
    parser.add_argument("--ocr", default="tesseract")
    args = parser.parse_args()
    os.umask(0o077)
    args.out.mkdir(mode=0o700, parents=True, exist_ok=False)
    proof = {"passed": False, "network": private_network(), "authority": "real SSH and native daemon; no model services",
             "scripts": fixture_scripts()}
    with tempfile.TemporaryDirectory(prefix="bkh.", dir="/tmp") as directory:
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


def main():
    options = argparse.ArgumentParser(add_help=False)
    options.add_argument("--shells-only", action="store_true", help="Open the chat, but check only shells and workspaces")
    options.add_argument("--held-keys-only", action="store_true",
                         help="Check only held hardware keys, in a shell the daemon starts")
    run(exercise, __doc__, options)


if __name__ == "__main__":
    main()
