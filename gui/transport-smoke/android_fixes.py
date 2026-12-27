"""Prove the promotion fixes that only a real device can show, on a fresh isolated Android device.

Run like `android_keyboard.py`, with `--documents` naming the fixture's document provider for attachment checks.
Each stage is recorded on its own, so a failed one doesn't hide the others. Below API 31, check explicit key
recovery because an absent key can look like a failed lookup.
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
from android_chat import COMPOSER, accepted, inspect_pane, post_count, sever, store_path, stored
from android_checks import check_result, run
from android_keyboard import center, created, field, keyboard_top, rotate
from android_prompts import onboard
from push import (app_nodes, boot_device, editor, foreground_control, install, labelled, leave_app, middle, native_xml,
                  node_labelled, open_settings, restart_adbd, tap_foreground, tap_native_element)
from push_host import Host, SESSION
from runtime import digest, native

DOCUMENTS = "dev.bkpr.fixture"
ROOT = "Bkpr fixture"
ODD, LATE = "bkpr-odd.txt", "bkpr-late.txt"
STALE = "ecdsa-sha2-nistp256 c3RhbGU= stale-export"
EXPORT = "files/device.pub"
LINE = "Type into pane"
REFUSED = "Select the entire attachment marker to remove it."
HELD = 16  # panes whose unsent text the app holds
DRAFTS = "Drafts"
HOST_STAGES = "attachments", "short window", "list place", "resume watching", "kept line", "full store", "failed lookup"
LEGACY_STAGES = "duplicate launcher", "unconfirmed absence"
MODERN_STAGES = "duplicate launcher", "opened from icon", "confirmed absence", *HOST_STAGES
STAGES = *LEGACY_STAGES, *MODERN_STAGES[1:]


def available_stages(args):
    return LEGACY_STAGES if int(args.api) < 31 else MODERN_STAGES


def selection(args):
    available = available_stages(args)
    requested = set(args.only or available)
    return check_result(args, (stage for stage in STAGES if stage in requested),
                        mode="only" if args.only else "full",
                        skipped=(stage for stage in available if stage not in requested),
                        not_applicable=(stage for stage in STAGES if stage not in available))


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


def short_window(lab, host, proof):
    """On its side with the keyboard open, a chat still shows why it refused an edit, its draft and files, and sends."""
    receipt = proof["short_window"] = {}
    tap_foreground(lab, SESSION)
    tap_foreground(lab, "Open chat")
    foreground_control(lab, COMPOSER, text_only=True)
    posts, uploads = post_count(host), len(files(host))

    def draft_is(text):
        return wait_for(lambda: (seen := editor(lab, COMPOSER)) and seen["text"] == text and seen,
                        f"the draft is not {text!r}")

    def write(text):
        lab.shell("type into the draft", "input", "text", shlex.quote(text.replace(" ", "%s")))

    text = "long draft words " * 20
    tap_foreground(lab, COMPOSER)
    write(text)
    draft_is(text)
    for number in range(1, 5):
        if number == 4:
            # Sets the last marker apart, so the draft tells which file was removed.
            wait_for(lambda: field(lab, COMPOSER, text), "the draft did not take the focus back")
            write(" last")
            text += " last"
            draft_is(text)
        tap_shown(lab, "Attach file")
        wait_for(lambda: lab.focused_activity() not in (None, ACTIVITY), "the document picker did not open")
        choose(lab, ODD, f"picker-short-{number}")
        text += f"[Image {number}]"
        draft_is(text)
        wait_for(lambda: len(files(host)) == uploads + number, f"file {number} was not uploaded")

    try:
        rotate(lab, True)
        lab.tap({"label": "the draft", "tap": center(draft_is(text))})
        top = wait_for(lambda: lab.settled_keyboard() and keyboard_top(lab), "the keyboard did not open")
        # To the end of the draft, then Backspace inside its last marker.
        lab.shell("delete part of a marker", "input", "keyevent", *["KEYCODE_DPAD_DOWN"] * 12,
                  "KEYCODE_MOVE_END", "KEYCODE_DPAD_LEFT", "KEYCODE_DEL")
        foreground_control(lab, REFUSED.removesuffix(" to remove it."), save="short-window-refused", text_only=True)
        draft_is(text)
        scale, nodes = lab.display_scale(), app_nodes(lab)
        seen = {name: tuple(map(int, re.findall(r"-?\d+", node["bounds"]))) for name in (
            REFUSED, COMPOSER, "Attach file", "Send message", "Back to workspaces") if (node := node_labelled(nodes, name))}
        receipt.update(bounds=seen, keyboard_top=top, scale=scale)
        require("Back to workspaces" not in seen, f"The covered Back button is still offered: {receipt}")
        # One line of the notice and of the draft, and whole buttons.
        for name, least in ((REFUSED, 15), (COMPOSER, 17), ("Attach file", 40), ("Send message", 40)):
            require(name in seen, f"{name!r} is not shown")
            _, upper, _, lower = seen[name]
            require(0 <= upper and lower <= top and lower - upper >= least * scale, f"{name!r} is cut off: {receipt}")
        require(seen[REFUSED][3] <= seen[COMPOSER][1], f"The refusal and the draft overlap: {receipt}")

        def crosses():
            """The remove buttons whose middle is inside the list of files, from the top."""
            nodes = app_nodes(lab)
            files = node_labelled(nodes, "Draft attachments")
            if files is None:
                return None
            left, upper, right, lower = map(int, re.findall(r"-?\d+", files["bounds"]))
            # Accessibility also offers the next file out of view, so a screen reader can go on to it.
            offered = [node for node in nodes if node.get("content-desc") == f"Remove attachment {ODD}"]
            within = lambda x, y: left <= x < right and upper <= y < lower
            return {"files": files["bounds"], "offered": [node["bounds"] for node in offered],
                    "middles": sorted((middle(node) for node in offered if within(*middle(node))), key=lambda at: at[1]),
                    "channel": node_labelled(nodes, COMPOSER) is not None}

        def resting():
            """The remove buttons in view, once two descriptions of the page agree on them."""
            before, after = crosses(), crosses()
            return after if after == before and after and after["middles"] else None

        in_view = wait_for(resting, "no attached file is in view", 30)
        # Beside the first file, where Back is in a taller window.
        left, upper, *_ = map(int, re.findall(r"-?\d+", in_view["files"]))
        receipt["corner"] = left + round(8 * scale), upper + round(4 * scale)
        lab.tap({"label": "beside the attached files", "tap": receipt["corner"]})
        receipt["after_corner"] = snapshots = []

        def still_here():
            """The draft, once three snapshots in a row agree on it and on the keyboard, which the tap may close."""
            snapshots.append([editor(lab, COMPOSER), keyboard_top(lab)])
            last = snapshots[-3:]
            return last[0][0] if len(last) == 3 and last[0][0] and last.count(last[0]) == 3 else None

        here = wait_for(still_here, f"A tap beside the attached files left the channel: {receipt}", 30)
        lab.save("short-window-corner", lab.screenshot()[0])
        require(here["text"] == text, f"A tap beside the attached files changed the draft: {receipt}")
        lab.tap({"label": "the draft again", "tap": center(here)})
        wait_for(lambda: lab.settled_keyboard() and keyboard_top(lab) == top, "the keyboard did not open again")
        draft_is(text)
        width = lab.screenshot()[1].width
        in_view = wait_for(resting, "no attached file is in view", 30)
        receipt.update(first_files=in_view, swipes=[])
        # More than enough for four rows. The draft then tells whether the last file was the one removed.
        for _ in range(4):
            _, y = in_view["middles"][-1]
            start, end = (width // 2, y), (width // 2, max(1, y - round(60 * scale)))
            lab.swipe("scroll the attached files", start, end)
            in_view = wait_for(resting, "the attached files did not come to rest", 30)
            receipt["swipes"].append({"from": start, "to": end, "after": in_view})
            require(in_view["channel"], f"Scrolling the attached files left the channel: {receipt}")
        lab.save("short-window-files", lab.screenshot()[0])
        receipt["removed_at"] = in_view["middles"][-1]
        lab.tap({"label": "remove the last file", "tap": receipt["removed_at"]})
        text = text.removesuffix("[Image 4]")
        draft_is(text)
        lab.save("short-window-removed", lab.screenshot()[0])
        require(post_count(host) == posts, "Something was posted before Send")
        tap_shown(lab, "Send message")
        wait_for(lambda: stored(host, text), "the draft was not posted")
        receipt["posts"] = [post_count(host) - posts]
        # The field clears once the app has the receipt.
        draft_is("")
        receipt["posts"].append(post_count(host) - posts)
        require(receipt["posts"] == [1, 1] and stored(host, text) == 1, f"The draft was not posted exactly once: {receipt}")
    finally:
        rotate(lab, False)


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
    text, sent = "echo kept-$((40+2))", host.dispatches()
    host.withhold_receipt(text)
    open_drafts(lab)
    type_line(lab, "draft-01", text, proof.setdefault("scrolls", []))
    lab.key("ENTER")
    wait_for(lambda: host.dispatches() > sent, "the line was not sent")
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
    proof["kept_line"] = {"dispatches": host.dispatches() - sent, "outputs": rows.count("kept-42"),
                          "logins": accepted(out)}
    require(host.dispatches() == sent + 1, "The unconfirmed line was sent again")
    require(rows.count("kept-42") <= 1, "The unconfirmed line ran more than once")
    leave_pane(lab)


def list_place(lab, proof):
    """The workspace list keeps its place for one visit of a session, and a new visit starts at the top."""
    top, deep = "draft-01", f"draft-{HELD - 4:02}"
    moves = []
    seen = proof["list_place"] = {"scrolls": moves}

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


def bkpr_records(lab):
    """Android's records of Bkpr's Activities, from the top of the stack."""
    seen = lab.shell("read Bkpr's Android task stack", "dumpsys", "activity", "activities")
    short_activity = ACTIVITY.replace(f"/{PACKAGE}.", "/.")
    return [record for record, component in re.findall(
        r"(?m)^\s*\* Hist\s+#\d+:\s+ActivityRecord\{(\S+) u\d+ ([^\s}]+)", seen)
            if component in (ACTIVITY, short_activity)]


def tap_icon(lab):
    """Open Bkpr from its icon among the launcher's apps."""
    lab.shell("go to the Android home screen", "input", "keyevent", "KEYCODE_HOME")
    home = wait_for(lambda: (focus := lab.focused_activity()) and "launcher" in focus and focus,
                    "The Android home screen did not open")
    width, height = lab.screenshot()[1].size

    def icon():
        try:
            nodes = [node.attrib for node in native_xml(lab).iter("node")]
        except (RuntimeError, subprocess.TimeoutExpired, ElementTree.ParseError):
            return None
        return next((node for node in nodes if node.get("text") == "bkpr"
                     and node.get("package") == home.partition("/")[0]), None)

    if (found := icon()) is None:
        lab.shell("open the launcher's apps", "input", "swipe", width // 2, height * 4 // 5, width // 2, height // 5, 300)
        found = wait_for(icon, "The launcher does not list Bkpr", 30)
    require(lab.focused_activity() == home, "The launcher lost the focus")
    lab.shell("tap Bkpr's icon", "input", "tap", *middle(found))
    wait_for(lambda: lab.focused_activity() == ACTIVITY, "Bkpr's icon did not open it", 30)


def opened_from_icon(lab, proof):
    """Android keeps an Activity that its launcher opened when Back leaves the first page."""
    receipt = proof["opened_from_icon"] = {}
    lab.shell("stop the original fixture task", "am", "force-stop", PACKAGE)
    before = created(lab)

    def observed(after):
        receipt[after] = seen = {"pid": lab.process(), "creations": created(lab) - before, "records": bkpr_records(lab)}
        require(seen["creations"] == 1 and len(seen["records"]) == 1 and seen == receipt["opened"],
                f"{after} did not keep the original Activity: {receipt}")

    tap_icon(lab)
    foreground_control(lab, "Manage sessions", edge="bottom", save="icon-opened")
    observed("opened")
    lab.key("BACK")
    receipt["back_focus"] = wait_for(lambda: (focus := lab.focused_activity()) != ACTIVITY and focus,
                                     "Root Back did not leave the Activity")
    observed("after_back")
    tap_icon(lab)
    foreground_control(lab, "Manage sessions", edge="bottom", save="icon-returned")
    observed("reopened")
    tap_foreground(lab, "Manage sessions", edge="bottom")
    foreground_control(lab, "Device SSH key", save="icon-usable", text_only=True)


def duplicate_launcher(lab, with_picker, keeps_task, proof):
    """Return to the explicit launch without losing the route, root Back, or the open picker."""
    def start(label, *intent, wait=True):
        result = lab.shell(label, "am", "start", *(("-W",) if wait else ()), *intent, "-n", ACTIVITY, timeout=30)
        statuses = ("Status: ok", "intent has been delivered", "task has been brought to the front")
        require("Error:" not in result and any(status in result for status in
                                               (statuses if wait else ("Starting: Intent",))), result)
        return result

    def observed(after):
        instance = {"pid": lab.process(), "creations": created(lab)}
        receipt[after] = instance
        require(instance == initial, f"{after} did not keep the original Activity: {instance}, expected {initial}")

    def away():
        focus = lab.focused_activity()
        return focus if focus != ACTIVITY else None

    def launcher(after, *, wait=True):
        # Match LauncherApps' MAIN/LAUNCHER intent and task flags, without supplying SINGLE_TOP.
        # am itself adds NEW_TASK and has no option for it.
        receipt[f"{after}_launch"] = start("launch like the Android launcher", "-a", "android.intent.action.MAIN",
                                          "-c", "android.intent.category.LAUNCHER",
                                          "--activity-reset-task-if-needed", wait=wait)

    receipt = proof["duplicate_launcher"] = {"explicit_launch": start("open explicit Activity")}
    foreground_control(lab, "Manage sessions", edge="bottom", save="launcher-explicit")
    initial = receipt["explicit"] = {"pid": lab.process(), "creations": created(lab)}
    require(initial["creations"] == 1, f"Expected one fresh Activity: {initial}")
    tap_foreground(lab, "Manage sessions", edge="bottom")
    foreground_control(lab, "Device SSH key", text_only=True)
    lab.key("HOME")
    receipt["background_focus"] = wait_for(away, "Home did not background the explicit Activity")

    launcher("from_background")
    foreground_control(lab, "Device SSH key", save="launcher-background-return", text_only=True)
    observed("from_background")
    lab.key("BACK")
    foreground_control(lab, "Manage sessions", edge="bottom", save="launcher-route-back")
    observed("after_route_back")

    tap_foreground(lab, "Manage sessions", edge="bottom")
    foreground_control(lab, "Device SSH key", text_only=True)
    launcher("while_active")
    foreground_control(lab, "Device SSH key", save="launcher-active-return", text_only=True)
    observed("while_active")
    lab.key("BACK")
    foreground_control(lab, "Manage sessions", edge="bottom")
    lab.key("BACK")
    receipt["root_back_focus"] = wait_for(away, "Root Back did not leave the Activity")
    launcher("after_root_back")
    foreground_control(lab, "Manage sessions", edge="bottom", save="launcher-root-return")
    if keeps_task:
        observed("after_root_back")
    else:
        # From Android 13 the system handles Back there, and closes a task its launcher did not open.
        receipt["after_root_back"] = seen = {"pid": lab.process(), "creations": created(lab), "records": bkpr_records(lab)}
        # The same process proves that a new Activity attached to the running app. Android may also have ended it.
        seen["reattached"] = seen["pid"] == initial["pid"]
        require(seen["creations"] == initial["creations"] + 1 and len(seen["records"]) == 1,
                f"Expected one new Activity after root Back: {seen}")
        tap_foreground(lab, "Manage sessions", edge="bottom")
        foreground_control(lab, "Device SSH key", save="launcher-root-return-usable", text_only=True)

    if not with_picker:
        return

    # Start with the installer's explicit base intent again; the earlier launcher already visited its task.
    lab.shell("stop the original fixture task", "am", "force-stop", PACKAGE)
    receipt["picker_explicit_launch"] = start("open explicit Activity for a folder choice")
    open_settings(lab)
    tap_foreground(lab, "Choose folder", save="launcher-picker-settings")
    picker = receipt["picker"] = wait_for(
        lambda: (focus := lab.focused_activity()) and ".documentsui/" in focus and focus,
        "Android's folder picker did not open")
    original = receipt["picker_owner"] = bkpr_records(lab)
    require(len(original) == 1, f"Expected exactly one Bkpr Activity under the picker: {original}")
    process = lab.process()
    lab.save("launcher-picker-open", lab.screenshot()[0])
    lab.key("HOME", focus=picker)
    receipt["picker_home"] = wait_for(
        lambda: (focus := lab.focused_activity()) and focus not in (picker, ACTIVITY) and focus,
        "Home did not background the folder picker")

    # Observe the picker, not am -W's wait for a new Activity that should never draw.
    launcher("with_picker", wait=False)
    # Android may put a second Bkpr Activity on the picker, which has to finish itself at once.
    def returned():
        receipt["picker_owner_after_launcher"] = bkpr_records(lab)
        return receipt["picker_owner_after_launcher"] == original and lab.focused_activity() == picker

    wait_for(returned, "Launcher did not return to the open folder picker with only the original Bkpr Activity")
    lab.save("launcher-picker-return", lab.screenshot()[0])
    lab.key("BACK", focus=picker)
    foreground_control(lab, "Choose folder", save="launcher-picker-cancelled")
    require(bkpr_records(lab) == original and lab.process() == process,
            "The folder picker did not return to the original Bkpr Activity")


# Device key

def confirmed_absence(lab, proof):
    """On API 31 and later, Android confirms that the key is absent, so its stale export goes."""
    stale_export(lab)
    lab.launch()
    wait_for(lambda: export(lab) is None, "the stale export was kept although the key is absent")
    proof["confirmed_absence"] = {"before": STALE, "after": None}


def unconfirmed_absence(lab, proof):
    """Keep the ambiguous export until the user confirms deletion, then allow reenrollment."""
    stale_export(lab)
    lab.launch()
    tap_foreground(lab, "Manage sessions", edge="bottom")
    foreground_control(lab, "Device key unavailable:", save="key-unconfirmed", text_only=True)
    receipt = proof["unconfirmed_absence"] = {"before": STALE, "after_lookup": export(lab)}
    require(receipt["after_lookup"] == STALE, "An unconfirmed absence removed the export")
    wait_for(lambda: labelled(lab, "Reload key"), "The app did not offer to reload the key")
    tap_shown(lab, "Delete device SSH key")
    foreground_control(lab, "Confirm deletion", save="key-delete-confirmation", text_only=True)
    require(export(lab) == STALE, "Opening confirmation removed the export")
    tap_shown(lab, "Cancel")

    def confirmation_closed():
        nodes = app_nodes(lab)
        return node_labelled(nodes, "Delete device SSH key") and not node_labelled(nodes, "Confirm deletion")

    wait_for(confirmation_closed, "Cancel did not close the deletion confirmation")
    receipt["after_cancel"] = export(lab)
    require(receipt["after_cancel"] == STALE, "Cancel removed the export")
    tap_shown(lab, "Delete device SSH key")
    tap_shown(lab, "Confirm deletion")
    foreground_control(lab, "Create device key", save="key-recovery-ready")
    receipt["after_confirm"] = export(lab)
    require(receipt["after_confirm"] is None, "Confirmed deletion did not remove the export")
    tap_shown(lab, "Create device key")
    foreground_control(lab, "Fingerprint", save="key-recovery-created", text_only=True)
    new = export(lab)
    require(new and new.startswith("ecdsa-sha2-nistp256 ") and new != STALE, "No new public key was exported")
    receipt["new_export_sha256"] = hashlib.sha256(new.encode()).hexdigest()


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

    def actions():
        nodes = app_nodes(lab)
        return nodes if node_labelled(nodes, "Reload key") else None

    nodes = wait_for(actions, "The app did not offer to reload after the service error")
    require(not node_labelled(nodes, "Delete device SSH key"), "A keystore service error offered deletion")
    require("stack trace" not in lab.screen_text(lab.screenshot()[1]), "The app showed a Java stack trace")
    log = lab.command("read the app's own log", *lab.adb, "logcat", "-d", "-s", "Rune").decode(errors="replace")
    require("Stack trace:" in log, "The app's log lost the Java stack trace")


def exercise(args, root, owned, proof):
    host_root = root / "h"
    ca = host_root / "ca.pem"
    owned.command([native("openssl"), "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
                   "-subj", "/CN=Bkpr private fixes fixture", "-keyout", host_root / "ca.key", "-out", ca])
    selected = set(proof["selected_checks"])
    unsupported = selected.difference(available_stages(args))
    require(not unsupported, f"Stages not supported on API {args.api}: {sorted(unsupported)}")
    documents_needed = selected.intersection(("attachments", "short window"))
    require(not documents_needed or args.documents, f"--documents is required for {sorted(documents_needed)}")
    # The device-only checks need no host, but the scope check in the wrapper expects one daemon.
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
        if "duplicate launcher" in selected:
            stage("duplicate launcher", duplicate_launcher, int(args.api) < 30, int(args.api) < 33)
            lab.shell("stop Bkpr", "am", "force-stop", PACKAGE)
        if "opened from icon" in selected:
            stage("opened from icon", opened_from_icon)
            lab.shell("stop Bkpr", "am", "force-stop", PACKAGE)
        if "unconfirmed absence" in selected:
            stage("unconfirmed absence", unconfirmed_absence)
        if "confirmed absence" in selected:
            stage("confirmed absence", confirmed_absence)
        if selected.intersection(HOST_STAGES):
            if documents_needed:
                install(lab, args.documents, DOCUMENTS)
                proof["documents_sha256"] = digest(args.documents)
            lab.shell("stop Bkpr", "am", "force-stop", PACKAGE)
            sshd = onboard(lab, host)
            fresh()
            if "attachments" in selected:
                stage("attachments", attachments, host)
                font_weight(lab, 0)
                fresh()
            if "short window" in selected:
                stage("short window", short_window, host)
            panes, held = draft_panes(host, HELD + 1), 0
            font_weight(lab, 0)
            fresh()
            # These stages restart the app, which would discard the draft used by the full-store check.
            if "list place" in selected:
                stage("list place", list_place)
                fresh()
            if "resume watching" in selected:
                stage("resume watching", resume_watching, host)
                (host.root / "withhold").unlink(missing_ok=True)
                fresh()
            if "kept line" in selected:
                stage("kept line", kept_line, host, args.out, sshd, panes)
                (host.root / "withhold").unlink(missing_ok=True)
                if proof["stages"]["kept line"] == "passed":
                    held = 1
                else:
                    fresh()
            if "full store" in selected:
                stage("full store", full_store, held)
            if "failed lookup" in selected:
                stage("failed lookup", failed_lookup)
        require(not failures, "; ".join(failures))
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
    run(exercise, __doc__, options, select=selection)


if __name__ == "__main__":
    main()
