#!/usr/bin/env python3
"""Exercise the offline NativeActivity on an explicitly selected, disposable emulator."""

import argparse
import csv
import io
import hashlib
import json
import os
import re
import shlex
import shutil
import signal
import subprocess
import sys
import time
from collections import defaultdict
from contextlib import contextmanager
from pathlib import Path

PACKAGE = "dev.bkpr.preview"
ACTIVITY_CLASS = "dev.bkpr.android.BkprActivity"
ACTIVITY = f"{PACKAGE}/{ACTIVITY_CLASS}"
ROTATION_SETTINGS = ("user_rotation", "accelerometer_rotation")
SESSIONS = ("Sessions", "devbox", "Workbench", "Manage sessions")
PANE = "Recorded pane offline"
GESTURAL = "com.android.internal.systemui.navbar.gestural"
IME_WITH_HARDWARE = "show_ime_with_hard_keyboard"
DRAFT = "873"
COMMAND_ERRORS = (OSError, RuntimeError, subprocess.SubprocessError)


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def words(text):
    return re.findall(r"[^\W_]+", text.casefold())


def bounds(rows):
    return (
        min(row[0] for row in rows), min(row[1] for row in rows),
        max(row[2] for row in rows), max(row[3] for row in rows),
    )


def center(box):
    left, top, right, bottom = box
    return (left + right) // 2, (top + bottom) // 2


class Text:
    def __init__(self, tsv, *, scale, origin):
        lines = defaultdict(list)
        for row in csv.DictReader(io.StringIO(tsv), delimiter="\t", quoting=csv.QUOTE_NONE):
            value = row["text"].strip()
            if not value:
                continue
            key = tuple(row[name] for name in ("page_num", "block_num", "par_num", "line_num"))
            x, y, width, height = (int(row[name]) for name in ("left", "top", "width", "height"))
            dx, dy = origin
            box = (dx + x // scale, dy + y // scale,
                   dx + (x + width) // scale, dy + (y + height) // scale)
            lines[key].append((value, box))
        self.lines = list(lines.values())

    def find(self, phrase):
        target = words(phrase)
        for line in self.lines:
            tokens = [(word, box) for text, box in line for word in words(text)]
            for i in range(len(tokens) - len(target) + 1):
                candidate = tokens[i:i + len(target)]
                if [word for word, _ in candidate] == target:
                    return bounds([box for _, box in candidate])
        return None

    def counter(self, number):
        candidates = [bounds([box for _, box in line]) for line in self.lines
                      if re.fullmatch(rf"{number}[^0-9]+7", " ".join(text for text, _ in line))]
        return max(candidates, key=lambda box: box[1], default=None)

    def summary(self):
        return "\n".join(" ".join(text for text, _ in line) for line in self.lines)


class Smoke:
    def __init__(self, out, serial, image, image_chops):
        self.out = out
        self.serial = serial
        self.image = image
        self.chops = image_chops
        self.adb_prefix = ("adb", "-s", serial)
        self.transport_id = None
        self.last = None
        self.last_text = ""
        self.rotation = {}
        self.navigation_overlay = None
        self.ime_with_hardware = None
        self.install_attempted = False
        self.report = {"serial": serial, "screens": {}, "cleanup_errors": []}

    def run(self, *args, timeout=15, data=None, binary=False):
        argv = tuple(map(str, args))
        with (self.out / "commands.log").open("a") as log:
            print(shlex.join(argv), file=log, flush=True)
            result = subprocess.run(argv, input=data, capture_output=True, timeout=timeout, check=False)
            log.write(result.stderr.decode(errors="replace"))
            if not binary:
                log.write(result.stdout.decode(errors="replace"))
            if result.returncode:
                raise RuntimeError(f"Command failed ({result.returncode}): {shlex.join(argv)}; see commands.log")
        return result.stdout if binary else result.stdout.decode(errors="replace")

    def adb(self, *args, **kwargs):
        return self.run(*self.adb_prefix, *args, **kwargs)

    def shell(self, *args, **kwargs):
        return self.adb("shell", *args, **kwargs)

    def verify_emulator(self, *, installed=False):
        address = os.environ.get("ANDROID_ADB_SERVER_ADDRESS", "")
        server = os.environ.get("ADB_SERVER_SOCKET", "")
        loopback = ("", "localhost", "127.0.0.1", "::1", "[::1]")
        require(address in loopback and (not server or re.fullmatch(
            r"(?:tcp:(?:(?:localhost|127\.0\.0\.1|\[::1\]):)?\d+|local(?:abstract|filesystem|reserved):.+)",
            server,
        )), "The emulator smoke requires a local ADB server")
        if installed:
            port = os.environ.get("ANDROID_ADB_SERVER_PORT", "")
            owner = os.environ.get("ANDROID_USER_HOME", "")
            require(port.isascii() and port.isdecimal() and 1024 <= int(port) <= 65535
                    and int(port) != 5037 and not server and not os.environ.get("ADBHOST")
                    and owner and Path(owner).resolve() == Path.home().resolve(),
                    "Installed smoke requires the launcher's private ADB port and emulator HOME")
        # `emulator-N` alone is not device identity. Require the local emulator
        # console and pin subsequent requests to this ADB transport instance.
        devices = self.run("adb", "devices", "-l").splitlines()
        matches = [line.split() for line in devices if line.split()[:1] == [self.serial]]
        require(len(matches) == 1 and matches[0][1:2] == ["device"], "Selected emulator is not online")
        if installed:
            require(len([line for line in devices[1:] if line.strip()]) == 1,
                    "Private ADB must contain only the selected smoke emulator")
        transport = next((field.partition(":")[2] for field in matches[0]
                          if field.startswith("transport_id:")), "")
        require(transport.isdecimal(), "ADB did not expose a transport ID")
        avd = self.adb("emu", "avd", "name").splitlines()
        require(len(avd) == 2 and avd[0].strip() and avd[1] == "OK", "No local emulator console")
        if installed:
            require(avd[0] == "bkpr-local", "Installed smoke requires the private bkpr-local AVD")
        self.adb_prefix = ("adb", "-t", transport)
        require(self.adb("get-serialno").strip() == self.serial, "ADB serial changed during selection")
        qemu = self.shell("getprop", "ro.kernel.qemu").strip()
        if qemu != "1":
            qemu = self.shell("getprop", "ro.boot.qemu").strip()
        require(qemu == "1", "Selected transport is not an Android emulator")
        require(self.shell("getprop", "sys.boot_completed").strip() == "1", "Emulator has not finished booting")
        require(self.shell("am", "get-current-user").strip() == "0", "Smoke requires emulator user 0")
        self.transport_id = transport
        self.report.update(avd=avd[0], transport_id=transport,
                           android=self.shell("getprop", "ro.build.version.release").strip(),
                           sdk=self.shell("getprop", "ro.build.version.sdk").strip())

    def check_apk(self, apk):
        sdk = os.environ.get("ANDROID_HOME") or os.environ.get("ANDROID_SDK_ROOT")
        aapt2 = shutil.which("aapt2")
        if not aapt2 and sdk:
            aapt2 = Path(sdk) / "build-tools" / "35.0.0" / "aapt2"
        require(aapt2 and os.access(aapt2, os.X_OK), "Provide aapt2 on PATH or SDK build-tools 35.0.0")
        manifest = self.run(aapt2, "dump", "permissions", apk)
        (self.out / "apk-permissions.txt").write_text(manifest)
        require(manifest.startswith("package:") and not re.search(r"(?m)^\s*uses-permission", manifest),
                "Preview APK must not request Android permissions; see apk-permissions.txt")
        badging = self.run(aapt2, "dump", "badging", apk)
        require(badging.startswith(f"package: name='{PACKAGE}' "), f"APK is not {PACKAGE}")
        require(f"launchable-activity: name='{ACTIVITY_CLASS}'" in badging,
                "APK does not launch NativeActivity")

    def installed(self):
        packages = self.shell("pm", "list", "packages", PACKAGE).splitlines()
        return f"package:{PACKAGE}" in packages

    def launch(self):
        receipt = self.shell("am", "start", "-W", "--activity-reorder-to-front",
                             "-a", "android.intent.action.MAIN", "-c", "android.intent.category.LAUNCHER",
                             "-n", ACTIVITY, timeout=30)
        require("Status: ok" in receipt, "Android did not start or resume NativeActivity")

    def settings(self, action, key, *args):
        return self.shell("settings", "--user", "current", action, "system", key, *args).strip()

    def secure(self, action, key, *args):
        return self.shell("settings", "--user", "current", action, "secure", key, *args).strip()

    def keyboard_visible(self):
        match = re.search(r"(?m)^\s*mInputShown=(true|false)$", self.shell("dumpsys", "input_method"))
        require(match, "Android input method did not report visibility")
        return match[1] == "true"

    def focused_component(self):
        displays = self.shell("dumpsys", "window", "displays")
        focus = re.search(r"(?m)^\s*mCurrentFocus=Window\{\S+ u\d+ (\S+)\}", displays)
        return focus[1] if focus else None

    def focused(self):
        component = self.focused_component()
        return None if component is None else component == ACTIVITY

    def screenshot(self):
        self.last = self.adb("exec-out", "screencap", "-p", binary=True)
        with self.image.open(io.BytesIO(self.last)) as image:
            return image.convert("RGB")

    def ocr(self, image, *, origin=(0, 0), scale=1, digits=False, psm=11):
        gray = image.convert("L")
        if sum(gray.histogram()[:128]) > gray.width * gray.height / 2:
            gray = self.chops.invert(gray)
        if scale > 1:
            gray = gray.resize((gray.width * scale, gray.height * scale), self.image.Resampling.BICUBIC)
        data = io.BytesIO()
        gray.save(data, format="PNG")
        options = ("-c", "tessedit_char_whitelist=0123456789/") if digits else ()
        tsv = self.run("tesseract", "stdin", "stdout", "-l", "eng", "--psm", str(psm),
                       *options, "tsv", data=data.getvalue())
        return Text(tsv, scale=scale, origin=origin)

    def ocr_editor_rows(self, shot, caption, *, scale):
        # The fixture grid scales with width; the caption tracks the status inset.
        cell_width = shot.width / 36
        cell_height = cell_width * 2
        grid_top = center(caption)[1] + round(26 * self.density)
        # Segment the filename and mode separately so each dark band is
        # inverted on its own rather than skipped by whole-screen OCR.
        for row, left_col, right_col in ((0, 3, 17), (11, 0, 8)):
            left = round(left_col * cell_width)
            right = round(right_col * cell_width)
            top = round(grid_top + (row + 0.08) * cell_height)
            bottom = round(grid_top + (row + 0.92) * cell_height)
            if bottom <= shot.height:
                band = shot.crop((left, top, right, bottom))
                yield from self.ocr(band, origin=(left, top), scale=scale, psm=7).lines

    def replay_toolbar(self, shot, caption):
        width = min(round(226 * self.density), round(shot.width * 0.53))
        return shot.width - round(14 * self.density) - width // 2, center(caption)[1], width

    def recognize_screen(self, shot, *, frame=None):
        scale = 2 if shot.width < 700 else 1
        text = self.ocr(shot, scale=scale)
        toolbar = counter = None
        if frame is not None:
            editor = frame >= 4
            caption = text.find(PANE)
            if not caption or editor:
                # The caption is in the left half of the fixed replay header.
                left, top = round(12 * self.density), round(72 * self.density)
                band = shot.crop((left, top, shot.width // 2, min(shot.height, round(132 * self.density))))
                heading = self.ocr(band, origin=(left, top), scale=scale, psm=7)
                text.lines.extend(heading.lines)
                caption = heading.find(PANE) or caption
            if caption:
                # The replay actions share the caption's row, above the grid.
                x, y, toolbar_width = self.replay_toolbar(shot, caption)
                half = round(23 * self.density)
                left, top = x - toolbar_width // 5, max(0, y - half)
                strip = shot.crop((left, top, x + toolbar_width // 5, y + half))
                toolbar = self.ocr(strip, origin=(left, top), scale=2, digits=True)
                counter = toolbar.counter(frame)
                if counter is None:
                    whole = text.counter(frame)
                    if whole and center(whole)[0] > shot.width // 2 and abs(center(whole)[1] - y) < half:
                        counter = whole
                if counter and editor:
                    text.lines.extend(self.ocr_editor_rows(shot, caption, scale=scale))
        self.last_text = text.summary()
        if toolbar is not None:
            self.last_text += "\n[replay toolbar]\n" + toolbar.summary()
        return text, counter

    def wait_screen(self, label, *visible, absent=(), frame=None, portrait=True,
                    foreground=True, scroll=None, keyboard=None, where=None):
        deadline = time.monotonic() + 40
        while time.monotonic() < deadline:
            if self.focused() is foreground:
                shot = self.screenshot()
                if (shot.height > shot.width) == portrait:
                    text, counter = self.recognize_screen(shot, frame=frame)
                    if (all(text.find(phrase) for phrase in visible)
                            and not any(text.find(phrase) for phrase in absent)
                            and (frame is None or counter is not None)
                            and (where is None or where(shot, text))
                            and (keyboard is None or self.keyboard_visible() is keyboard)):
                        (self.out / f"{label}.png").write_bytes(self.last)
                        (self.out / f"{label}.txt").write_text(self.last_text + "\n")
                        self.report["screens"][label] = {"size": shot.size, "counter": frame}
                        print(f"Observed {label} ({shot.width}x{shot.height})", flush=True)
                        return shot, text, counter
                    if scroll:
                        high, low = shot.height // 4, shot.height * 3 // 4
                        start, end = (low, high) if scroll == "down" else (high, low)
                        self.shell("input", "swipe", shot.width // 2, start, shot.width // 2, end, 180)
            time.sleep(min(0.25, max(0, deadline - time.monotonic())))
        raise RuntimeError(f"Timed out observing {label}: need {visible}, absent {absent}, "
                           f"counter {frame}; last OCR: {self.last_text!r}")

    def tap(self, x, y):
        # A nonzero contact holds through Slint's input batch on the emulator.
        self.shell("input", "touchscreen", "swipe", x, y, x, y, 120)

    def tap_text(self, screen, phrase):
        box = screen[1].find(phrase)
        require(box is not None, f"No touch target for {phrase}")
        self.tap(*center(box))

    def replay(self, screen, direction):
        shot, _, counter = screen
        x, y = center(counter)
        stride = min(round(226 * self.density), round(shot.width * 0.53)) // 3
        self.tap(x + direction * stride, y)

    def kitty_delta(self, label, first, second):
        left, header, counter = first
        right = second[0]
        require(left.size == right.size, "Cannot compare replay frames of different dimensions")
        grid_top = center(header.find(PANE))[1] + round(26 * self.density)
        area = (0, grid_top, left.width, left.height)
        diff = self.chops.difference(left.crop(area), right.crop(area))
        red, green, blue = diff.split()
        peak = self.chops.lighter(self.chops.lighter(red, green), blue)
        mask = peak.point([0] * 16 + [255] * 240)
        mask.save(self.out / f"kitty-{label}.png")
        box, count = mask.getbbox(), mask.histogram()[255]
        self.report.setdefault("kitty_diff", {})[label] = {"box": box, "pixels": count}
        return box, count

    def exercise(self, apk, *, installed=False, predictive=False):
        require(shutil.which("tesseract"), "Install Tesseract OCR with the English language data")
        if not installed:
            self.check_apk(apk)
        self.verify_emulator(installed=installed)
        density = re.findall(r"(?:Physical|Override) density: (\d+)", self.shell("wm", "density"))
        require(density and int(density[-1]) > 0, "Cannot determine emulator display density")
        self.density = int(density[-1]) / 160
        if installed:
            self.verify_installed_apk(apk)
            self.exercise_predictive_back(keep_navigation=True)
            return
        require(not self.installed(), f"Refusing to overwrite an existing {PACKAGE} install")
        self.rotation = {key: self.settings("get", key) for key in ROTATION_SETTINGS}
        require(self.rotation["user_rotation"] in ("null", "0", "1", "2", "3")
                and self.rotation["accelerometer_rotation"] in ("null", "0", "1"),
                "Unexpected system rotation settings")
        self.install_attempted = True
        require("Success" in self.adb("install", apk, timeout=90), "Clean APK install failed")
        self.shell("wm", "user-rotation", "lock", 0)
        self.launch()
        self.wait_screen("01-sessions", *SESSIONS)
        self.wait_screen("01-footer", "No daemon connected", "Manage sessions", scroll="down")
        sessions = self.wait_screen("01-restored", *SESSIONS, scroll="up")
        pid = self.shell("pidof", PACKAGE).strip()
        require(pid.isdecimal(), "NativeActivity does not have a single running app process")
        self.report["pid"] = int(pid)
        self.tap_text(sessions, "Workbench")
        workspace = self.wait_screen("02-workbench", "Workbench", "Open chat", "bkpr",
                                     absent=("Sessions",))
        self.tap_text(workspace, "bkpr")
        panes = self.wait_screen("03-workspace-expanded", "Workbench", "Mobile design", "Native review")
        self.tap_text(panes, "Mobile design")
        steps = (
            ("initial", ("Kitty graphics", "Cargo.toml")),
            ("sparse", ("cargo run", "Kitty graphics")),
            ("scroll", ("Compiling", "scene-demo")),
            ("editor", ("src/main.rs", "NORMAL")),
            ("move", ("src/main.rs", "NORMAL")),
            ("replace", ("src/main.rs", "NORMAL")),
            ("remove", ("src/main.rs", "NORMAL")),
        )
        frames = []
        for number, (label, markers) in enumerate(steps, 1):
            if frames:
                self.replay(frames[-1], 1)
            frames.append(self.wait_screen(f"04-replay-{number}-{label}", PANE, "Mobile design", *markers,
                                           absent=("Type into pane", "Enable input", "Disable input"), frame=number))

        # Replay frames 4–7 have identical editor text and cursor. The final
        # frame gives a screenshot-only baseline for the changed image area.
        removed = frames[6]
        before, original_pixels = self.kitty_delta("original-placement", frames[3], removed)
        moved, moved_pixels = self.kitty_delta("moved-placement", frames[4], removed)
        replaced, _ = self.kitty_delta("replacement-placement", frames[5], removed)
        width = removed[0].width
        require(min(original_pixels, moved_pixels) > width * width * 0.003,
                "Kitty image footprint is too small")
        require(before and before[0] > width * 0.50 and before[2] < width * 0.80,
                "Original Kitty image did not leave the expected right-hand footprint")
        require(moved and moved[0] > width * 0.16 and moved[2] < width * 0.44 and moved[3] < before[1],
                "Kitty move did not uncover the old placement and paint above/left")
        require(replaced and all(abs(a - b) < width * 0.035 for a, b in zip(moved, replaced)),
                "Replacement Kitty generation did not retain the moved placement")
        _, changed = self.kitty_delta("replacement-colors", frames[4], frames[5])
        require(changed > (moved[2] - moved[0]) * (moved[3] - moved[1]) / 3,
                "Replacement Kitty generation did not repaint the image")
        self.replay(removed, -1)
        previous = self.wait_screen("05-replay-previous", PANE, "NORMAL", frame=6)
        require(not self.kitty_delta("previous-restored", previous, frames[5])[1],
                "Previous did not restore the replacement frame")
        self.replay(previous, 0)
        restart = self.wait_screen("06-replay-restart", PANE, "Kitty graphics", frame=1)
        require(not self.kitty_delta("restart-restored", restart, frames[0])[1],
                "Restart did not restore the initial frame")
        self.replay(restart, 1)
        self.wait_screen("07-before-rotation", PANE, "cargo run", frame=2)
        self.shell("wm", "user-rotation", "lock", 1)
        self.wait_screen("08-landscape", PANE, frame=2, portrait=False)
        self.shell("wm", "user-rotation", "lock", 0)
        self.wait_screen("09-portrait", PANE, "cargo run", frame=2)
        self.shell("input", "keyevent", "KEYCODE_HOME")
        self.wait_screen("10-background", absent=(PANE,), foreground=False)
        self.launch()
        self.wait_screen("11-resumed", PANE, "cargo run", frame=2)
        require(self.shell("pidof", PACKAGE).strip() == pid, "App process was replaced during rotate or resume")
        self.shell("input", "keyevent", "KEYCODE_BACK")
        self.wait_screen("12-system-back-to-workbench", "Workbench", "Open chat", absent=(PANE,))
        self.shell("input", "keyevent", "KEYCODE_BACK")
        self.wait_screen("13-system-back-to-sessions", *SESSIONS, absent=("Open chat",))
        if predictive:
            self.exercise_predictive_back()

    def verify_installed_apk(self, apk):
        match = re.fullmatch(r"package:(/data/app/[a-zA-Z0-9/._~=+-]+/base\.apk)",
                             self.shell("pm", "path", PACKAGE).strip())
        require(match, "Expected one installed preview APK")
        with apk.open("rb") as file:
            expected = hashlib.file_digest(file, "sha256").hexdigest()
        installed = self.shell("sha256sum", match[1], timeout=30).split()
        require(installed and installed[0] == expected, "Installed preview does not match the candidate APK")
        self.report["apk_sha256"] = expected

    def active_navigation_overlay(self):
        rows = self.shell("cmd", "overlay", "list", "--user", 0, "android")
        prefix = "com.android.internal.systemui.navbar."
        require(f"[ ] {GESTURAL}" in rows or f"[x] {GESTURAL}" in rows,
                "The Android gesture navigation overlay is unavailable")
        enabled = re.findall(rf"(?m)^\[x\] ({re.escape(prefix)}\S+)$", rows)
        require(len(enabled) <= 1, f"Unexpected navigation overlays: {enabled}")
        return enabled[0] if enabled else ""

    def set_navigation_overlay(self, overlay):
        if overlay:
            self.shell("cmd", "overlay", "enable-exclusive", "--user", 0, "--category", overlay)
        else:
            self.shell("cmd", "overlay", "disable", "--user", 0, GESTURAL)
        require(self.active_navigation_overlay() == overlay, "Navigation overlay did not take effect")

    def enable_gesture_navigation(self, *, keep_navigation):
        previous = self.active_navigation_overlay()
        if previous != GESTURAL:
            if not keep_navigation:
                self.navigation_overlay = previous
            self.set_navigation_overlay(GESTURAL)
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            if self.secure("get", "navigation_mode") == "2":
                return
            time.sleep(0.2)
        raise RuntimeError("SystemUI did not switch to gesture navigation")

    @contextmanager
    def edge_drag(self, screen, *, commit=False):
        require(self.focused() is True, "Refusing to drag outside the focused preview")
        y = screen.height // 3
        x = 1
        command = "input touchscreen motionevent"

        def trajectory(fraction, steps):
            nonlocal x
            start, x = x, round(screen.width * fraction)
            return " && sleep 0.02 && ".join(
                f"{command} MOVE {round(start + (x - start) * step / steps)} {y}"
                for step in range(1, steps + 1)
            )

        def move(fraction):
            self.shell(trajectory(fraction, 8))

        terminal = "CANCEL"
        try:
            # Move past touch slop before SystemUI's edge long-press timeout.
            self.shell(f"{command} DOWN {x} {y} && {trajectory(0.13, 3)}")
            yield move
            if commit:
                terminal = "UP"
        finally:
            self.shell(command, terminal, x, y)

    def exercise_predictive_back(self, *, keep_navigation=False):
        require(self.report["sdk"] == "35", "Predictive smoke requires the API 35 fixture")
        self.wait_screen("back-00-admitted", *SESSIONS)
        self.enable_gesture_navigation(keep_navigation=keep_navigation)
        # A navigation pill or secure setting alone does not mean the AOSP
        # image attached its edge recognizer.
        dispatch = self.shell("dumpsys", "input")
        monitors = dispatch.partition("Gesture Monitors (implemented as spy windows):")[2]
        require(re.search(r"(?m)^\s+\d+: name='\[Gesture Monitor\] edge-swipe'.*\bdisplayId=0$", monitors),
                "The guest entered gesture mode but did not attach the AOSP edge-swipe monitor")
        configuration = self.shell("am", "get-config")
        configuration = re.search(r"(?m)^config: ([^\n]+)$", configuration)
        if configuration and {"keysexposed", "qwerty"} <= set(configuration[1].split("-")):
            self.ime_with_hardware = self.secure("get", IME_WITH_HARDWARE)
            require(self.ime_with_hardware in ("null", "0", "1"), "Unexpected IME hardware preference")
            self.secure("put", IME_WITH_HARDWARE, 1)

        self.report["predictive_back"] = {"navigation_mode": 2}
        sessions = self.exercise_system_root_back()
        self.tap_text(sessions, "Workbench")
        workspace = self.wait_screen("back-02-workbench", "Workbench", "Open chat", "bkpr")
        self.tap_text(workspace, "bkpr")
        expanded = self.wait_screen("back-03-expanded", "Workbench", "Mobile design", "Native review")
        self.tap_text(expanded, "Mobile design")
        pane, pane_text, _ = self.wait_screen("back-04-pane-opened", PANE)
        x, y, _ = self.replay_toolbar(pane, pane_text.find(PANE))
        self.tap(x, y)
        first = self.wait_screen("back-04-pane", PANE, "Kitty graphics", frame=1)
        self.replay(first, 1)
        before = self.wait_screen("back-05-before-drag", PANE, "cargo run", frame=2)
        before_shot, before_text, _ = before

        def marker(text):
            return center(text.find(PANE))

        def receded(previous):
            x, y = marker(previous)
            return lambda _, text: (
                marker(text)[0] > x + before_shot.width * 0.005
                and marker(text)[1] > y + before_shot.height * 0.005
            )

        start = marker(before_text)
        with self.edge_drag(before_shot) as move:
            move(0.32)
            _, near, _ = self.wait_screen("back-06-held-near", PANE, where=receded(before_text))
            move(0.66)
            _, far, _ = self.wait_screen("back-07-held-far", PANE, where=receded(near))
        cancelled = self.wait_screen("back-08-cancelled", PANE, "cargo run",
                                     absent=("Open chat",), frame=2,
                                     where=lambda _, text: all(
                                         abs(a - b) <= 1 for a, b in zip(marker(text), start, strict=True)))
        require(not self.kitty_delta("back-cancelled", before, cancelled)[1],
                "Cancel changed the recorded pane content")
        self.report["predictive_back"]["pane_marker_xy"] = [start, marker(near), marker(far)]

        with self.edge_drag(cancelled[0], commit=True) as move:
            move(0.66)
        parent = self.wait_screen("back-09-committed", "Workbench", "Open chat", "Native review", absent=(PANE,))
        self.tap_text(parent, "Open chat")
        chat = self.wait_screen("back-10-chat", "project scan",
                                where=lambda _, text: text.find("Message desk") or text.find(DRAFT))
        self.tap_text(chat, DRAFT if chat[1].find(DRAFT) else "Message desk")
        _, editor, _ = self.wait_screen("back-11-ime-shown", "project scan", keyboard=True,
                                        where=lambda _, text: text.find("Message desk") or text.find(DRAFT))
        if not editor.find(DRAFT):
            # Digits keep the proof independent of the IME's composing dictionary.
            strokes = (f"input keyevent KEYCODE_{digit}" for digit in DRAFT)
            self.shell(" && sleep 0.045 && ".join(strokes))
        draft = self.wait_screen("back-12-ime-draft", DRAFT, "project scan", keyboard=True)
        with self.edge_drag(draft[0]) as move:
            move(0.66)
        self.wait_screen("back-13-ime-cancelled", DRAFT, "project scan", keyboard=True)
        with self.edge_drag(draft[0], commit=True) as move:
            move(0.66)
        hidden = self.wait_screen("back-14-ime-dismissed", DRAFT, "project scan", keyboard=False,
                                  absent=("Open chat",))
        with self.edge_drag(hidden[0], commit=True) as move:
            move(0.66)
        parent = self.wait_screen("back-15-chat-parent", "Workbench", "Open chat", "Native review",
                                  absent=(DRAFT, "Message desk"))
        with self.edge_drag(parent[0], commit=True) as move:
            move(0.66)
        self.wait_screen("back-16-app-root", *SESSIONS, absent=("Open chat",))

    def exercise_system_root_back(self):
        root = self.wait_screen("back-01-root", *SESSIONS, absent=("Open chat",))
        launcher = self.shell("cmd", "package", "resolve-activity", "--brief", "-a", "android.intent.action.MAIN",
                              "-c", "android.intent.category.HOME").splitlines()
        home = launcher[-1].strip() if launcher else ""
        require(re.fullmatch(r"[\w.]+/[\w.]+", home) and home != ACTIVITY, "Could not resolve the Android launcher")
        with self.edge_drag(root[0], commit=True) as move:
            move(0.66)
            held = self.screenshot()
            require(held.size == root[0].size and self.focused() is True, "Root drag changed focus before release")
            (self.out / "back-01-root-held.png").write_bytes(self.last)
            # Ignore the system arrow and bars; the launcher animation moves the app itself.
            area = (held.width // 5, held.height // 5, held.width * 4 // 5, held.height * 4 // 5)
            delta = self.chops.difference(root[0].crop(area), held.crop(area))
            changed = sum(delta.convert("L").histogram()[16:])
            require(changed > held.width * held.height * 0.005, "No system root animation during the held drag")
        home_package = home.partition("/")[0]
        self.wait_screen("back-01-system-home", absent=("Manage sessions",), foreground=False,
                         where=lambda _, __: (self.focused_component() or "").startswith(home_package + "/"))
        self.report["predictive_back"]["home"] = home
        self.report["predictive_back"]["root_animation_pixels"] = changed
        self.launch()
        return self.wait_screen("back-01-returned", *SESSIONS)

    def diagnostics(self):
        if self.last is not None:
            (self.out / "last-screen.png").write_bytes(self.last)
            (self.out / "last-ocr.txt").write_text(self.last_text)
        if self.transport_id is None:
            return
        for name, args in (
            ("failure-window.txt", ("shell", "dumpsys", "window", "windows")),
            ("failure-activities.txt", ("shell", "dumpsys", "activity", "activities")),
            ("failure-exit.txt", ("shell", "dumpsys", "activity", "exit-info", PACKAGE)),
            ("failure-crash.txt", ("logcat", "-d", "-b", "crash")),
            ("failure-native.txt", ("logcat", "-d", "-b", "all", "-s", "RustStdoutStderr:V",
                                    "rust:V", "NativeActivity:V", "AndroidRuntime:E",
                                    "DEBUG:E", "libc:F", "linker:E", "ActivityTaskManager:I")),
            ("failure-logcat.txt", ("logcat", "-d", "-b", "main", "-b", "system", "-b", "crash", "-t", "1000")),
        ):
            try:
                (self.out / name).write_text(self.adb(*args))
            except COMMAND_ERRORS as error:
                (self.out / name).write_text(str(error) + "\n")
        try:
            (self.out / "failure-screen.png").write_bytes(self.adb("exec-out", "screencap", "-p", binary=True))
        except COMMAND_ERRORS as error:
            (self.out / "failure-screen-error.txt").write_text(str(error) + "\n")

    def cleanup(self):
        errors = self.report["cleanup_errors"]
        if self.ime_with_hardware is not None:
            try:
                value = self.ime_with_hardware
                if value == "null":
                    self.secure("delete", IME_WITH_HARDWARE)
                else:
                    self.secure("put", IME_WITH_HARDWARE, value)
                require(self.secure("get", IME_WITH_HARDWARE) == value, "Could not restore IME preference")
            except COMMAND_ERRORS as error:
                errors.append(str(error))
        if self.navigation_overlay is not None:
            try:
                self.set_navigation_overlay(self.navigation_overlay)
            except COMMAND_ERRORS as error:
                errors.append(str(error))
        if not self.install_attempted:
            return
        try:
            if self.installed():
                require("Success" in self.adb("uninstall", PACKAGE), "Uninstall failed")
                require(not self.installed(), "Preview remains installed after cleanup")
        except COMMAND_ERRORS as error:
            errors.append(str(error))
        for key, value in self.rotation.items():
            try:
                if value == "null":
                    self.settings("delete", key)
                else:
                    self.settings("put", key, value)
                require(self.settings("get", key) == value, f"Could not restore {key}")
            except COMMAND_ERRORS as error:
                errors.append(str(error))


def terminate(signum, _frame):
    raise KeyboardInterrupt(f"Interrupted by signal {signum}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--serial", required=True, help="ADB serial of a caller-owned disposable emulator")
    parser.add_argument("--apk", required=True, type=Path)
    parser.add_argument("--out", required=True, type=Path, help="new directory for screenshots and diagnostics")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--predictive-back", action="store_true",
                      help="also exercise OS edge gestures on a gesture-capable API 35 AOSP emulator")
    mode.add_argument("--installed-predictive-back", action="store_true",
                      help="exercise the candidate already installed on an owned bkpr-local emulator at Sessions")
    args = parser.parse_args()
    if not re.fullmatch(r"emulator-[0-9]{4,5}", args.serial):
        parser.error("--serial must explicitly name a local emulator (emulator-N)")
    if not args.apk.is_file():
        parser.error("--apk must be an existing APK")
    try:
        from PIL import Image, ImageChops
    except ImportError:
        parser.error("Install Pillow for the Python interpreter running this smoke")
    try:
        args.out.mkdir(parents=True)
    except OSError as error:
        parser.error(str(error))
    smoke = Smoke(args.out, args.serial, Image, ImageChops)
    signal.signal(signal.SIGTERM, terminate)
    try:
        smoke.exercise(args.apk.resolve(), installed=args.installed_predictive_back,
                       predictive=args.predictive_back)
    except (Exception, KeyboardInterrupt) as error:
        smoke.report["failure"] = str(error)
        print(f"Android smoke failed: {error}", file=sys.stderr)
        smoke.diagnostics()
    finally:
        smoke.cleanup()
        passed = "failure" not in smoke.report and not smoke.report["cleanup_errors"]
        smoke.report["passed"] = passed
        (args.out / "report.json").write_text(json.dumps(smoke.report, indent=2) + "\n")
    print(f"Android smoke {'passed' if passed else 'failed'}; evidence: {args.out}", flush=True)
    return 0 if passed else 1


if __name__ == "__main__":
    sys.exit(main())
