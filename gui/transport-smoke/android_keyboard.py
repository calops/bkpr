"""Keep a draft above the on-screen keyboard, in portrait and landscape, on a fresh isolated Android device.

Run like `android_prompts.py`, whose fixture and onboarding it shares, with `--api` naming the system image in
`--sdk`. The window never pans for the keyboard, and Android reports its height differently before API 30, so
check one image on each side of that.
"""

import argparse
import contextlib
from pathlib import Path
import re
import shlex
import subprocess
import sys
from xml.etree import ElementTree

sys.path.insert(0, str(Path(__file__).resolve().parent))

from run import require, wait_for
from android import ACTIVITY, PACKAGE
from android_chat import COMPOSER, inspect_pane, run, stored
from android_prompts import onboard
from push import boot_device, foreground_control, install, native_xml, tap_foreground
from push_host import Host, SESSION, WORKSPACE
from runtime import digest, native

MAX_GAP = 40  # points between a composer and the keyboard; a second keyboard or bar inset adds at least 48
SPACE_BAR = 80  # points from the bottom of a portrait screen to the middle of the keyboard's last row


def editor(lab, label):
    """The editor called `label` in the foreground app, or None if this look at the screen doesn't show it."""
    if lab.focused_activity() != ACTIVITY:
        return None
    try:
        nodes = native_xml(lab).iter("node")
    except (RuntimeError, subprocess.TimeoutExpired, ElementTree.ParseError):
        return None  # Android can't describe a screen that is still changing.
    node = next((node.attrib for node in nodes if node.get("package") == PACKAGE
                 and node.get("class") == "android.widget.EditText" and node.get("content-desc") == label), None)
    if node is None:
        return None
    left, top, right, bottom = map(int, re.findall(r"-?\d+", node["bounds"]))
    require(right > left and bottom > top, f"{label} has empty bounds")
    return {"text": node["text"], "focused": node["focused"] == "true", "bounds": (left, top, right, bottom)}


def field(lab, label, text):
    """That editor, once it has the focus and holds exactly `text`."""
    seen = editor(lab, label)
    return seen if seen and seen["focused"] and seen["text"] == text else None


def only(pattern, text):
    """What `pattern` captures, if every match in `text` agrees."""
    found = set(re.findall(pattern, text))
    return found.pop() if len(found) == 1 else None


def keyboard_area(windows, displays, sdk):
    """The first row covered by the one keyboard that serves this activity, or None if that isn't clear.

    `windows` is `dumpsys window InputMethod` and `displays` is `dumpsys window displays`.
    """
    target = only(r"(?m)^  (?:mInputMethodTarget|imeInputTarget) in display# (\d+ Window\{\S+ u0 [^\s}]+)\}", windows)
    blocks = re.split(r"(?m)^  Window #\d+ (?=Window\{)", windows.partition("\n\n  mGlobalConfiguration=")[0])[1:]
    if target is None or target.split()[-1] != ACTIVITY or len(blocks) != 1:
        return None
    keyboard, display = blocks[0], target.split()[0]
    if (not re.match(r"Window\{\S+ u0 InputMethod\}:", keyboard) or only(r"\bmDisplayId=(\d+)", keyboard) != display):
        return None
    if sdk >= 30:
        if re.findall(r"\bDisplay: mDisplayId=(\d+)", displays) != [display]:
            return None
        top = only(r"InsetsSource id=\S+ type=ime frame=\[\d+,(\d+)\]\[\d+,\d+\][^\n]* visible=true\b", displays)
        return int(top) if top and int(top) else None
    frame = only(r"(?m)^\s*mFrame=\[\d+,(\d+)\]\[\d+,\d+\]", keyboard)
    covered = only(r"(?m)^\s*mGivenContentInsets=\[\d+,(\d+)\]\[\d+,\d+\]", keyboard)
    return int(frame) + int(covered) if frame and covered else None


def keyboard_top(lab):
    """The first row that the keyboard covers, or None while it is hidden."""
    if not lab.keyboard_visible():
        return None
    windows = lab.shell("read keyboard window", "dumpsys", "window", "InputMethod")
    displays = lab.shell("read keyboard inset", "dumpsys", "window", "displays")
    (lab.output / "keyboard-window.txt").write_text(windows)
    return keyboard_area(windows, displays, int(lab.receipt["sdk"]))


def rotate(lab, landscape):
    # On API 29, describing the UI can turn automatic rotation back on, and Android then ignores `user_rotation`.
    lab.shell("fix the screen rotation", "settings", "put", "system", "accelerometer_rotation", 0)
    lab.shell("rotate the owned emulator", "settings", "put", "system", "user_rotation", int(landscape))

    def rotated():
        width, height = lab.screenshot()[1].size
        return (width, height) if (width > height) is landscape else None

    try:
        return wait_for(rotated, "Android did not rotate the screen")
    finally:
        lab.receipt.setdefault("rotations", []).append({"landscape": landscape, **{
            name: lab.shell("read rotation setting", "settings", "get", "system", name)
            for name in ("accelerometer_rotation", "user_rotation")}})


def above_keyboard(lab, label, text, save):
    """Require the focused draft directly above the open keyboard, in two equal samples."""
    previous = None

    def settled():
        nonlocal previous
        seen = field(lab, label, text), keyboard_top(lab)
        previous, equal = seen, all(seen) and seen == previous
        return seen if equal else None

    draft, top = wait_for(settled, f"{save}: no focused draft with an open keyboard", 30)
    lab.save(save, lab.screenshot()[0])
    gap = (top - draft["bounds"][3]) / lab.display_scale()
    result = {"draft": draft, "keyboard_top": top, "gap": round(gap, 1)}
    require(0 <= gap <= MAX_GAP, f"{save}: the draft is not directly above the keyboard: {result}")
    return result


def created(lab):
    """How often Android created the activity."""
    events = lab.command("read activity events", *lab.adb, "logcat", "-b", "events", "-d").decode(errors="replace")
    return len(re.findall(r"\b[aw]m_on_create_called\b.*BkprActivity", events))


def center(seen):
    left, top, right, bottom = seen["bounds"]
    return (left + right) // 2, (top + bottom) // 2


def check_composer(lab, label, name, rest):
    """Type one word on the keyboard and `rest` as keys, then hide it, reopen it and rotate, keeping the draft."""
    process, creations = lab.process(), created(lab)
    require(creations, "Android logged no activity creation to compare with")
    tap_foreground(lab, label.removeprefix("Type "))
    empty = above_keyboard(lab, label, "", f"{name}-open")
    width, height = lab.screenshot()[1].size
    # The middle of the keyboard is a row of letters, on either side of the row below the suggestions.
    lab.tap({"label": "a letter key", "tap": (width // 2, (empty["keyboard_top"] + height) // 2)})
    # Rune draws the word being composed, but accessibility reports it only once a space commits it.
    lab.save(f"{name}-composing", lab.screenshot()[0])
    lab.tap({"label": "the space bar", "tap": (width // 2, round(height - SPACE_BAR * lab.display_scale()))})
    word = wait_for(lambda: (seen := editor(lab, label)) and seen["text"].endswith(" ") and seen["text"],
                    "the keyboard committed no word")
    require(re.fullmatch("[A-Za-z]+ ", word) is not None, f"A letter and a space typed {word!r}")
    lab.shell("type the rest of the draft", "input", "text", shlex.quote(rest.replace(" ", "%s")))
    text = word + rest
    result = {"empty": empty, "typed": above_keyboard(lab, label, text, f"{name}-typed")}

    lab.key("BACK")
    wait_for(lambda: not lab.settled_keyboard(), "Back did not hide the keyboard")
    require(lab.focused_activity() == ACTIVITY, "Back left the app instead of hiding the keyboard")
    lab.save(f"{name}-hidden", lab.screenshot()[0])
    lowered = wait_for(lambda: (seen := editor(lab, label)) and seen["bounds"][3] > empty["keyboard_top"] and seen,
                       "the composer did not return to the bottom of the screen")
    require(lowered["text"] == text, "Hiding the keyboard changed the draft")
    result["hidden"] = lowered
    lab.tap({"label": "reopen the keyboard", "tap": center(lowered)})

    for step, landscape in (("reopened", False), ("landscape", True), ("portrait", False)):
        size = rotate(lab, landscape)
        result[step] = {"screen": size, **above_keyboard(lab, label, text, f"{name}-{step}")}
        require(lab.screenshot()[1].size == size, f"{name}-{step}: the screen rotated during the check")
    require((lab.process(), created(lab)) == (process, creations), "Rotation recreated the activity")
    return text, result


def exercise(args, root, owned, proof):
    host_root = root / "h"
    ca = host_root / "ca.pem"
    owned.command([native("openssl"), "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
                   "-subj", "/CN=Bkpr private keyboard fixture", "-keyout", host_root / "ca.key", "-out", ca])
    host = Host(args.pair, owned, host_root, ca, proof)
    lab = boot_device(args, root, owned, args.out, api=args.api, hardware_keyboard=False)
    proof["emulator"] = lab.receipt
    try:
        install(lab, args.apk, PACKAGE)
        proof["apk_sha256"] = digest(args.apk)
        # Rune reads fold positions from this optional library, and must start on a device without it.
        libraries = lab.shell("list Android libraries", "pm", "list", "libraries").splitlines()
        proof["window_extensions_on_device"] = "library:androidx.window.extensions" in libraries
        onboard(lab, host)

        # Keep the frame and point of this single tap, so a tap the app ignores cannot pass for a late page.
        home = foreground_control(lab, SESSION, save="home-before-tap")
        proof["home_tap"] = home
        lab.tap(home)
        lab.save("home-after-tap", lab.screenshot()[0])
        tap_foreground(lab, "Open chat")
        text, proof["chat"] = check_composer(lab, COMPOSER, "chat", "maple draft")
        draft = wait_for(lambda: field(lab, COMPOSER, text), "the draft lost its focus")
        width = lab.screenshot()[1].width
        lab.tap({"label": "Send", "tap": (round(width - 40 * lab.display_scale()),
                                         center(draft)[1])})
        wait_for(lambda: stored(host, text), "the draft was not posted")
        require(stored(host, text) == 1, "The draft was posted more than once")
        if lab.settled_keyboard():
            lab.key("BACK")
            wait_for(lambda: not lab.settled_keyboard(), "Back did not hide the keyboard after posting")
        lab.key("BACK")

        # The chat's own title has this name too, and can still be drawn while Back leaves it.
        tap_foreground(lab, WORKSPACE, beside="Open chat")
        tap_foreground(lab, "bash", below=(WORKSPACE, 400), save="workspace-pane")
        line, proof["pane"] = check_composer(lab, "Type into pane", "pane", "willow line")
        lab.key("ENTER")

        def echoed():
            rows = inspect_pane(host, host.pane)["frame"]["rows"]
            return any(line in "".join(cell["text"] or " " for cell in row["cells"]) for row in rows)

        wait_for(echoed, "the pane did not receive the draft")
        proof["passed"] = True
        lab.shell("stop owned foreground app", "am", "force-stop", PACKAGE)
        host.stop()
    finally:
        with contextlib.suppress(RuntimeError, subprocess.SubprocessError):
            proof["last_frame"] = lab.save("last-android", lab.screenshot()[0])
        (args.out / "android.log").write_bytes(
            lab.command("collect owned Android diagnostics", *lab.adb, "logcat", "-d", "-v", "threadtime", timeout=20))


def main():
    options = argparse.ArgumentParser(add_help=False)
    options.add_argument("--api", default="35", help="Android API level of the system image in --sdk")
    run(exercise, __doc__, options)


if __name__ == "__main__":
    main()
