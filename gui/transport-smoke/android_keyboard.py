"""Keep a draft above the on-screen keyboard, in portrait and landscape, on a fresh isolated Android device.

Run like `android_prompts.py`, whose fixture and onboarding it shares, with `--api` naming the system image in
`--sdk`. The window never pans for the keyboard, and Android reports its height differently before API 30, so
check one image on each side of that. Pass `--switch-keyboards DIR` on both APIs to also switch IME apps
while editing a draft. Build the two APKs in `DIR` with `keyboards/build.sh DIR` in `.#mobile-rune`.
"""

import argparse
import contextlib
from pathlib import Path
import re
import shlex
import subprocess
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))

from run import require, wait_for
from android import ACTIVITY, PACKAGE
from android_chat import BENCH, COMPOSER, bench_shell, inspect_pane, open_shell, post_count, stored
from android_checks import check_result, run
from android_prompts import DeviceKey, onboard
from push import (background, boot_device, editor, foreground_control, install, labelled, select_text, submit_password,
                  tap_foreground)
from push_host import Host, SESSION, WORKSPACE
from runtime import digest, native

MAX_GAP = 40  # points between a composer and the keyboard; a second keyboard or bar inset adds at least 48
PANE_LINE = "Type into pane"
PASSWORD = "xyx"  # what the keyboard switch types with the two fixture keyboards
SPACE_BAR = 80  # points from the bottom of a portrait screen to the middle of the keyboard's last row
FIXTURE_IME = "dev.bkpr.fixture.ime"
KEYBOARD_KEYS = ("letter", "word", "delete", "send", "switch", "picker")
KEYBOARD_HEIGHT = 96
SYSTEM, SWITCH = "drafts above the system keyboard", "switch between two keyboard apps"


def selection(args):
    if args.switch_keyboards:
        return check_result(args, (SYSTEM, SWITCH))
    return check_result(args, (SYSTEM,), mode="system-keyboard", skipped=(SWITCH,))


def field(lab, label, text):
    """That editor, once it has the focus and holds exactly `text`."""
    seen = editor(lab, label)
    return seen if seen and seen["focused"] and seen["text"] == text else None


def mask_dots(screen, bounds, scale):
    """How many mask dots a light password field at `bounds` shows, without its border, caret or caret handle."""
    inset = round(2 * scale)
    left, top, right, bottom = bounds
    inside = screen.crop((left + inset, top + inset, right - inset, bottom - inset)).convert("L")
    ink = inside.point([255 if value < 128 else 0 for value in range(256)])
    drawn = [ink.crop((x, 0, x + 1, ink.height)).getbbox() is not None for x in range(ink.width)]
    dots = start = 0
    for x, dark in enumerate([*drawn, False]):
        if dark:
            continue
        if x > start:
            _, upper, _, lower = ink.crop((start, 0, x, ink.height)).getbbox()
            width, height = (x - start) / scale, (lower - upper) / scale
            dots += 3 <= width <= 8 and abs(width - height) <= 1
        start = x + 1
    return dots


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


def above_keyboard(lab, label, text, save, *, max_gap=MAX_GAP, dots=None):
    """Require the focused draft above the open keyboard, by `max_gap` points at most, in two equal samples.

    With `dots`, the field must also show that many mask dots.
    """
    previous = None

    def settled():
        nonlocal previous
        seen = field(lab, label, text), keyboard_top(lab)
        if dots is not None and seen[0] and mask_dots(lab.screenshot()[1], seen[0]["bounds"], lab.display_scale()) != dots:
            seen = None, seen[1]
        previous, equal = seen, all(seen) and seen == previous
        return seen if equal else None

    wanted = repr(text) if dots is None else f"of {dots} mask dots"
    draft, top = wait_for(settled, f"{save}: no focused draft {wanted} with an open keyboard", 30)
    frame = lab.save(save, lab.screenshot()[0])
    gap = (top - draft["bounds"][3]) / lab.display_scale()
    result = {"draft": draft, "keyboard_top": top, "gap": round(gap, 1), "frame": frame}
    require(gap >= 0 and (max_gap is None or gap <= max_gap), f"{save}: the draft is not directly above the keyboard: {result}")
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


def selected_keyboard(lab):
    return lab.shell("read selected Android keyboard", "settings", "get", "secure", "default_input_method")


def select_keyboard(lab, component):
    lab.shell("select keyboard on the owned AVD", "ime", "set", component)
    wait_for(lambda: selected_keyboard(lab) == component, f"Android did not select {component}")


def keyboard_component(variant):
    return f"{FIXTURE_IME}.{variant}/{FIXTURE_IME}.Keys"


def keyboard_events(lab):
    events = lab.command("read keyboard fixture events", *lab.adb, "logcat",
                         "-d", "-v", "raw", "-s", "BkprFixtureIme:I").decode().splitlines()
    return [event for event in events if event.startswith(f"{FIXTURE_IME}.")]


def start_inputs(lab):
    """What Android's input service recorded of each input start, oldest first, by sequence number."""
    report = lab.shell("read Android input history", "dumpsys", "input_method")
    starts = re.findall(r"StartInput #(\d+):\s+time=[^\n]*? reason=(\w+)[^\n]*\n\s*imeToken=[^\n]*?\[([^\]\n]*)\][^\n]*\n"
                        r"\s*targetWin=[^\n]*?\[([^\]\n]*)\]", report)
    require(starts, "Android's input service lists no input start")
    return {int(number): (reason, keyboard, package) for number, reason, keyboard, package in starts}


def keyboard_frame(lab, label, variant, text, step, since, max_gap, dots):
    component = keyboard_component(variant)
    package = component.split("/")[0]
    wait_for(lambda: selected_keyboard(lab) == component
             and f"{package} start {PACKAGE}" in keyboard_events(lab)[since:],
             f"Keyboard {variant.upper()} did not start input for Bkpr at {step}")
    frame = above_keyboard(lab, label, text, f"switch-{step}", max_gap=max_gap, dots=dots)
    require(selected_keyboard(lab) == component, f"Keyboard selection changed at {step}")
    pid = lab.shell("read fixture keyboard process", "pidof", package)
    require(pid.isdecimal(), f"Keyboard {variant.upper()} did not have one live Android process")
    return {**frame, "component": component, "pid": int(pid)}


def tap_keyboard(lab, frame, key):
    _, screen, _ = lab.screenshot()
    x = round((KEYBOARD_KEYS.index(key) + 0.5) * screen.width / len(KEYBOARD_KEYS))
    y = frame["keyboard_top"] + round(KEYBOARD_HEIGHT * lab.display_scale() / 2)
    require(frame["keyboard_top"] < y < screen.height, "The fixture key is outside the visible keyboard")
    lab.tap({"label": f"fixture keyboard {key}", "tap": (x, y)})


class Typist:
    """Types in one field of the app with two separate keyboard apps that replace each other.

    `receipt` keeps every frame and key. Its `late_binds` lists the switches after which Android's input service
    started the new keyboard only once that had made its session. Android then has the app make one more input
    connection, and discards it. It can also skip that, and such a switch does not show that Rune survives it.
    """

    def __init__(self, lab, label, name, receipt, *, masked=False, max_gap=MAX_GAP):
        self.lab, self.label, self.name, self.receipt = lab, label, name, receipt
        self.masked, self.max_gap = masked, max_gap
        self.variant, self.text = "a", ""
        self.start = self.since = len(keyboard_events(lab))
        self.expected, self.frames = [], {}
        receipt.update(status="running", frames=self.frames, late_binds=[], switches=0)
        select_keyboard(lab, keyboard_component(self.variant))

    def look(self, step):
        # Rune tells accessibility nothing about a password, not even its length.
        shown, dots = ("", len(self.text)) if self.masked else (self.text, None)
        self.frame = self.frames[step] = keyboard_frame(self.lab, self.label, self.variant, shown, f"{self.name}-{step}",
                                                        self.since, self.max_gap, dots)

    def key(self, name):
        tap_keyboard(self.lab, self.frame, name)
        self.expected.append(f"{FIXTURE_IME}.{self.variant} key {name}")

    def write(self, steps):
        """Type each step's `letter` or open `word`, then switch by its `switch` or `picker` key, if it names one."""
        for index, (typed, trigger) in enumerate(steps):
            self.key(typed)
            letter = "x" if self.variant == "a" else "y"
            self.text += letter * 2 if typed == "word" else letter
            if typed == "word":
                # Accessibility need not report a word before it is committed, which the switch must do.
                require(trigger, "An open word needs a switch to follow")
                expected = self.expected[-1]
                wait_for(lambda: expected in keyboard_events(self.lab)[self.since:], "the keyboard composed no word")
                self.lab.save(f"switch-{self.name}-{index}-composing", self.lab.screenshot()[0])
            else:
                self.look(f"{index}-typed")
            if trigger:
                self.switch(trigger, f"{index}-{trigger}")

    def switch(self, trigger, step):
        seen, before = max(start_inputs(self.lab)), self.frame["pid"]
        self.since = len(keyboard_events(self.lab))
        self.key(trigger)
        self.variant = "b" if self.variant == "a" else "a"
        if trigger == "picker":
            select_text(self.lab, f"Bkpr test keyboard {self.variant.upper()}")
        self.look(step)
        require(self.frame["pid"] != before, f"{step}: the same process served both keyboards")
        target = keyboard_component(self.variant), PACKAGE
        reasons = [start[0] for number, start in sorted(start_inputs(self.lab).items())
                   if number > seen and start[1:] == target]
        require(reasons, f"{step}: Android recorded no input start for the new keyboard")
        self.frame["input_starts"] = reasons
        self.receipt["switches"] += 1
        if "SESSION_CREATED_BY_IME" in reasons:
            self.receipt["late_binds"].append(step)

    def finish(self):
        """Require that every key was heard exactly once."""
        actions = [event for event in keyboard_events(self.lab)[self.start:] if " key " in event]
        self.receipt.update(actions=actions, status="passed" if actions == self.expected else "failed")
        require(actions == self.expected, f"Expected exactly one of each keyboard action; got {actions}")


def send_by_keyboard(lab, host, typist):
    """Send the draft with the keyboard's action. The chat then takes the focus and the keyboard closes, as in Slint."""
    typist.key("send")
    wait_for(lambda: stored(host, typist.text), f"The IME Send action did not post {typist.text!r}")
    left = wait_for(lambda: (seen := editor(lab, COMPOSER)) and seen["text"] == "" and not seen["focused"] and seen,
                    "IME Send did not leave an empty, unfocused draft", 30)
    wait_for(lambda: not lab.settled_keyboard(), "IME Send did not close the keyboard")
    return {"body": typist.text, "posts": stored(host, typist.text), "field": left}


def check_chat_switch(lab, host, receipt):
    """Keep the original editor, and the word left open in it, while two IME services replace each other."""
    typist = Typist(lab, COMPOSER, "chat", receipt)
    tap_foreground(lab, "Open chat", beside=WORKSPACE)
    tap_foreground(lab, COMPOSER)
    activity = lab.process(), created(lab)
    require(activity[1], "Android logged no activity creation to compare with")
    typist.look("open")
    # Switch more than once, with and without the picker taking window focus: Android may skip the late bind.
    typist.write((("letter", "switch"), ("letter", "picker"), ("letter", "picker"), ("letter", "switch"),
                  ("letter", "switch"), ("word", "picker"), ("word", "switch"), ("letter", "picker"), ("letter", None)))
    typist.key("delete")
    typist.text = text = typist.text[:-1]
    typist.look("deleted")
    require((lab.process(), created(lab)) == activity, "The keyboard swap recreated Bkpr's activity")
    require(stored(host, text) == 0, "The IMEs posted the draft before Send")
    posts = post_count(host)
    sent = receipt["sent"] = [send_by_keyboard(lab, host, typist)]
    # Send right after an open word, with nothing else to end it: Android leaves that to the editor.
    tap_foreground(lab, COMPOSER)
    typist.text = ""
    typist.look("reopened")
    typist.key("word")
    typist.text = ("x" if typist.variant == "a" else "y") * 2
    require(stored(host, typist.text) == 0, "The fixture already holds the open word as a post")
    sent.append(send_by_keyboard(lab, host, typist))
    require(stored(host, text) == 1, "The second Send posted the first draft again")
    receipt["durable_posts"] = post_count(host) - posts
    require(receipt["durable_posts"] == len(sent), "The IME Send action did not post exactly once each time")
    typist.finish()


def check_long_line(lab, host, short):
    """A long command grows its field as far as the window allows, reaches the shell once, and leaves a one-row field."""
    out = host.root / "long-line"
    word = "".join(f"{index:03}." for index in range(55))
    command = f"echo {word} >> {shlex.quote(str(out))}"
    height = lambda seen: seen["bounds"][3] - seen["bounds"][1]
    lab.shell("type a long command", "input", "text", shlex.quote(command.replace(" ", "%s")))
    grown = above_keyboard(lab, PANE_LINE, command, "pane-long")
    require(height(grown["draft"]) >= 2 * height(short), f"A long command did not grow its field: {grown}, was {short}")
    # On its side the window leaves room for few rows, and the field must scroll instead of growing under the keyboard.
    scale = lab.display_scale()
    rotate(lab, True)
    sideways = above_keyboard(lab, PANE_LINE, command, "pane-long-landscape")
    enter = wait_for(lambda: labelled(lab, "Enter"), "the pane has no Enter button")["bounds"]
    sideways["enter"] = left, top, right, bottom = tuple(map(int, re.findall(r"-?\d+", enter)))
    whole = min(right - left, bottom - top) >= 40 * scale and 0 <= top and bottom <= sideways["keyboard_top"]
    require(whole, f"Enter is not whole above the keyboard in landscape: {sideways}")
    require(sideways["draft"]["bounds"][1] >= 0 and height(sideways["draft"]) >= 17 * scale,
            f"No whole row of the command shows in landscape: {sideways}")
    rotate(lab, False)
    upright = above_keyboard(lab, PANE_LINE, command, "pane-long-portrait")
    require(height(upright["draft"]) == height(grown["draft"]), f"Turning back changed the field: {upright}, was {grown}")
    require(not out.exists(), "The shell ran the command before it was submitted")
    lab.key("ENTER")
    wait_for(lambda: out.is_file() and out.read_bytes(), "the shell did not run the long command")
    emptied = above_keyboard(lab, PANE_LINE, "", "pane-long-sent")
    require(height(emptied["draft"]) == height(short), f"The field kept its height after the command: {emptied}, was {short}")
    require(out.read_bytes() == f"{word}\n".encode(), "The shell did not receive the long command exactly once")
    return {"command": command, "grown": grown, "landscape": sideways, "portrait": upright, "sent": emptied}


def check_pane_switch(lab, host, pane, receipt):
    """Keep a pane line, and the word left open in it, through both ways to switch keyboards."""
    typist = Typist(lab, PANE_LINE, "pane", receipt)
    line = wait_for(lambda: editor(lab, PANE_LINE), "the pane offers no line to type into")
    lab.tap({"label": PANE_LINE, "tap": center(line)})
    typist.look("open")
    typist.write((("letter", "switch"), ("word", "picker"), ("letter", None)))
    lab.key("ENTER")
    wait_for(lambda: echoed(host, pane, typist.text), "the pane did not receive the line exactly")
    typist.finish()


def check_password_switch(lab, out, keys, receipt):
    """Type an SSH password with both keyboards, which the server accepts only if every key arrived in order."""
    background(lab)
    keys.refuse()
    # The dialog has room of its own around the field, so its place over the keyboard is not checked.
    typist = Typist(lab, "Password", "password", receipt, masked=True, max_gap=None)
    before = keys.passwords(out)
    lab.launch()
    foreground_control(lab, "SSH password", save="password-asked", text_only=True, timeout=60)
    asked = wait_for(lambda: editor(lab, "Password"), "the password form has no field")
    lab.tap({"label": "Password", "tap": center(asked)})
    typist.look("open")
    typist.write((("letter", "switch"), ("letter", "picker"), ("letter", None)))
    require(typist.text == PASSWORD, "The steps do not type the fixture password")
    require(keys.passwords(out) == before, "The app sent the password before it was submitted")
    submit_password(lab)
    foreground_control(lab, "Connected", save="password-connected", text_only=True, timeout=60)
    receipt["password_logins"] = [before, keys.passwords(out)]
    require(receipt["password_logins"][1] > before, "The server accepted no password")
    require(not shows_refusal(lab, lab.screenshot()[1]), "The page still says that the server refused the key")
    typist.finish()


def shows_refusal(lab, screen):
    """Whether `screen` says that the server refused the device key."""
    return "authentication rejected" in lab.screen_text(screen)


def echoed(host, pane, text):
    """Whether the shell shows exactly `text` after one of its prompts."""
    rows = inspect_pane(host, pane)["frame"]["rows"]
    return any("".join(cell["text"] or " " for cell in row["cells"]).rstrip().endswith(f"$ {text}") for row in rows)


def leave_chat(lab):
    if lab.settled_keyboard():
        lab.key("BACK")
        wait_for(lambda: not lab.settled_keyboard(), "Back did not hide the keyboard after posting")
    lab.key("BACK")


def exercise(args, root, owned, proof):
    host_root = root / "h"
    ca = host_root / "ca.pem"
    owned.command([native("openssl"), "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
                   "-subj", "/CN=Bkpr private keyboard fixture", "-keyout", host_root / "ca.key", "-out", ca])
    host = Host(args.pair, owned, host_root, ca, proof)
    keys = DeviceKey(host, PASSWORD) if args.switch_keyboards else None
    lab = boot_device(args, root, owned, args.out, api=args.api, hardware_keyboard=False)
    proof["emulator"] = lab.receipt
    keyboards = proof["keyboard_switch"] = {"status": "not requested"}
    try:
        install(lab, args.apk, PACKAGE)
        proof["apk_sha256"] = digest(args.apk)
        if args.switch_keyboards:
            keyboards.update(status="pending", apk_sha256={}, chat={}, pane={}, password={})
            for name in ("a", "b"):
                apk = args.switch_keyboards / f"keyboard-{name}.apk"
                package = f"{FIXTURE_IME}.{name}"
                install(lab, apk, package)
                keyboards["apk_sha256"][package] = digest(apk)
                lab.shell("enable fixture keyboard on the owned AVD", "ime", "enable", keyboard_component(name))
        # Rune reads fold positions from this optional library, and must start on a device without it.
        libraries = lab.shell("list Android libraries", "pm", "list", "libraries").splitlines()
        proof["window_extensions_on_device"] = "library:androidx.window.extensions" in libraries
        onboard(lab, host)
        # The other workspace's pane runs the fixture agent, which has no prompt and runs no commands.
        shell = bench_shell(host)

        # Keep the frame and point of this single tap, so a tap the app ignores cannot pass for a late page.
        home = foreground_control(lab, SESSION, save="home-before-tap")
        proof["home_tap"] = home
        lab.tap(home)
        lab.save("home-after-tap", lab.screenshot()[0])
        tap_foreground(lab, "Open chat", beside=WORKSPACE)
        text, proof["chat"] = check_composer(lab, COMPOSER, "chat", "maple draft")
        draft = wait_for(lambda: field(lab, COMPOSER, text), "the draft lost its focus")
        width = lab.screenshot()[1].width
        lab.tap({"label": "Send", "tap": (round(width - 40 * lab.display_scale()),
                                         center(draft)[1])})
        wait_for(lambda: stored(host, text), "the draft was not posted")
        require(stored(host, text) == 1, "The draft was posted more than once")
        leave_chat(lab)

        if args.switch_keyboards:
            foreground_control(lab, "Open chat", beside=WORKSPACE)
            original = selected_keyboard(lab)
            check_chat_switch(lab, host, keyboards["chat"])
            leave_chat(lab)
            select_keyboard(lab, original)

        tap_foreground(lab, BENCH)
        open_shell(lab, host, shell, BENCH, save="workspace-pane")
        line, proof["pane"] = check_composer(lab, PANE_LINE, "pane", "willow line")
        lab.key("ENTER")
        wait_for(lambda: echoed(host, shell, line), "the pane did not receive the draft")
        proof["pane_long"] = check_long_line(lab, host, proof["pane"]["empty"]["draft"])
        if args.switch_keyboards:
            check_pane_switch(lab, host, shell, keyboards["pane"])
            leave_chat(lab)
            foreground_control(lab, "Open chat", beside=WORKSPACE)
            check_password_switch(lab, args.out, keys, keyboards["password"])
            late = [f"{place} {step}" for place in ("chat", "pane", "password") for step in keyboards[place]["late_binds"]]
            keyboards.update(status="passed", discarded_connection="reached" if late else "not reached", late_binds=late)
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
    options.add_argument("--switch-keyboards", type=lambda path: Path(path).absolute(), metavar="DIR",
                         help="also test switching the two IME apps built by keyboards/build.sh")
    run(exercise, __doc__, options, select=selection)


if __name__ == "__main__":
    main()
