"""Pick, post and save a file through Android's own document pickers, for either mobile app.

Uses a private emulator, SSH server and daemon; no model services, live sessions or user files.
Run it like android_prompts.py, inside the same private namespace wrapper.
"""

import argparse
import contextlib
import re
import sqlite3
import subprocess
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from run import require, wait_for
from android import PACKAGE
from android_chat import COMPOSER, store_path
from android_checks import check_result, run
from android_images import picture_box
from android_prompts import onboard
from download import make_png
from push import (ACTIVITY, app_nodes, boot_device, choose_download_folder, foreground_control, install, labelled,
                  middle, native_step, node_labelled, select_text, tap_foreground, tap_shown)
from push_host import Host, SESSION
from runtime import digest, native

NAME, PICTURE = "bkpr-pick.txt", "bkpr-pick.png"
FOLDER = "BkprPicked"
PICK, SAVE = "pick and post a file", "choose the download folder and save"
CAPTIONS = "tapped captions show a picture and save a file"
FITTING, SCROLLED = "attachments in a chat that fits", "jump after chat grows and scrolls"


def selection(args):
    if args.row_only:
        return check_result(args, (PICK, FITTING), mode="row-only", skipped=(SCROLLED, SAVE, CAPTIONS))
    if args.jump_only:
        return check_result(args, (PICK, FITTING, SCROLLED), mode="jump-only", skipped=(SAVE, CAPTIONS))
    if args.captions_only:
        return check_result(args, (PICK, CAPTIONS), mode="captions-only", skipped=(FITTING, SCROLLED, SAVE))
    return check_result(args, (PICK, SAVE), mode="save-only", skipped=(FITTING, SCROLLED, CAPTIONS))


def posted_file(host):
    """Name and size of every file attached to a durable post."""
    with contextlib.closing(sqlite3.connect(f"file:{store_path(host)}?mode=ro", uri=True, timeout=10)) as store:
        # A file stops expiring once a post carries it.
        return store.execute("SELECT json_extract(descriptor,'$.file.display_name'), byte_len FROM channel_files"
                             " WHERE expires_ms IS NULL ORDER BY 1").fetchall()


def last_post(host):
    with contextlib.closing(sqlite3.connect(f"file:{store_path(host)}?mode=ro", uri=True, timeout=10)) as store:
        return store.execute("SELECT CAST(body AS TEXT) FROM posts ORDER BY rowid DESC LIMIT 1").fetchone()[0]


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


def check_captions(lab, source, proof):
    """Tap each caption in the post body: it opens the picture's card and preview, and saves the other file."""
    require(picture_box(lab.screenshot()[1]) is None, "The picture showed before its caption was tapped")

    def tap_link(name):
        """Tap the one link that is called exactly `name`. Plain text and split links have no such node."""
        def link():
            found = [node for node in app_nodes(lab)
                     if node.get("content-desc") == name and node["clickable"] == "true"]
            return found[0] if len(found) == 1 else None

        lab.tap({"label": name, "tap": middle(wait_for(link, f"the post has no single link {name!r}"))})

    tap_link("Image 2")

    def shown():
        # The card also has a thumbnail, beside its buttons. The preview is below them.
        node = labelled(lab, "Hide preview")
        if not node:
            return None
        png, screen, _ = lab.screenshot()
        top = int(re.findall(r"-?\d+", node["bounds"])[3])
        box = picture_box(screen.crop((0, top, screen.width, screen.height)))
        return box and ((box[0], box[1] + top, box[2], box[3] + top), png)

    box, png = wait_for(shown, "tapping the picture's caption did not show it", 40)
    lab.save("caption-picture", png)
    tap_link("File 1")
    require_saved(lab, source)
    lab.save("caption-file", lab.screenshot()[0])
    proof["captions"] = {"picture": box, "saved": source.name}


def require_saved(lab, source):
    """Answer Android's question about notifications if it asks, then require the exact file in the chosen folder."""
    with contextlib.suppress(TimeoutError):
        select_text(lab, "Allow", resource=":id/permission_allow_button")

    def saved():
        with contextlib.suppress(RuntimeError, subprocess.SubprocessError):
            return lab.shell("hash the saved file", "sha256sum", f"/sdcard/{FOLDER}/{source.name}").split()[0]
        return None

    require(wait_for(saved, "the file was not saved in the chosen folder", 40) == digest(source),
            "The saved file differs from the picked one")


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
        sources = [source]
        if args.captions_only:
            sources.append(root / PICTURE)
            make_png(sources[-1], 0)
        for each in sources:
            lab.command("copy a fixture file to the emulator", *lab.adb, "push", each, f"/sdcard/Download/{each.name}")
        lab.shell("make a folder to choose", "mkdir", "-p", f"/sdcard/{FOLDER}")
        lab.shell("index the fixture file", "content", "call", "--uri", "content://media", "--method", "scan_volume",
                  "--arg", "external_primary")
        onboard(lab, host)
        tap_foreground(lab, SESSION)
        tap_foreground(lab, "Open chat")

        composer = foreground_control(lab, COMPOSER, save="files-chat")
        screen = lab.screenshot()[1]
        lab.tap(composer)
        wait_for(lab.settled_keyboard, "the keyboard did not open")
        # The emulator's own keyboard decides the case, so tap its letters instead of injecting them.
        for key, (x, y) in {"h": (0.6, 0.745), "i": (0.744, 0.67)}.items():
            lab.tap({"label": f"on-screen {key}", "tap": (round(screen.width * x), round(screen.height * y))})
        time.sleep(1)
        lab.save("files-keyboard", lab.screenshot()[0])
        lab.key("BACK")
        wait_for(lambda: not lab.settled_keyboard(), "the keyboard did not close")

        for each in sources:
            tap_shown(lab, "Attach file")
            wait_for(lambda: lab.focused_activity() not in (None, ACTIVITY), "the document picker did not open")
            native_step(lab, f"files-picker-{each.suffix[1:]}", lambda: select_text(lab, each.name))
            wait_for(lambda: lab.focused_activity() == ACTIVITY, "the document picker did not return")
            foreground_control(lab, each.name, save=f"files-draft-{each.suffix[1:]}", text_only=True)

        # The app keeps Attach and Send disabled until the last file is uploaded.
        tap_shown(lab, "Send message")
        proof["attached"] = wait_for(lambda: posted_file(host), "the picked file was not posted", 60)
        require(proof["attached"] == sorted((each.name, each.stat().st_size) for each in sources),
                "Other files were posted")
        proof["body"] = body = last_post(host)
        # One count numbers all files of a post.
        markers = ("File 1", "Image 2")[:len(sources)]
        require(body.startswith("Hi") and all(marker in body for marker in markers),
                f"Expected a capital and {markers}, got {body!r}")
        foreground_control(lab, "Attachments", save="files-posted", text_only=True)
        if args.jump_only or args.row_only:
            check_jump(lab, host, proof, row_only=args.row_only)
            lab.shell("stop owned foreground app", "am", "force-stop", PACKAGE)
            host.stop()
            return

        lab.shell("restart Bkpr at Home", "am", "force-stop", PACKAGE)
        lab.launch()
        # Android's picker opens in the folder used last, so choosing this one earlier would hide the files to attach.
        choose_download_folder(lab, FOLDER, save="files")

        lab.shell("restart Bkpr with its saved folder", "am", "force-stop", PACKAGE)
        lab.launch()
        tap_foreground(lab, SESSION)
        tap_foreground(lab, "Open chat")
        if args.captions_only:
            foreground_control(lab, "Attachments", text_only=True)
            check_captions(lab, source, proof)
        else:
            tap_foreground(lab, "Attachments")
            tap_foreground(lab, "Save file", save="files-save")
            require_saved(lab, source)
            proof["saved_in_folder"] = FOLDER
        lab.shell("stop owned foreground app", "am", "force-stop", PACKAGE)
        host.stop()
    finally:
        with contextlib.suppress(RuntimeError, subprocess.SubprocessError):
            proof["last_frame"] = lab.save("last-android", lab.screenshot()[0])
        (args.out / "android.log").write_bytes(
            lab.command("collect owned Android diagnostics", *lab.adb, "logcat", "-d", "-v", "threadtime", timeout=20))


def main():
    options = argparse.ArgumentParser(add_help=False)
    modes = options.add_mutually_exclusive_group()
    modes.add_argument("--jump-only", action="store_true", help="After posting, check only the attachments and jump circle")
    modes.add_argument("--row-only", action="store_true", help="After posting, check only the attachments of a chat that fits")
    modes.add_argument("--captions-only", action="store_true", help="After posting, check only the captions in its body")
    run(exercise, __doc__, options, select=selection)


if __name__ == "__main__":
    main()
