"""Pick, post and save a file through Android's own document pickers, for either mobile app.

Uses a private emulator, SSH server and daemon; no model services, live sessions or user files.
Run it like android_prompts.py, inside the same private namespace wrapper.
"""

import argparse
import contextlib
import sqlite3
import subprocess
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from run import require, wait_for
from android import PACKAGE
from android_chat import COMPOSER, run, store_path
from android_fixes import app_nodes, middle, node_labelled
from android_prompts import onboard
from push import (ACTIVITY, boot_device, foreground_control, install, native_xml, open_settings,
                  select_text, tap_foreground)
from push_host import Host, SESSION
from runtime import digest, native

NAME = "bkpr-pick.txt"
FOLDER = "BkprPicked"


def posted_file(host):
    """Name and size of every file attached to a durable post."""
    with contextlib.closing(sqlite3.connect(f"file:{store_path(host)}?mode=ro", uri=True, timeout=10)) as store:
        # A file stops expiring once a post carries it.
        return store.execute("SELECT json_extract(descriptor,'$.file.display_name'), byte_len FROM channel_files"
                             " WHERE expires_ms IS NULL").fetchall()


def last_post(host):
    with contextlib.closing(sqlite3.connect(f"file:{store_path(host)}?mode=ro", uri=True, timeout=10)) as store:
        return store.execute("SELECT CAST(body AS TEXT) FROM posts ORDER BY rowid DESC LIMIT 1").fetchone()[0]


def native_step(lab, name, action):
    """Run one step in an Android system screen, keeping what it looked like."""
    lab.save(name, lab.screenshot()[0])
    try:
        action()
    except TimeoutError:
        (lab.output / f"{name}.xml").write_bytes(
            b"\n".join(repr(node.attrib).encode() for node in native_xml(lab).iter("node")))
        raise


def check_jump(lab, host, proof, *, row_only=False):
    """The jump circle follows real scroll distance: none beside a post that fits, one above the end of many."""
    jump, latest = "Jump to latest message", "latest linden reply"

    def chat(name, toggle, offered):
        """Wait until one reading of the page shows the attachments `toggle` and only the `offered` circle."""
        def seen():
            nodes = app_nodes(lab)
            circle = node_labelled(nodes, jump)
            return nodes if (not toggle or node_labelled(nodes, toggle)) and bool(circle) == offered else None

        try:
            nodes = wait_for(seen, f"{name}: expected {toggle or 'the chat'} with jump circle {offered}")
        finally:
            lab.save(name, lab.screenshot()[0])
        return nodes

    for name, state, toggled in (("closed", "collapsed", True), ("open", "expanded", True),
                                 ("closed-again", "collapsed", False)):
        nodes = chat(f"attachments-{name}", f"Attachments, 1, {state}", False)
        if toggled:
            lab.tap({"label": "Attachments", "tap": middle(node_labelled(nodes, f"Attachments, 1, {state}"))})
    if row_only:
        proof["jump"] = "none beside a post that fits"
        return
    # Opening attachments keeps the page where it is, so these grow it past its end without moving it.
    for name in ("maple", "cedar", "birch"):
        host.post_report("\n\n".join(f"{name} line {line}" for line in range(14)))
    host.post_report(latest)

    def take(name):
        nodes = chat(f"{name}-offered", None, True)
        require(latest not in lab.screen_text(lab.screenshot()[1]), "The circle shows beside the latest post")
        lab.tap({"label": jump, "tap": middle(node_labelled(nodes, jump))})
        foreground_control(lab, latest, text_only=True)
        chat(f"{name}-taken", None, False)

    take("jump-grown")
    width, height = lab.screenshot()[1].size
    lab.swipe("scroll up through the chat", (width // 2, height * 2 // 5), (width // 2, height * 7 // 10))
    take("jump-scrolled")
    proof["jump"] = "only with somewhere to go, and it goes there"


def exercise(args, root, owned, proof):
    host_root = root / "h"
    ca = host_root / "ca.pem"
    owned.command([native("openssl"), "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
                   "-subj", "/CN=Bkpr private file fixture", "-keyout", host_root / "ca.key", "-out", ca])
    host = Host(args.pair, owned, host_root, ca, proof)
    lab = boot_device(args, root, owned, args.out)
    proof["emulator"] = lab.receipt
    try:
        install(lab, args.apk, PACKAGE)
        proof["apk_sha256"] = digest(args.apk)
        source = root / NAME
        source.write_bytes(b"picked through Android\n" * 4096)
        lab.command("copy the fixture file to the emulator", *lab.adb, "push", source, f"/sdcard/Download/{NAME}")
        lab.shell("make a folder to choose", "mkdir", "-p", f"/sdcard/{FOLDER}")
        lab.shell("index the fixture file", "content", "call", "--uri", "content://media", "--method", "scan_volume",
                  "--arg", "external_primary")
        onboard(lab, host)
        tap_foreground(lab, SESSION)
        tap_foreground(lab, "Open chat")

        composer = foreground_control(lab, COMPOSER, save="files-chat")
        screen = lab.screenshot()[1]
        side = lambda points: round(screen.width - points * lab.display_scale())
        lab.tap(composer)
        wait_for(lab.settled_keyboard, "the keyboard did not open")
        # The emulator's own keyboard decides the case, so tap its letters instead of injecting them.
        for key, (x, y) in {"h": (0.6, 0.745), "i": (0.744, 0.67)}.items():
            lab.tap({"label": f"on-screen {key}", "tap": (round(screen.width * x), round(screen.height * y))})
        time.sleep(1)
        lab.save("files-keyboard", lab.screenshot()[0])
        lab.key("BACK")
        wait_for(lambda: not lab.settled_keyboard(), "the keyboard did not close")

        lab.tap({"label": "Attach a file", "tap": (side(90), composer["tap"][1])})
        wait_for(lambda: lab.focused_activity() not in (None, ACTIVITY), "the document picker did not open")
        time.sleep(1)
        native_step(lab, "files-picker", lambda: select_text(lab, NAME))
        wait_for(lambda: lab.focused_activity() == ACTIVITY, "the document picker did not return")
        # The chip shows the name while uploading too; Send works only once it is staged.
        foreground_control(lab, NAME, save="files-draft", text_only=True)

        def posted():
            lab.tap({"label": "Send", "tap": (side(40), composer["tap"][1])})
            time.sleep(1)
            return posted_file(host)

        proof["attached"] = wait_for(posted, "the picked file was not posted", 60)
        require(proof["attached"] == [(NAME, source.stat().st_size)], "Another file was posted")
        proof["body"] = body = last_post(host)
        require(body.startswith("Hi") and "File 1" in body, f"Expected a capital and the file marker, got {body!r}")
        foreground_control(lab, "Attachments", save="files-posted", text_only=True)
        if args.jump_only or args.row_only:
            check_jump(lab, host, proof, row_only=args.row_only)
            proof["passed"] = True
            lab.shell("stop owned foreground app", "am", "force-stop", PACKAGE)
            host.stop()
            return

        lab.shell("restart Bkpr at Home", "am", "force-stop", PACKAGE)
        lab.launch()
        open_settings(lab)
        tap_foreground(lab, "Choose folder", save="files-settings")
        wait_for(lambda: lab.focused_activity() not in (None, ACTIVITY), "the folder picker did not open")
        time.sleep(1)
        native_step(lab, "files-folder", lambda: select_text(lab, FOLDER))
        native_step(lab, "files-folder-open", lambda: select_text(lab, "Use this folder"))
        native_step(lab, "files-folder-grant", lambda: select_text(lab, "Allow"))
        wait_for(lambda: lab.focused_activity() == ACTIVITY, "the folder picker did not return")
        foreground_control(lab, FOLDER, save="files-folder-chosen", text_only=True)

        lab.shell("restart Bkpr with its saved folder", "am", "force-stop", PACKAGE)
        lab.launch()
        tap_foreground(lab, SESSION)
        tap_foreground(lab, "Open chat")
        tap_foreground(lab, "Attachments")
        tap_foreground(lab, "Save file", save="files-save")
        with contextlib.suppress(TimeoutError):
            select_text(lab, "Allow", resource=":id/permission_allow_button")

        def saved():
            with contextlib.suppress(RuntimeError, subprocess.SubprocessError):
                return lab.shell("hash the saved file", "sha256sum", f"/sdcard/{FOLDER}/{NAME}").split()[0]
            return None

        require(wait_for(saved, "the file was not saved in the chosen folder", 40) == digest(source),
                "The saved file differs from the picked one")
        proof["saved_in_folder"] = FOLDER
        proof["passed"] = True
        lab.shell("stop owned foreground app", "am", "force-stop", PACKAGE)
        host.stop()
    finally:
        with contextlib.suppress(RuntimeError, subprocess.SubprocessError):
            proof["last_frame"] = lab.save("last-android", lab.screenshot()[0])


def main():
    options = argparse.ArgumentParser(add_help=False)
    options.add_argument("--jump-only", action="store_true", help="After posting, check only the attachments and jump circle")
    options.add_argument("--row-only", action="store_true", help="After posting, check only the attachments of a chat that fits")
    run(exercise, __doc__, options)


if __name__ == "__main__":
    main()
