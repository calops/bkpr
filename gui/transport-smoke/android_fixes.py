"""Prove the promotion fixes that only a real device can show, on a fresh isolated Android device.

Run like `android_keyboard.py`, with `--documents` naming the fixture's document provider. Each stage starts from a
freshly launched app and is recorded on its own, so a failed one doesn't hide the others. Below API 31 only the
device key's export is checked: there Android can't tell an absent key from a failed lookup.
"""

import argparse
import contextlib
import hashlib
import json
from pathlib import Path
import re
import shlex
import sqlite3
import subprocess
import sys
import time
from xml.etree import ElementTree

sys.path.insert(0, str(Path(__file__).resolve().parent))

from run import require, wait_for
from android import ACTIVITY, PACKAGE
from android_chat import COMPOSER, accepted, inspect_pane, run, sever, store_path
from android_keyboard import center, created, editor, field
from android_prompts import onboard
from push import (boot_device, foreground_control, install, leave_app, native_xml, restart_adbd, tap_foreground,
                  tap_native_element)
from push_host import Host, SESSION
from runtime import digest, native

DOCUMENTS = "dev.bkpr.fixture"
ROOT = "Bkpr fixture"
ODD, LATE = "bkpr-odd.txt", "bkpr-late.txt"
STALE = "ecdsa-sha2-nistp256 c3RhbGU= stale-export"
EXPORT = "files/device.pub"
LINE = "Type into pane"
HELD = 16  # panes whose unsent text the app holds
DRAFTS = "Drafts"
STAGES = "confirmed absence", "attachments", "kept line", "list place", "resume watching", "full store", "failed lookup"


def app_shell(lab, label, script):
    return lab.shell(label, "run-as", PACKAGE, "sh", "-c", shlex.quote(script))


def export(lab):
    """The exported public key, or None when there is none."""
    seen = app_shell(lab, "read the exported key", f"if test -e {EXPORT}; then echo present; cat {EXPORT}; fi")
    return seen.partition("\n")[2].strip() if seen.startswith("present") else None


def stale_export(lab):
    """Leave an export without a key, as an interrupted deletion would."""
    app_shell(lab, "store a stale export", f"umask 077; mkdir -p files && printf %s {shlex.quote(STALE)} > {EXPORT}")
    require(export(lab) == STALE, "The stale export was not stored")


def app_nodes(lab):
    """What accessibility reports of the foreground app, or nothing while the screen is changing."""
    if lab.focused_activity() != ACTIVITY:
        return []
    try:
        return [node.attrib for node in native_xml(lab).iter("node") if node.get("package") == PACKAGE]
    except (RuntimeError, subprocess.TimeoutExpired, ElementTree.ParseError):
        return []


def labelled(lab, label):
    """The first node whose label is `label`, alone or followed by its details."""
    return node_labelled(app_nodes(lab), label)


def node_labelled(nodes, label):
    names = lambda node: (node.get("content-desc", ""), node.get("text", ""))
    return next((node for node in nodes
                 if any(name == label or name.startswith(f"{label},") for name in names(node))), None)


def middle(node):
    left, top, right, bottom = map(int, re.findall(r"-?\d+", node["bounds"]))
    return (left + right) // 2, (top + bottom) // 2


def tap_shown(lab, label, timeout=40):
    """Tap the control `label` where it already is."""
    lab.tap({"label": label, "tap": middle(wait_for(lambda: labelled(lab, label), f"{label} is not shown", timeout))})


def tap_row(lab, label, moves, timeout=90):
    """Tap the list row `label`, scrolling the page down and then up until it is clear of the page's edges.

    `moves` keeps every swipe with the rows and picture before and after it, also when a later one succeeds. A row
    out of reach is never tapped, and a page that ignores its swipes fails.
    """
    width, height = lab.screenshot()[1].size
    down, seen, still = True, None, 0

    def rows(nodes):
        return {name: node["bounds"] for node in nodes if (name := node.get("content-desc"))}

    def picture(when):
        return lab.save(f"swipe-{len(moves):02}-{label}-{when}", lab.screenshot()[0])

    def reachable():
        nonlocal down, seen, still
        nodes = app_nodes(lab)
        # Android reports a row outside the viewport with empty bounds, which say nothing of where it is.
        node = node_labelled([row for row in nodes if row["bounds"] != "[0,0][0,0]"], label)
        page = rows(nodes)
        if not page:
            return None
        if seen is not None:
            still = 0 if page != seen else still + 1
            moves[-1] |= {"after": page, "after_png": picture("after"), "moved": page != seen}
        y = node and middle(node)[1]
        # An end of the page can hold a row near its edge, which must still be clear of the system's bar.
        if node and (0.2 * height < y < 0.8 * height or still > 1 and 0.1 * height < y < 0.9 * height):
            return node
        require(still < 3, f"The page ignored {still} swipes toward {label}")
        if node:
            down = y >= 0.5 * height
        elif still == 2:
            down = not down
        start, end = (0.65, 0.35) if down else (0.35, 0.65)
        swipe = (width // 2, round(height * start)), (width // 2, round(height * end))
        seen = page
        moves.append({"row": label, "swipe": swipe, "before": page})
        moves[-1]["before_png"] = picture("before")
        lab.swipe(f"scroll to {label}", *swipe)
        time.sleep(0.5)
        return None

    row = wait_for(reachable, f"{label} is not on the page", timeout)
    y = middle(row)[1]
    moves.append({"row": label, "tapped": row["bounds"]})
    # Left of the button that floats over the page's right side.
    lab.tap({"label": label, "tap": (round(width * 0.3), y)})


# Attachments

def documents(lab, method):
    seen = lab.shell(f"{method} the fixture document", "content", "call", "--uri",
                     f"content://{DOCUMENTS}.control", "--method", method)
    return tuple(map(int, re.search(r"opened-(\d+)-served-(\d+)", seen).groups()))


def files(host):
    """Every file the daemon holds for a post or an upload."""
    with contextlib.closing(sqlite3.connect(f"file:{store_path(host)}?mode=ro", uri=True, timeout=10)) as store:
        rows = store.execute("SELECT descriptor, byte_len, expires_ms IS NULL FROM channel_files").fetchall()
    return [{**json.loads(row)["file"], "byte_len": size, "posted": bool(posted)} for row, size, posted in rows]


def open_picker(lab):
    composer = foreground_control(lab, COMPOSER)
    width = lab.screenshot()[1].width
    lab.tap({"label": "Attach file", "tap": (round(width - 90 * lab.display_scale()), composer["tap"][1])})
    wait_for(lambda: lab.focused_activity() not in (None, ACTIVITY), "the document picker did not open")
    return composer


def choose(lab, name, save):
    """Choose `name` in Android's own picker, going to the fixture's documents first."""
    def step():
        try:
            rows = [node.attrib for node in native_xml(lab).iter("node")]
        except (RuntimeError, subprocess.TimeoutExpired, ElementTree.ParseError):
            return False
        def row(key, value):
            return next((row for row in rows if row.get(key) == value), None)
        if document := row("text", name):
            lab.save(save, lab.screenshot()[0])
            tap_native_element(lab, document, f"choose {name}")
            return True
        if target := row("text", ROOT) or row("content-desc", "Show roots"):
            tap_native_element(lab, target, "go to the fixture's documents")
            time.sleep(1)
        return False

    wait_for(step, f"the picker did not list {name}", 60)
    wait_for(lambda: lab.focused_activity() == ACTIVITY, "the document picker did not return")


def replaced(lab, process, count, save):
    """Require one new Activity in the same process, with the chat still open."""
    wait_for(lambda: created(lab) > count, "Android did not replace the activity")
    foreground_control(lab, COMPOSER, save=save, text_only=True)
    require(lab.process() == process, "The app restarted instead of replacing its activity")
    require(created(lab) == count + 1, "The activity was replaced more than once")


def nothing_attached(lab, host, name):
    time.sleep(3)
    shown = lab.screen_text(lab.screenshot()[1])
    require(name.partition(".")[0].replace("-", " ") not in shown, f"{name} was attached after its request ended")
    require(not files(host), f"{name} was uploaded after its request ended")
    left = app_shell(lab, "list private copies", "if test -d cache/bkpr-uploads; then find cache/bkpr-uploads -type f; fi")
    require(not left, f"A private copy was left behind: {left}")


def font_weight(lab, value):
    # The activity doesn't handle this setting itself, so Android replaces it.
    lab.shell("change the font weight", "settings", "put", "secure", "font_weight_adjustment", value)


def attachments(lab, host, proof):
    require(documents(lab, "state") == (0, 0), "The fixture documents were already read")
    tap_foreground(lab, SESSION)
    tap_foreground(lab, "Open chat")
    foreground_control(lab, COMPOSER, text_only=True)
    process = lab.process()
    require(count := created(lab), "Android logged no activity creation to compare with")

    # The choice arrives after the activity that asked for it is gone.
    open_picker(lab)
    font_weight(lab, 100)
    choose(lab, ODD, "picker-replaced-choosing")
    replaced(lab, process, count, "replaced-choosing")
    nothing_attached(lab, host, ODD)
    proof["replaced_while_choosing"] = {"process": process, "activities": [count, created(lab)]}

    # The document opens after the activity that is copying it is gone.
    open_picker(lab)
    choose(lab, LATE, "picker-late")
    wait_for(lambda: documents(lab, "state") == (1, 0), "the late document was not opened")
    font_weight(lab, 0)
    replaced(lab, process, count + 1, "replaced-copying")
    documents(lab, "release")
    wait_for(lambda: documents(lab, "state") == (1, 1), "the late document was not served")
    nothing_attached(lab, host, LATE)
    proof["replaced_while_copying"] = {"process": lab.process(), "activities": [count + 1, created(lab)]}

    # The same page can still attach, and keeps the provider's type over the extension's.
    draft = open_picker(lab)
    choose(lab, ODD, "picker-odd")
    foreground_control(lab, ODD, save="odd-draft", text_only=True)
    width = lab.screenshot()[1].width

    def posted():
        lab.tap({"label": "Send", "tap": (round(width - 40 * lab.display_scale()), draft["tap"][1])})
        time.sleep(1)
        return [file for file in files(host) if file["posted"]]

    wait_for(posted, "the picked file was not posted", 60)
    expected = f"{ODD} served by the fixture\n".encode() * 4096
    file, = files(host)
    proof["provider_type"] = file
    require((file["display_name"], file["mime_type"], file["byte_len"], file["sha256"])
            == (ODD, "image/png", len(expected), hashlib.sha256(expected).hexdigest()),
            f"The posted file differs from what the provider served: {file}")
    stored = Path(file["host_path"])
    require(digest(stored) == file["sha256"], "The stored bytes differ from their recorded hash")
    foreground_control(lab, "Attachments", save="odd-posted", text_only=True)


# Terminal lines

def draft_panes(host, count):
    """Create one workspace with `count` titled shells, each in its own window."""
    bash = str(native("bash"))

    def spec(number):
        return {"argv": [bash, "--noprofile", "--norc"], "cwd": str(host.root), "title": f"draft-{number:02}",
                "home": str(host.root / f"draft-home-{number:02}"), "isolated_environment": True,
                "size": {"cols": 80, "rows": 24, "cell_width": 8, "cell_height": 16}}

    host.request(host.session_endpoint, "workspace_create", name=DRAFTS, initial=spec(1))

    def workspace():
        registry = host.request(host.session_endpoint, "inspect")["registry"]
        return registry, next(row for row in registry["workspaces"] if row["name"] == DRAFTS)

    for number in range(2, count + 1):
        current = workspace()[1]
        host.request(host.session_endpoint, "window_create", workspace_id=current["id"],
                     expected_revision=current["revision"], name=None, spec=spec(number))
    return {pane["title"]: pane["id"] for pane in workspace()[0]["panes"] if (pane.get("title") or "").startswith("draft-")}


def open_drafts(lab):
    tap_foreground(lab, SESSION)
    if wait_for(lambda: labelled(lab, f"Expand {DRAFTS}") or labelled(lab, f"Collapse {DRAFTS}"),
                "the session does not show the drafts workspace", 40).get("content-desc", "").startswith("Expand"):
        tap_shown(lab, f"Expand {DRAFTS}")


def type_line(lab, title, text, moves):
    """Open the pane `title` and type `text` into its line without submitting it."""
    tap_row(lab, title, moves)
    line = wait_for(lambda: editor(lab, LINE), f"{title} offered no line to type into", 40)

    def focused():
        seen = editor(lab, LINE)
        if seen and not seen["focused"]:
            lab.tap({"label": LINE, "tap": center(seen)})
        return seen and seen["focused"]

    lab.tap({"label": LINE, "tap": center(line)})
    wait_for(focused, f"the line of {title} took no focus")
    lab.shell("type a line", "input", "text", shlex.quote(text.replace(" ", "%s")))
    return wait_for(lambda: field(lab, LINE, text), f"the line of {title} does not show what was typed")


def leave_pane(lab):
    if lab.settled_keyboard():
        lab.key("BACK")
        wait_for(lambda: not lab.settled_keyboard(), "Back did not hide the keyboard")
    lab.key("BACK")
    wait_for(lambda: labelled(lab, f"Collapse {DRAFTS}") or labelled(lab, f"Expand {DRAFTS}"),
             "Back did not leave the pane")


def kept_line(lab, host, out, sshd, panes, proof):
    """Lose the receipt of a submitted line, which must then be kept and never sent again by itself."""
    text = "echo kept-$((40+2))"
    host.withhold_receipt(text)
    open_drafts(lab)
    type_line(lab, "draft-01", text, proof.setdefault("scrolls", []))
    lab.key("ENTER")
    wait_for(host.dispatches, "the line was not sent")
    sever(sshd)

    # The confirmation watch reports its own loss, over the page, if it ends before the pane's.
    def ended():
        seen = lab.screen_text(lab.screenshot()[1])
        return next((text for text in ("backend confirmations", "pane watch ended") if text in seen), None)

    if wait_for(ended, "the app did not report its lost connection") == "backend confirmations":
        tap_foreground(lab, "Close")
    # A lost pane leads to the page that reconnects it; its line waits in the pane.
    foreground_control(lab, "Pane watch ended: native", save="kept-line-lost", text_only=True)
    foreground_control(lab, "Connected", save="kept-line-reconnected", text_only=True)
    lab.key("BACK")
    open_drafts(lab)
    tap_row(lab, "draft-01", proof["scrolls"])
    foreground_control(lab, "Delivery unknown:", save="kept-line", text_only=True, timeout=60)
    time.sleep(6)
    lab.save("kept-line-later", lab.screenshot()[0])
    rows = ["".join(cell["text"] or " " for cell in row["cells"]).strip()
            for row in inspect_pane(host, panes["draft-01"])["frame"]["rows"]]
    proof["kept_line"] = {"dispatches": host.dispatches(), "outputs": rows.count("kept-42"),
                          "logins": accepted(out)}
    require(host.dispatches() == 1, "The unconfirmed line was sent again")
    require(rows.count("kept-42") <= 1, "The unconfirmed line ran more than once")
    leave_pane(lab)
    (host.root / "withhold").unlink()


def list_place(lab, proof):
    """The workspace list keeps its place for one visit of a session, and a new visit starts at the top."""
    top, deep = "draft-01", f"draft-{HELD - 4:02}"
    moves, seen = proof.setdefault("scrolls", []), proof.setdefault("list_place", {})

    def place(when, row, wanted):
        with contextlib.suppress(TimeoutError):
            wait_for(lambda: (node := labelled(lab, row)) and seen.update({when: node["bounds"]}) is None
                     and node["bounds"] == wanted, "", 15)
        lab.save(f"place-{when.replace(' ', '-')}", lab.screenshot()[0])
        require(seen.get(when) == wanted, f"{when}: {row} is at {seen.get(when)}, not {wanted}")

    open_drafts(lab)
    start = seen["start"] = wait_for(lambda: labelled(lab, top), f"{top} is not on the page")["bounds"]
    tap_row(lab, deep, moves)
    tapped = seen["tapped"] = moves[-1]["tapped"]
    require(any("before" in move for move in moves), f"{deep} needed no scrolling, so nothing was tested")
    wait_for(lambda: editor(lab, LINE), f"{deep} did not open", 40)
    leave_pane(lab)
    place("after Back from a pane", deep, tapped)
    lab.key("BACK")
    foreground_control(lab, "Sessions", edge="top")
    tap_foreground(lab, SESSION)
    place("same visit reopened", deep, tapped)
    lab.shell("stop Bkpr", "am", "force-stop", PACKAGE)
    lab.launch()
    open_drafts(lab)
    place("new visit", top, start)


def resume_watching(lab, host, proof):
    """Leaving with a line unconfirmed pauses the pane, whose centred button watches it again and sends nothing."""
    text, sent = "echo held-line", host.dispatches()
    host.withhold_receipt(text)
    open_drafts(lab)
    type_line(lab, "draft-01", text, proof.setdefault("scrolls", []))
    lab.key("ENTER")
    wait_for(lambda: host.dispatches() > sent, "the line was not sent")
    (host.root / "withhold").unlink()
    leave_app(lab)
    lab.launch()
    foreground_control(lab, "Pane watching paused", save="resume-watching", text_only=True)
    left, _, right, _ = map(int, re.findall(r"\d+", wait_for(
        lambda: labelled(lab, "Resume watching"), "the paused pane offers no way back")["bounds"]))
    proof["resume_watching"] = {"left": left, "right": right}
    require(right - left > 250 and abs(left + right - 1080) <= 6, f"The button is not centred: {left} to {right}")
    tap_shown(lab, "Resume watching")
    wait_for(lambda: editor(lab, LINE), "the pane did not come back", 40)
    lab.save("resume-watching-after", lab.screenshot()[0])
    require(host.dispatches() == sent + 1, "The unconfirmed line was sent again")


def full_store(lab, held, proof):
    """Fill every place for unsent text; the next pane says so and one action makes room. The first `held` places are taken."""
    moves = proof.setdefault("scrolls", [])
    if not held:
        open_drafts(lab)
    for number in range(held + 1, HELD + 1):
        type_line(lab, f"draft-{number:02}", f"unsent {number:02}", moves)
        leave_pane(lab)
    tap_row(lab, f"draft-{HELD + 1:02}", moves)
    foreground_control(lab, f"{HELD} panes hold unsent text", save="lines-full", text_only=True, timeout=40)
    require(editor(lab, LINE) is None, "A pane without room still offered a line")
    shown = lab.screen_text(lab.screenshot()[1])
    require("kept 40" not in shown and "unsent" not in shown.replace("unsent text", ""), "Another pane's text was shown")
    # Android clips what it reports to the screen, so a button that runs off it touches the edge.
    left, _, right, _ = map(int, re.findall(r"\d+", labelled(lab, "Discard oldest pane draft")["bounds"]))
    require(right - left > 300 and 0 < left and right < 1080, f"The button is cut off: {left} to {right}")
    tap_shown(lab, "Discard oldest pane draft")
    wait_for(lambda: editor(lab, LINE), "discarding the oldest draft made no room")
    lab.save("lines-room", lab.screenshot()[0])
    leave_pane(lab)
    tap_row(lab, "draft-02", moves)
    wait_for(lambda: (seen := editor(lab, LINE)) and seen["text"] == "unsent 02", "a newer draft was lost")
    lab.save("lines-kept-draft", lab.screenshot()[0])
    proof["full_store"] = {"held": HELD}


# Device key

def confirmed_absence(lab, proof):
    """On API 31 and later, Android confirms that the key is absent, so its stale export goes."""
    stale_export(lab)
    lab.launch()
    wait_for(lambda: export(lab) is None, "the stale export was kept although the key is absent")
    proof["confirmed_absence"] = {"before": STALE, "after": None}


def unconfirmed_absence(lab, proof):
    """Before API 31 an absent key looks like a failed lookup, so the export stays."""
    stale_export(lab)
    lab.launch()
    tap_foreground(lab, "Manage sessions", edge="bottom")
    foreground_control(lab, "Device key unavailable:", save="key-unconfirmed", text_only=True)
    require(export(lab) == STALE, "An unconfirmed absence removed the export")
    proof["unconfirmed_absence"] = {"before": STALE, "after": export(lab)}


def failed_lookup(lab, proof):
    """Stop this disposable device's own key service: the lookup fails and the export stays."""
    before = export(lab)
    require(before and before != STALE, "The app exported no key of its own")
    lab.shell("stop Bkpr", "am", "force-stop", PACKAGE)
    labs = (*lab.adb_server, "-s", lab.serial)
    try:
        restart_adbd(lab, labs, "root", 0)
        lab.shell("stop the emulator's key service", "stop", "keystore2")
        wait_for(lambda: lab.shell("read the key service state", "getprop", "init.svc.keystore2") == "stopped",
                 "the key service did not stop")
    finally:
        restart_adbd(lab, labs, "unroot", 2000)
    lab.launch()
    tap_foreground(lab, "Manage sessions", edge="bottom")
    foreground_control(lab, "Device SSH key", text_only=True, timeout=60)
    time.sleep(2)
    lab.save("key-lookup-failed", lab.screenshot()[0])
    state = lab.shell("read the key service state", "getprop", "init.svc.keystore2")
    after = export(lab)
    proof["failed_lookup"] = {"key_service": state, "export_sha256": [
        hashlib.sha256((key or "").encode()).hexdigest() for key in (before, after)]}
    require(state == "stopped", f"The key service was {state} during the lookup")
    require(after == before, "A failed lookup removed or changed the export")
    foreground_control(lab, "Device key unavailable:", text_only=True)
    require("stack trace" not in lab.screen_text(lab.screenshot()[1]), "The app showed a Java stack trace")
    log = lab.command("read the app's own log", *lab.adb, "logcat", "-d", "-s", "Rune").decode(errors="replace")
    require("Stack trace:" in log, "The app's log lost the Java stack trace")


def exercise(args, root, owned, proof):
    host_root = root / "h"
    ca = host_root / "ca.pem"
    owned.command([native("openssl"), "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
                   "-subj", "/CN=Bkpr private fixes fixture", "-keyout", host_root / "ca.key", "-out", ca])
    legacy = int(args.api) < 31
    require(legacy or args.documents, "--documents is required from API 31")
    # The key checks need no host, but the scope check in the wrapper expects one daemon.
    host = Host(args.pair, owned, host_root, ca, proof)
    lab = boot_device(args, root, owned, args.out, api=args.api, hardware_keyboard=False)
    proof["emulator"], proof["stages"], failures = lab.receipt, {}, []

    def stage(name, action, *arguments):
        try:
            action(lab, *arguments, proof)
        except (RuntimeError, OSError, ValueError, LookupError, AttributeError, sqlite3.Error,
                subprocess.SubprocessError) as error:
            failures.append(f"{name}: {error}")
            proof["stages"][name] = str(error)
            with contextlib.suppress(RuntimeError, subprocess.SubprocessError):
                lab.save(f"failed-{name}", lab.screenshot()[0])
        else:
            proof["stages"][name] = "passed"
        print("stage", name, proof["stages"][name], flush=True)

    def fresh():
        lab.shell("stop Bkpr", "am", "force-stop", PACKAGE)
        lab.launch()

    try:
        install(lab, args.apk, PACKAGE)
        proof["apk_sha256"] = digest(args.apk)
        if legacy:
            stage("unconfirmed absence", unconfirmed_absence)
        else:
            install(lab, args.documents, DOCUMENTS)
            proof["documents_sha256"] = digest(args.documents)
            wanted = lambda name: not args.only or name in args.only
            if wanted("confirmed absence"):
                stage("confirmed absence", confirmed_absence)
            lab.shell("stop Bkpr", "am", "force-stop", PACKAGE)
            sshd = onboard(lab, host)
            fresh()
            if wanted("attachments"):
                stage("attachments", attachments, host)
            panes, held = draft_panes(host, HELD + 1), 0
            font_weight(lab, 0)
            fresh()
            if wanted("kept line"):
                stage("kept line", kept_line, host, args.out, sshd, panes)
                held = 1
            if wanted("list place"):
                # On its own, since its new visit restarts the app and so drops the texts it holds.
                if held:
                    failures.append("list place: not run with a kept line")
                else:
                    stage("list place", list_place)
                    fresh()
            if wanted("resume watching"):
                # On its own too, as it leaves a kept line, which the restart drops.
                if held:
                    failures.append("resume watching: not run with a kept line")
                else:
                    stage("resume watching", resume_watching, host)
                    (host.root / "withhold").unlink(missing_ok=True)
                    fresh()
            if wanted("full store"):
                if held and proof["stages"]["kept line"] != "passed":
                    failures.append("full store: not run, as the kept line did not pass")
                else:
                    stage("full store", full_store, held)
            if wanted("failed lookup"):
                stage("failed lookup", failed_lookup)
        require(not failures, "; ".join(failures))
        proof["passed"] = True
        lab.shell("stop owned foreground app", "am", "force-stop", PACKAGE)
        host.stop()
    finally:
        with contextlib.suppress(RuntimeError, subprocess.SubprocessError):
            proof["last_frame"] = lab.save("last-android", lab.screenshot()[0])
        with contextlib.suppress(RuntimeError, subprocess.SubprocessError):
            (args.out / "android.log").write_bytes(lab.command(
                "collect owned Android diagnostics", *lab.adb, "logcat", "-d", "-v", "threadtime", timeout=20))


def main():
    options = argparse.ArgumentParser(add_help=False)
    options.add_argument("--api", default="35", help="Android API level of the system image in --sdk")
    options.add_argument("--documents", type=lambda path: Path(path).absolute(), help="the fixture's document provider")
    options.add_argument("--only", action="append", choices=STAGES, help="run this stage; repeat for more")
    run(exercise, __doc__, options)


if __name__ == "__main__":
    main()
