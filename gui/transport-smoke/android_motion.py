"""Let go of real Back gestures and take the jump circle, with Android's animations on and then off.

Run like `android_prompts.py`, inside the same private namespace; `--night` checks the dark theme. Every other
script here turns Android's animations off, which Rune takes as Reduce Motion, so only this one sees pages move.

It never times anything. A page that is let go must be pictured on its way, going on from where the finger held it: one
that only ends in the right place may have snapped there. A software renderer draws few frames a second, so a check that
catches none in `ROUNDS` tries fails as inconclusive, which does not say that the page snapped.
"""

import argparse
import contextlib
from contextlib import contextmanager
from pathlib import Path
import re
import shutil
import subprocess
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))

from PIL import Image, ImageChops, ImageStat
from run import require, wait_for
from android import ACTIVITY, PACKAGE
from android_chat import COMPOSER
from android_checks import run
from android_keyboard import center
from android_prompts import onboard, set_screen
from push import app_nodes, boot_device, editor, foreground_control, install, middle
from push_host import Host, SESSION, WORKSPACE
from runtime import digest, native

GESTURAL = "com.android.internal.systemui.navbar.gestural"
THREE_BUTTONS = "com.android.internal.systemui.navbar.threebutton"
TOUCH = "input touchscreen motionevent"
FOLDER = "/data/local/tmp/bkpr-motion"
CAPTURES, BEFORE = 40, 3  # pictures of one release, and how many of them come before it
ROUNDS = 3  # tries at catching a movement half way
HOLD = 0.35  # share of the screen's width at which the finger rests before it lets go
MOVED = 1.0  # levels, averaged over blocks: letters drawn anew in place stay below 0.3, a page on its way is above 2
APART = 0.002  # share of the pixels in which two different poses differ, at least
# Share of the pixels that may be no mix of two pages while one fades over the other: glass blurs its backdrop anew.
OFF_FADE = 0.02
# Pixels, density and font scale: the usual screen, and the same layout on a quarter of the pixels, for more frames.
USUAL, QUARTER = (1080, 2160, 420, 1.0), (540, 1080, 210, 1.0)
OPEN_SESSION, OPEN_CHAT = f"Open session {SESSION}", f"Open chat for {WORKSPACE}"
MANAGE, JUMP = "Manage sessions", "Jump to latest message"
REPORT = "Report {}: the quick brown fox jumps over the lazy dog while glass floats above this line."


# What the screen shows

def bars(lab):
    """The rows where the status bar ends and the navigation bar starts."""
    displays = lab.shell("read the system bars", "dumpsys", "window", "displays")
    frame = lambda kind: re.search(rf"type={kind} frame=\[\d+,(\d+)\]\[\d+,(\d+)\]", displays)
    status, navigation = frame("statusBars"), frame("navigationBars")
    require(status and navigation, "Android did not report its system bars")
    return int(status[2]), int(navigation[1])


def arrow(size):
    """Where Android draws its own Back arrow, beside a finger a third of the way down."""
    width, height = size
    top, bottom = height // 3 - height // 8, height // 3 + height // 14
    return (0, top, width // 4, bottom), (width - width // 4, top, width, bottom)


def differing(one, other, hidden=()):
    """The share of the pixels outside the `hidden` boxes in which two pictures differ at all."""
    require(one.size == other.size, "The screen changed size")
    delta = ImageChops.difference(one.convert("RGB"), other.convert("RGB"))
    for box in hidden:
        delta.paste((0, 0, 0), box)
    # The strongest channel of each pixel.
    red, green, blue = delta.split()
    levels = ImageChops.lighter(ImageChops.lighter(red, green), blue).histogram()
    return sum(levels[1:]) / (one.width * one.height)


def travelled(one, other, hidden=()):
    """How far apart two pictures are in levels averaged over blocks, which letters drawn anew hardly change."""
    pair = [picture.convert("L") for picture in (one, other)]
    for picture in pair:
        for box in hidden:
            picture.paste(0, box)
    return ImageStat.Stat(ImageChops.difference(*(each.reduce(max(1, each.width // 68)) for each in pair))).mean[0]


def outside(frame, one, other, hidden=()):
    """The share of `frame` that is no mix of `one` and `other`, as a page moving between them would be."""
    frame, one, other = (each.convert("L") for each in (frame, one, other))
    over = ImageChops.subtract(frame, ImageChops.lighter(one, other))
    under = ImageChops.subtract(ImageChops.darker(one, other), frame)
    off = ImageChops.lighter(over, under)
    for box in hidden:
        off.paste(0, box)
    return sum(off.histogram()[9:]) / (frame.width * frame.height)


class Views:
    """Pictures of the app, compared everywhere but in the status bar, whose clock runs."""

    def __init__(self, lab, still=0):
        """`still` is the share of the picture that may change while it rests."""
        self.lab, self.clock, self.still = lab, bars(lab)[0], still

    def hidden(self, size, gesture=False):
        return ((0, 0, size[0], self.clock), *(arrow(size) if gesture else ()))

    def apart(self, one, other, gesture=False):
        return differing(one, other, self.hidden(one.size, gesture))

    def travelled(self, one, other):
        return travelled(one, other, self.hidden(one.size, True))

    def left(self, picture, opened, closed):
        """How far a page is from resting open, 0, towards being gone, 1: which of the two `picture` is nearer to."""
        whole, gone = self.travelled(picture, opened), self.travelled(picture, closed)
        return whole / (whole + gone)

    def on_the_way(self, pictures, held, opened, closed, *, leaving):
        """The pictures of a page that went on from `held` the way it was let go, and is not at rest yet."""
        before = self.left(held, opened, closed)
        return [each for each in pictures
                if all(self.travelled(each, pose) > MOVED for pose in (held, opened, closed))
                and (self.left(each, opened, closed) > before) == leaving]

    def at_rest(self, name, *, gesture=False, limit=30):
        """The picture once two in a row, a second apart, are alike, with the app in front."""
        deadline, before = time.monotonic() + limit, None
        while time.monotonic() < deadline:
            png, screen, _ = self.lab.screenshot()
            if self.lab.focused_activity() != ACTIVITY:
                before = None
            elif before is not None and self.apart(before, screen, gesture) <= self.still:
                self.lab.save(name, png)
                return screen
            else:
                before = screen
            time.sleep(1)
        self.lab.save(f"{name}-moving", self.lab.screenshot()[0])
        raise RuntimeError(f"Inconclusive: {name} was not at rest within {limit} s")

    def same(self, one, other, what):
        share = self.apart(one, other)
        require(share <= self.still, f"{what}: {share:.5%} of the picture differs")


def bounds(node):
    return tuple(map(int, re.findall(r"-?\d+", node["bounds"])))


def visible(nodes, label):
    """The first node on screen whose name starts with `label`; one scrolled away has empty bounds."""
    for node in nodes:
        left, top, right, bottom = bounds(node)
        if right > left and bottom > top and any(
                node.get(name, "").startswith(label) for name in ("content-desc", "text")):
            return node
    return None


def shown(lab, label, *, gone=None, timeout=40):
    """Wait until one look at the page finds `label` and not `gone`."""
    def seen():
        nodes = app_nodes(lab)
        return None if gone and visible(nodes, gone) else visible(nodes, label)

    return wait_for(seen, f"{label!r} is not shown" + (f" without {gone!r}" if gone else ""), timeout)


def tap(lab, label):
    lab.tap({"label": label, "tap": middle(shown(lab, label))})


def require_not_typing(lab, what):
    field = editor(lab, COMPOSER)
    require(not lab.settled_keyboard() and not (field and field["focused"]), f"{what}: the message field is in use")


def close_keyboard(lab):
    if lab.settled_keyboard():
        lab.key("BACK")
        wait_for(lambda: not lab.settled_keyboard(), "Back did not hide the keyboard")


# Android's settings

def navigate_by(lab, overlay):
    """Switch the owned emulator's navigation: `GESTURAL` or `THREE_BUTTONS`."""
    lab.shell("choose the navigation mode", "cmd", "overlay", "enable-exclusive", "--user", "0", "--category", overlay)
    mode = "2" if overlay == GESTURAL else "0"
    wait_for(lambda: lab.shell("read the navigation mode", "settings", "get", "secure", "navigation_mode") == mode,
             f"Android did not switch to {overlay}", 30)
    if overlay == GESTURAL:
        # The setting alone does not mean that anything watches the screen's edges yet.
        wait_for(lambda: re.search(r"(?m)name='\[Gesture Monitor\] edge-swipe'.*\bdisplayId=0$",
                                   lab.shell("read the input monitors", "dumpsys", "input")),
                 "Android never watched the screen's edges", 30)


def restart(lab, *, moving, night):
    """Start the app anew at Home; a running one does not reliably notice the animation setting."""
    scale = 1 if moving else 0
    lab.shell("stop Bkpr", "am", "force-stop", PACKAGE)
    lab.shell("set the animation scale", "settings", "put", "global", "animator_duration_scale", scale)
    stored = lab.shell("read the animation scale", "settings", "get", "global", "animator_duration_scale")
    require(float(stored) == scale, f"Android kept an animation scale of {stored}")
    lab.shell("set the theme", "cmd", "uimode", "night", "yes" if night else "no")
    lab.launch()
    qualifiers = lab.shell("read the theme", "am", "get-config").splitlines()[0].split("-")
    require(("night" in qualifiers) == night, f"Android did not switch the theme: {qualifiers}")
    # Home names a session only once its remote is connected.
    shown(lab, OPEN_SESSION, timeout=90)


# Gestures

@contextmanager
def held_back(lab, edge):
    """A finger that has gone back from `edge` and rests there. Yields where it is and a list; the block must lift the
    finger and then put something in the list, or it is cancelled here."""
    width, height = lab.screenshot()[1].size
    y, start, inward = height // 3, *((1, 1) if edge == "left" else (width - 2, -1))
    steps = [round(start + inward * width * HOLD * step / 8) for step in range(1, 9)]
    lifted = []
    try:
        require(lab.focused_activity() == ACTIVITY, "Refusing to swipe an unfocused foreground fixture")
        # Without a pause in between: Android takes a finger that rests at the edge for something else.
        lab.shell("swipe in from the edge", " && sleep 0.02 && ".join(
            [f"{TOUCH} DOWN {start} {y}", *(f"{TOUCH} MOVE {x} {y}" for x in steps)]), timeout=60)
        yield steps[-1], y, lifted
    finally:
        if not lifted:
            lab.shell("cancel the swipe", f"{TOUCH} CANCEL {steps[-1]} {y}", timeout=60)


def record(lab, name, command):
    """Run the shell `command` while Android pictures itself.

    Returns the pictures begun after it, and keeps each that differs from the one before."""
    lab.shell("picture a change", f"""
rm -rf {FOLDER}; mkdir {FOLDER}
(i=0; while [ $i -lt {CAPTURES} ]; do
  a=$(date +%s%N); screencap {FOLDER}/$i && echo $i $a >> {FOLDER}/times; i=$((i+1)); done) &
until [ -e {FOLDER}/{BEFORE} ]; do sleep 0.05; done
date +%s%N > {FOLDER}/at
{command}
echo $? > {FOLDER}/exit
wait""", timeout=120)
    folder = lab.output / f"pictures-{name}"
    try:
        lab.command("fetch the pictures", *lab.adb, "pull", FOLDER, folder, timeout=120)
        lab.shell("remove the pictures", "rm", "-rf", FOLDER)
        require((folder / "exit").read_text().strip() == "0", f"{name}: Android refused the input")
        at, after, kept = int((folder / "at").read_text()), [], None
        for line in (folder / "times").read_text().splitlines():
            index, started = map(int, line.split())
            picture = raw_picture((folder / str(index)).read_bytes())
            if kept is None or ImageChops.difference(kept, picture).getbbox():
                picture.save(lab.output / f"{name}-{index:02}{'-after' if started >= at else ''}.png")
                kept = picture
            if started >= at:
                after.append(picture)
    finally:
        shutil.rmtree(folder, ignore_errors=True)
    require(after, f"Inconclusive: {name} has no picture from after the input")
    return after


def raw_picture(data):
    """Android's uncompressed screen capture: width, height, format and colour space, then RGBA."""
    width, height, layout = (int.from_bytes(data[at:at + 4], "little") for at in (0, 4, 8))
    require(layout == 1 and len(data) == 16 + width * height * 4, f"Unexpected capture: {width}x{height}, {layout}")
    return Image.frombytes("RGBA", (width, height), data[16:]).convert("RGB")


# The checks

def half_way(views, pictures, *poses, gesture=True):
    """The pictures that show none of `poses`."""
    return [picture for picture in pictures if all(views.apart(picture, pose, gesture) > APART for pose in poses)]


def back_over(lab, proof, name, go, page, parent, *, moving):
    """Hold, cancel and commit Back over the page that `go` opens, and compare every end with the start.

    `page` and `parent` name something that only the one or the other shows."""
    views, found = Views(lab), proof.setdefault("back", {}).setdefault(name, {"cancelled": [], "committed": []})

    def leave_with_key():
        lab.key("BACK")
        shown(lab, parent, gone=page)

    shown(lab, parent, gone=page)
    # Once there and back first, so that no picture is from before the page was ever loaded.
    go()
    shown(lab, page, gone=parent)
    close_keyboard(lab)
    leave_with_key()
    closed = views.at_rest(f"{name}-parent")
    go()
    shown(lab, page, gone=parent)
    opened = views.at_rest(f"{name}-page")
    require(views.apart(opened, closed) > APART, f"{name}: the page looks like its parent")
    require(not lab.settled_keyboard(), f"{name}: Back would only close the keyboard")

    def hold(edge, action, label):
        with held_back(lab, edge) as (x, y, lifted):
            held = views.at_rest(f"{name}-{label}-held", gesture=True)
            if moving:
                require(views.travelled(held, opened) > MOVED, f"{name}: the page did not follow the finger")
                require(views.travelled(held, closed) > MOVED, f"{name}: the page left before it was let go")
            else:
                share = views.apart(held, opened, True)
                require(share == 0, f"{name}: the page moved with Reduce Motion on: {share:.4%}")
            pictures = record(lab, f"{name}-{label}", f"{TOUCH} {action} {x} {y}")
            lifted.append(action)
            return held, pictures

    for turn in range(ROUNDS):
        held, pictures = hold("left", "CANCEL", f"cancel-{turn}")
        after = views.at_rest(f"{name}-cancel-{turn}-rest")
        shown(lab, page, gone=parent)
        views.same(after, opened, f"{name}: the page rests differently after a cancelled Back")
        require(not any(views.apart(picture, closed, True) <= APART for picture in pictures),
                f"{name}: its parent flashed up after a cancelled Back")
        going = views.on_the_way(pictures, held, opened, closed, leaving=False)
        found["cancelled"].append({"pictures": len(pictures), "on_the_way": len(going)})
        if not moving:
            require(not half_way(views, pictures, opened, closed),
                    f"{name}: a cancelled Back moved the page with Reduce Motion on")
        if going or not moving:
            break

    for turn in range(ROUNDS):
        held, pictures = hold("right", "UP", f"commit-{turn}")
        shown(lab, parent, gone=page)
        views.same(views.at_rest(f"{name}-commit-{turn}-rest"), closed,
                   f"{name}: Back ended on another picture than its parent")
        going = views.on_the_way(pictures, held, opened, closed, leaving=True)
        found["committed"].append({"pictures": len(pictures), "on_the_way": len(going)})
        if not moving:
            hidden = views.hidden(opened.size, True)
            between = half_way(views, pictures, opened, closed)
            found["off_fade"] = shares = [round(outside(each, opened, closed, hidden), 5) for each in between]
            require(max(shares, default=0) <= OFF_FADE,
                    f"{name}: with Reduce Motion on, the page did not fade in place as one sheet: {shares}")
        go()
        shown(lab, page, gone=parent)
        views.same(views.at_rest(f"{name}-reopened-{turn}"), opened, f"{name}: the page opens differently after Back")
        if going or not moving:
            break
    leave_with_key()
    # Last, so that one that was not caught costs no other result.
    missed = [end for end in ("cancelled", "committed") if moving and not found[end][-1]["on_the_way"]]
    require(not missed, f"Inconclusive: {name}: no picture of the page on its way after it was let go: {missed}")


def strength(picture, box):
    """How far the arrow of the round button in `box` stands out from its face, in levels."""
    left, top, right, bottom = box
    inset = (right - left) // 3
    # Its lower half: text behind the button already shows through above that.
    face = picture.convert("L").crop((left + inset, (top + bottom) // 2, right - inset, bottom - inset))
    middle = ImageStat.Stat(face).median[0]
    return max(abs(middle - level) for level in face.getextrema())


def fading(views, pictures, offered, latest, box):
    """The pictures with the chat already at its end and the circle in `box` neither whole nor gone, or with the chat
    itself between its two places."""
    hidden, full = (*views.hidden(latest.size), box), strength(offered, box)
    return [each for each in half_way(views, pictures, offered, latest, gesture=False)
            if (0.05 < strength(each, box) / full < 0.95 if differing(each, latest, hidden) <= APART
                else differing(each, offered, hidden) > APART)]


def jump(lab, proof, name, *, moving):
    """From a chat at its end: scrolled away it offers the circle, whose tap returns there and opens no keyboard."""
    views, found = Views(lab), proof.setdefault("jump", {}).setdefault(name, {"rounds": []})
    latest = views.at_rest(f"{name}-latest")
    width, height = latest.size
    require(visible(app_nodes(lab), JUMP) is None, f"{name}: the circle is offered at the latest message")
    for turn in range(ROUNDS):
        require_not_typing(lab, name)
        lab.swipe("scroll up through the chat", (width // 2, height * 2 // 5), (width // 2, height * 7 // 10))
        circle = shown(lab, JUMP)
        offered = views.at_rest(f"{name}-offered-{turn}")
        x, y = middle(circle)
        require(lab.focused_activity() == ACTIVITY, "Refusing to tap an unfocused foreground fixture")
        pictures = record(lab, f"{name}-{turn}", f"input tap {x} {y}")
        # A keyboard can follow the focus by seconds, after a picture that already looks settled.
        until = time.monotonic() + 6
        while time.monotonic() < until:
            require_not_typing(lab, f"{name}: after the tap")
        views.same(views.at_rest(f"{name}-taken-{turn}"), latest,
                   f"{name}: one tap did not return to the latest message")
        require(visible(app_nodes(lab), JUMP) is None, f"{name}: the circle stays at the latest message")
        going = fading(views, pictures, offered, latest, bounds(circle))
        found["rounds"].append({"circle": circle["bounds"], "pictures": len(pictures), "on_the_way": len(going)})
        if going or not moving:
            break
    require(not moving or found["rounds"][-1]["on_the_way"],
            f"Inconclusive: {name}: no picture between the tap and rest in {ROUNDS} rounds")
    # The field itself must still open the keyboard, or its absence above means nothing.
    field = wait_for(lambda: editor(lab, COMPOSER), "the chat has no message field")
    lab.tap({"label": COMPOSER, "tap": center(field)})
    wait_for(lambda: lab.keyboard_visible() and (seen := editor(lab, COMPOSER)) and seen["focused"],
             f"{name}: the message field does not open the keyboard")
    lab.save(f"{name}-field-tapped", lab.screenshot()[0])
    close_keyboard(lab)


def motion(lab, proof, stage, theme):
    """Every check here with animations on, then those that Reduce Motion changes. Needs gesture navigation."""
    night = theme == "dark"

    def fresh(moving, screen=USUAL):
        set_screen(lab, screen)
        restart(lab, moving=moving, night=night)

    def chat_page():
        tap(lab, OPEN_SESSION)
        shown(lab, OPEN_CHAT)

    for moving in (True, False):
        kind = f"{theme}-{'moving' if moving else 'reduced'}"

        def workspaces():
            fresh(moving, QUARTER if moving else USUAL)
            back_over(lab, proof, f"{kind}-workspaces", lambda: tap(lab, OPEN_SESSION), OPEN_CHAT, MANAGE,
                      moving=moving)

        def chat():
            fresh(moving, QUARTER if moving else USUAL)
            chat_page()
            back_over(lab, proof, f"{kind}-chat", lambda: tap(lab, OPEN_CHAT), COMPOSER, OPEN_CHAT, moving=moving)

        def circle():
            fresh(moving)
            chat_page()
            tap(lab, OPEN_CHAT)
            shown(lab, COMPOSER, gone=OPEN_CHAT)
            jump(lab, proof, f"{kind}-jump", moving=moving)

        for check in (workspaces, chat, circle):
            stage(f"{kind}-{check.__name__}", check)


# The run

class Stages:
    """Runs each check on its own, so that a failed one doesn't hide the others."""

    def __init__(self, lab, proof):
        self.lab, self.found, self.failures = lab, proof.setdefault("stages", {}), []

    def __call__(self, name, action):
        try:
            action()
            self.found[name] = "passed"
        except (RuntimeError, OSError, ValueError, LookupError, AttributeError, TypeError,
                subprocess.SubprocessError) as error:
            self.found[name] = f"{type(error).__name__}: {error}"
            self.failures.append(name)
            with contextlib.suppress(RuntimeError, OSError, subprocess.SubprocessError):
                self.lab.save(f"failed-{name}", self.lab.screenshot()[0])
        print("stage", name, self.found[name], flush=True)

    def done(self):
        require(not self.failures, f"Failed stages: {', '.join(self.failures)}")


def visit(args, root, owned, proof, checks):
    """Install the app on an owned emulator with a session and a long chat, and run `checks(lab, host, stage)`."""
    host_root = root / "h"
    ca = host_root / "ca.pem"
    owned.command([native("openssl"), "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
                   "-subj", "/CN=Bkpr private motion fixture", "-keyout", host_root / "ca.key", "-out", ca])
    host = Host(args.pair, owned, host_root, ca, proof)
    lab = boot_device(args, root, owned, args.out, hardware_keyboard=False)
    proof["emulator"] = lab.receipt
    try:
        install(lab, args.apk, PACKAGE)
        proof["apk_sha256"] = digest(args.apk)
        onboard(lab, host)
        for index in range(14):
            host.post_report(REPORT.format(index))
        stages = Stages(lab, proof)
        checks(lab, host, stages)
        stages.done()
        proof["passed"] = True
        lab.shell("stop owned foreground app", "am", "force-stop", PACKAGE)
        host.stop()
    finally:
        with contextlib.suppress(RuntimeError, subprocess.SubprocessError):
            proof["last_frame"] = lab.save("last-android", lab.screenshot()[0])
        with contextlib.suppress(RuntimeError, subprocess.SubprocessError):
            (args.out / "android.log").write_bytes(lab.command(
                "collect owned Android diagnostics", *lab.adb, "logcat", "-d", "-v", "threadtime", timeout=20))


def exercise(args, root, owned, proof):
    def checks(lab, host, stage):
        navigate_by(lab, GESTURAL)
        motion(lab, proof, stage, "dark" if args.night else "light")

    visit(args, root, owned, proof, checks)


def main():
    options = argparse.ArgumentParser(add_help=False)
    options.add_argument("--night", action="store_true", help="Check the dark theme instead of the light one")
    run(exercise, __doc__, options)


if __name__ == "__main__":
    main()
