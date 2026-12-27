"""Touch and inspect the foreground NativeActivity on the owned API 35 emulator."""

from __future__ import annotations

import base64
from contextlib import contextmanager
import io
import json
from pathlib import Path
import re
import shlex
import socket
import struct
import subprocess
import sys
import threading
import time
from typing import TYPE_CHECKING

from runtime import digest
from watch import anchored_scene, label_control, label_matches, ocr_rows

if TYPE_CHECKING:
    from PIL.Image import Image

PACKAGE = "dev.bkpr"
ACTIVITY_CLASS = "dev.bkpr.android.BkprActivity"
ACTIVITY = f"{PACKAGE}/{ACTIVITY_CLASS}"
SERIAL = "emulator-5556"
AVD = "bkpr-ci"
DEVICE_KEY_TYPE = b"ecdsa-sha2-nistp256"
# The emulator's keyboard hands the number of a QEMU key name to Android's kernel as if it were a Linux key code, so
# these are the names numbered 45 (KEY_X) and 14 (KEY_BACKSPACE). The kernel's own record shows which key arrived.
MACHINE_KEYS = {"KEY_X": "semicolon", "KEY_BACKSPACE": "6"}


def normalized_text(text: str) -> str:
    return " ".join(re.findall(r"[a-z0-9]+", text.casefold()))


@contextmanager
def machine_control(path: Path):
    """A function that runs one QMP command on the owned emulator and returns its result."""
    with socket.socket(socket.AF_UNIX) as connection:
        connection.settimeout(10)
        connection.connect(str(path))
        with connection.makefile("rw") as stream:
            if "QMP" not in json.loads(stream.readline()):
                raise RuntimeError("The emulator's machine socket gave no greeting")

            def run(command, **arguments):
                stream.write(json.dumps({"execute": command, "arguments": arguments}) + "\n")
                stream.flush()
                while True:
                    answer = json.loads(stream.readline())
                    if "error" in answer:
                        raise RuntimeError(f"The emulator refused {command}: {answer['error']}")
                    if "return" in answer:  # anything else is an event
                        return answer["return"]

            run("qmp_capabilities")
            yield run


def key_events(lines: list, key: str) -> list:
    """When `getevent -lt` saw `key` go DOWN, REPEAT or UP, in seconds."""
    found = (re.search(rf"\[\s*(\d+\.\d+)\].*\bEV_KEY\s+{key}\s+(DOWN|REPEAT|UP)\b", line) for line in lines)
    return [(float(match[1]), match[2]) for match in found if match]


def held_once(events: list, key: str, seconds: float) -> dict:
    """Require one press of `key`, held about `seconds` until its one release."""
    kinds = [kind for _, kind in events]
    if (kinds[:1], kinds[-1:], kinds.count("DOWN"), kinds.count("UP")) != (["DOWN"], ["UP"], 1, 1):
        raise RuntimeError(f"{key} was not one press and one release: {kinds}")
    held = events[-1][0] - events[0][0]
    if not seconds * 0.8 <= held <= seconds + 3:
        raise RuntimeError(f"{key} was held for {held:.2f} s, not {seconds}")
    return {"key": key, "presses": 1, "releases": 1, "held_s": round(held, 2), "kernel_repeats": kinds.count("REPEAT"),
            "events": events}


def select_emulator(command, server: tuple, serial: str, avd_name: str) -> tuple[tuple, dict]:
    devices = command("list transports", *server, "devices", "-l").decode().splitlines()[1:]
    entries = [line.split() for line in devices if line.strip()]
    if len(entries) != 1 or entries[0][:2] != [serial, "device"]:
        raise RuntimeError("ADB server must contain only the selected online emulator")
    transport = next((field.partition(":")[2] for field in entries[0] if field.startswith("transport_id:")), "")
    if not transport.isascii() or not transport.isdecimal():
        raise RuntimeError("Selected emulator did not have an ADB transport ID")
    adb = (*server, "-t", transport)
    if command("check transport serial", *adb, "get-serialno").strip() != serial.encode():
        raise RuntimeError("ADB serial changed during fixture selection")
    avd = command("read AVD identity", *server, "-s", serial, "emu", "avd", "name").decode().splitlines()
    if [line.strip() for line in avd] != [avd_name, "OK"]:
        raise RuntimeError("ADB transport is not the selected private AVD")

    def shell(*args: str) -> str:
        return command("check emulator readiness", *adb, "shell", "-T", *args).decode().strip()

    if shell("getprop", "ro.kernel.qemu") != "1" and shell("getprop", "ro.boot.qemu") != "1":
        raise RuntimeError("Selected transport is not an emulator")
    if shell("getprop", "sys.boot_completed") != "1" or shell("am", "get-current-user") != "0":
        raise RuntimeError("Fixture requires a booted emulator running as Android user 0")
    return adb, {"serial": serial, "avd": avd_name, "transport_id": int(transport),
                 "sdk": shell("getprop", "ro.build.version.sdk")}


def device_public_line(public: bytes) -> bytes:
    fields = public.split()
    if len(public) > 512 or len(public.splitlines()) != 1 or len(fields) != 2 or fields[0] != DEVICE_KEY_TYPE:
        raise RuntimeError("Device did not export one OpenSSH ECDSA P-256 public key line")
    try:
        blob = base64.b64decode(fields[1], validate=True)
    except ValueError as error:
        raise RuntimeError("Device public key did not contain valid base64") from error
    prefix = b"".join(struct.pack(">I", len(field)) + field for field in (DEVICE_KEY_TYPE, b"nistp256"))
    prefix += struct.pack(">I", 65)
    if (len(blob) != len(prefix) + 65 or not blob.startswith(prefix + b"\x04")
            or base64.b64encode(blob) != fields[1]):
        raise RuntimeError("Device public key did not encode an uncompressed SSH P-256 point")
    return b" ".join(fields)


def read_device_public_key(shell) -> bytes | None:
    script = """
        test ! -e files/identity && test ! -L files/identity && test ! -L files/device.pub || exit 1
        if test -f files/device.pub; then head -c 513 files/device.pub; fi
    """
    public = shell("verify no private file key and read exported device public key",
                   "run-as", PACKAGE, "sh", "-c", shlex.quote(script)).encode()
    return device_public_line(public) if public else None


def fixture_scripts() -> dict:
    """The digest of every script this run loaded from beside this one, so a receipt names the code behind it."""
    here = Path(__file__).resolve().parent
    files = {Path(module.__file__).resolve() for module in list(sys.modules.values()) if getattr(module, "__file__", None)}
    return {path.name: digest(path) for path in sorted(files) if path.parent == here}


class AndroidLab:
    def __init__(self, adb: Path, aapt2: Path, ocr: Path, port: int, env: dict[str, str],
                 output: Path, grid: dict[str, int], receipt: dict, *, serial: str, local: bool,
                 keyboard: str | None, terminal_only: bool, avd: str = AVD):
        try:
            from PIL import Image, ImageOps
        except ImportError as error:
            raise RuntimeError("Android screenshot verification requires Pillow") from error

        self.image = Image
        self.image_ops = ImageOps
        self.adb_server = (adb, "-H", "127.0.0.1", "-P", str(port))
        self.serial = serial
        self.avd = avd
        self.local = local
        self.aapt2 = aapt2
        self.expected_keyboard = keyboard
        self.terminal_only = terminal_only
        self.ocr = ocr
        self.env = env
        self.output = output
        self.grid = grid
        self.geometry = None
        self.receipt = receipt

    def command(self, label: str, *argv, data: bytes | None = None, timeout: float = 10) -> bytes:
        result = subprocess.run(argv, env=self.env, input=data,
                                stdin=subprocess.DEVNULL if data is None else None,
                                capture_output=True, timeout=timeout)
        if result.returncode:
            # Keep raw output private even if a credential transfer fails partway through.
            raise RuntimeError(f"Android {label} failed (exit {result.returncode})")
        return result.stdout

    def shell(self, label: str, *args, **kwargs) -> str:
        return self.command(label, *self.adb, "shell", "-T", *map(str, args), **kwargs).decode().strip()

    def verify_emulator(self) -> None:
        self.adb, identity = select_emulator(self.command, self.adb_server, self.serial, self.avd)
        if self.local:
            packages = self.shell("check pristine local AVD", "pm", "list", "packages", "-u", "--user", 0)
            if identity["sdk"] != "35" or any(pkg in packages.splitlines() for pkg in (
                    "package:dev.bkpr.preview", f"package:{PACKAGE}",
            )):
                raise RuntimeError("Local fixture requires a pristine API 35 bkpr-ci AVD")
        configuration = self.shell("read Android keyboard configuration", "am", "get-config")
        match = re.search(r"(?m)^config: ([^\n]+)$", configuration)
        if match is None:
            raise RuntimeError("Android did not report its resource configuration")
        qualifiers = match[1].split("-")
        if "keysexposed" in qualifiers and "qwerty" in qualifiers:
            self.hardware_keyboard = True
        elif "nokeys" in qualifiers or "keyshidden" in qualifiers or "keyssoft" in qualifiers:
            self.hardware_keyboard = False
        else:
            raise RuntimeError(f"Unexpected Android keyboard configuration: {match[1]}")
        mode = "hardware" if self.hardware_keyboard else "software"
        if self.expected_keyboard is not None and mode != self.expected_keyboard:
            raise RuntimeError(f"Expected {self.expected_keyboard} keyboard; Android reports {match[1]}")
        self.receipt.update(keyboard=mode, android_configuration=match[1])
        self.receipt.update(identity)

    def check_apk(self, apk: Path) -> None:
        permissions = self.command("inspect APK permissions", self.aapt2, "dump", "permissions", apk).decode()
        expected = ["android.permission.INTERNET", "android.permission.POST_NOTIFICATIONS", "android.permission.WAKE_LOCK"]
        requested = sorted(line.strip() for line in permissions.splitlines() if line.strip().startswith("uses-permission"))
        badging = self.command("inspect APK identity", self.aapt2, "dump", "badging", apk).decode().splitlines()
        if (requested != [f"uses-permission: name='{name}'" for name in expected]
                or not badging or not badging[0].startswith(f"package: name='{PACKAGE}' ")
                or "application-debuggable" not in badging
                or not any(line.startswith(f"launchable-activity: name='{ACTIVITY_CLASS}'")
                           for line in badging)):
            raise RuntimeError("APK must be the debuggable foreground NativeActivity with the exact push permission set")
        self.receipt["apk"] = {"package": PACKAGE, "sha256": digest(apk), "permissions": expected}

    def installed(self) -> bool:
        packages = self.shell("check package presence", "pm", "list", "packages", "-u", "--user", 0, PACKAGE)
        return f"package:{PACKAGE}" in packages.splitlines()

    def device_key(self) -> bytes | None:
        return read_device_public_key(self.shell)

    @contextmanager
    def installed_fixture(self, apk: Path):
        self.verify_emulator()
        self.check_apk(apk)
        if self.installed():
            raise RuntimeError("Refusing to overwrite an existing foreground package")
        failure = None
        try:
            report = self.command("install foreground APK", *self.adb, "install", apk, timeout=60)
            if b"Success" not in report.splitlines() or not self.installed():
                raise RuntimeError("Foreground package was not installed")
            yield
        except BaseException as error:
            failure = error
            try:
                self.receipt["failure_screen"] = self.save("last-android", self.screenshot()[0])
            except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as capture_error:
                self.receipt["failure_capture_error"] = str(capture_error)
            raise
        finally:
            try:
                if self.installed():
                    result = self.command("uninstall owned package", *self.adb, "uninstall", PACKAGE, timeout=30)
                    if b"Success" not in result.splitlines() or self.installed():
                        raise RuntimeError("Foreground package and staged private data were not removed")
                self.receipt["device_cleanup"] = {"package_absent": True}
            except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as cleanup_error:
                self.receipt["device_cleanup"] = {"error": str(cleanup_error)}
                if failure is None:
                    raise

    def launch(self) -> None:
        output = self.shell("launch foreground activity", "am", "start", "-W", "-a", "android.intent.action.MAIN",
                            "-c", "android.intent.category.LAUNCHER", "-n", ACTIVITY, timeout=30)
        if "Status: ok" not in output:
            raise RuntimeError("Android did not start or resume the foreground activity")

    def restart(self) -> None:
        if self.focused_activity() != ACTIVITY:
            raise RuntimeError("Refusing to restart an unfocused foreground fixture")
        self.shell("stop the owned foreground process", "am", "force-stop", PACKAGE)
        self.launch()

    def focused_activity(self) -> str | None:
        output = self.shell("read current focus", "dumpsys", "window", "displays")
        match = re.search(r"(?m)^\s*mCurrentFocus=Window\{\S+ u0 (\S+)\}", output)
        return match[1] if match else None

    def top_resumed_activity(self) -> str | None:
        output = self.shell("read resumed activity", "dumpsys", "activity", "activities")
        # Android 10 names it only as `ResumedActivity:`, which later versions may print as well.
        for name in ("topResumedActivity=", r"ResumedActivity:\s*"):
            if match := re.search(rf"(?m)^\s*{name}ActivityRecord\{{\S+ u0 (\S+)", output):
                return match[1]
        return None

    def keyboard_visible(self) -> bool:
        output = self.shell("read keyboard visibility", "dumpsys", "input_method")
        # Android 10 prints this last on a line of other fields, later versions on its own line.
        shown = set(re.findall(r"(?m)(?:^|\s)mInputShown=(true|false)$", output))
        if len(shown) != 1:
            raise RuntimeError("The Android input method did not report keyboard visibility")
        return shown == {"true"}

    def settled_keyboard(self) -> bool:
        """Keyboard visibility once it held for a moment: an app may close it a few frames after a key."""
        shown, since = self.keyboard_visible(), time.monotonic()
        while time.monotonic() - since < 0.4:
            if shown != (shown := self.keyboard_visible()):
                since = time.monotonic()
        return shown

    def process(self) -> int:
        pids = self.shell("read foreground app PID", "pidof", PACKAGE).split()
        if len(pids) != 1 or not pids[0].isdecimal():
            raise RuntimeError("Foreground app did not have one live Android process")
        return int(pids[0])

    def tap(self, control: dict, *, hold_ms: int = 0) -> int:
        if self.focused_activity() != ACTIVITY:
            raise RuntimeError("Refusing to tap an unfocused foreground fixture")
        x, y = control["tap"]
        triggered = time.monotonic_ns()
        if hold_ms:
            self.shell(f"press {control['label']}", "input", "swipe", x, y, x, y, hold_ms)
        else:
            self.shell(f"tap {control['label']}", "input", "tap", x, y)
        return triggered

    def key(self, name: str, *, focus: str = ACTIVITY) -> None:
        """Send one key while the window `focus` has the focus: Bkpr's, or one that the caller had Bkpr open."""
        if self.focused_activity() != focus:
            raise RuntimeError(f"Refusing to send {name} outside the foreground fixture")
        self.shell(f"send {name}", "input", "keyevent", f"KEYCODE_{name}")

    def hold_hardware(self, key: str, seconds: float, record: Path) -> dict:
        """Press one key of the emulator's own keyboard, named as in `MACHINE_KEYS`, once, and release it `seconds` later.

        Returns the guest kernel's record of that key, whose raw lines are kept in `record`. It must hold exactly one
        press and one release that far apart, so every further character comes from Android repeating a held key.
        """
        if self.machine is None or not self.hardware_keyboard:
            raise RuntimeError("Holding a key requires a hardware fixture and its machine socket")
        if self.focused_activity() != ACTIVITY:
            raise RuntimeError("Refusing to hold a physical key outside the foreground fixture")
        # A terminal keeps getevent's lines from waiting in its buffer.
        lines = []
        with subprocess.Popen([*self.adb, "shell", "-tt", "getevent", "-lt"], env=self.env, stdin=subprocess.DEVNULL,
                              stdout=subprocess.PIPE, text=True, errors="replace") as recorder:
            reader = threading.Thread(target=lambda: lines.extend(iter(recorder.stdout.readline, "")), daemon=True)
            reader.start()

            def until(ready, message):
                deadline = time.monotonic() + 10
                while not ready():
                    if time.monotonic() > deadline or recorder.poll() is not None:
                        raise RuntimeError(message)
                    time.sleep(0.05)

            try:
                # It lists the devices it opened before it reports their events.
                until(lambda: any("name:" in line for line in list(lines)), "The kernel's key events can't be recorded")
                time.sleep(1)
                with machine_control(self.machine) as control:
                    def change(down):
                        control("input-send-event", events=[
                            {"type": "key", "data": {"down": down, "key": {"type": "qcode", "data": MACHINE_KEYS[key]}}}])

                    try:
                        change(True)
                        time.sleep(seconds)
                    finally:
                        change(False)
                until(lambda: any(kind == "UP" for _, kind in key_events(list(lines), key)),
                      f"The guest kernel saw no release of {key}")
                time.sleep(0.5)
            finally:
                recorder.kill()
                reader.join(5)
                record.write_text("".join(lines))
        return held_once(key_events(lines, key), key, seconds)

    def type_hardware(self, text: str) -> None:
        if not self.hardware_keyboard or not re.fullmatch(r"[a-z \n]+", text):
            raise RuntimeError("Physical keystrokes require a hardware fixture and supported input")
        # A single long console command can overrun qwerty2's kernel event queue.
        for char in text:
            if self.focused_activity() != ACTIVITY:
                raise RuntimeError("Refusing to send physical keystrokes outside the foreground fixture")
            response = self.command("send real emulator keyboard event", *self.adb_server, "-s", self.serial,
                                    "emu", "event", "text", rf"\x{ord(char):02x}").decode().splitlines()
            if response != ["OK"]:
                raise RuntimeError("Emulator did not accept the physical keystroke")

    def type_ime(self, frame: dict, text: str, scale: float, *, hold_ms: int = 0) -> None:
        ime = self.shell("identify the fixture keyboard", "settings", "get", "secure", "default_input_method")
        if ime != "com.android.inputmethod.latin/.LatinIME" or not self.keyboard_visible():
            raise RuntimeError(f"Expected the API 35 fixture Latin keyboard, got {ime!r}")
        if not re.fullmatch(r"[A-Za-z ]+", text):
            raise ValueError("The fixture only types letters and spaces")
        _, y, _, height = frame["control"]["text_bounds"]
        width = frame["size"][0]
        center = y + height / 2
        top_row = round(center + 111 * scale)
        q_x = round(width / 20)
        half = round(10 * scale)
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            _, screen, _ = self.screenshot()
            glyph = screen.crop((q_x - half, top_row - half, q_x + half, top_row + half)).convert("L")
            if sum(glyph.histogram()[:128]) > half:
                break
        else:
            raise TimeoutError("The real LatinIME keys did not settle beneath the composer")
        rows = (("qwertyuiop", 0.5, 111), ("asdfghjkl", 1, 174), ("zxcvbnm", 2, 236), (" ", 5, 298))
        for char in text.casefold():
            keys, offset, row_y = next(row for row in rows if char in row[0])
            self.tap({"label": f"soft keyboard {char!r}",
                      "tap": (round((keys.index(char) + offset) * width / 10),
                              round(center + row_y * scale))}, hold_ms=hold_ms)

    def swipe(self, label: str, start: tuple[int, int], end: tuple[int, int]) -> int:
        if self.focused_activity() != ACTIVITY:
            raise RuntimeError("Refusing to swipe an unfocused foreground fixture")
        triggered = time.monotonic_ns()
        self.shell(label, "input", "swipe", *start, *end, 600)
        return triggered

    def screenshot(self) -> tuple[bytes, Image, int]:
        png = self.command("capture screen", *self.adb, "exec-out", "screencap", "-p")
        sampled_at = time.monotonic_ns()
        with self.image.open(io.BytesIO(png)) as image:
            if image.format != "PNG":
                raise RuntimeError("Expected an actual PNG from Android screencap")
            return png, image.convert("RGB"), sampled_at

    def save(self, label: str, png: bytes) -> dict:
        path = self.output / f"{label}.png"
        path.write_bytes(png)
        return {"png": path.name, "sha256": digest(path)}

    def words(self, screen: Image, *, form=False) -> list:
        crop = screen.convert("L")
        if sum(crop.histogram()[:128]) > crop.width * crop.height // 2:
            crop = self.image_ops.invert(crop)
        image = io.BytesIO()
        crop.save(image, format="PNG")
        return ocr_rows(self.command("read screen text", self.ocr, "stdin", "stdout", "-l", "eng",
                                     "--psm", "6" if form else "11", "tsv", data=image.getvalue()))

    def button(self, screen: Image, label: str, *, row: bool, bottom: bool | None, beside=None) -> dict | None:
        left = 0 if row else screen.width // 2
        if bottom is None:
            bottom = not row
        top = screen.height * 3 // 4 if bottom else 0
        words = self.words(screen.crop((left, top, screen.width, screen.height)), form=beside is not None)
        return label_control(words, label, left, top, beside=beside)

    def ime_composer(self, screen: Image, label: str) -> dict | None:
        output = self.shell("read keyboard inset", "dumpsys", "window", "displays")
        ime = re.search(r"InsetsSource id=\S+ type=ime frame=\[0,(\d+)\]\[\d+,\d+\][^\n]* visible=true\b", output)
        if ime is None or int(ime[1]) == 0:
            return None
        scale = self.display_scale()
        # Skip the insertion cursor when it can obscure the start of the placeholder.
        left = round((64 if label == "into pane" else 20) * scale)
        top, bottom = int(ime[1]) - round(60 * scale), int(ime[1]) - round(22 * scale)
        words = self.words(screen.crop((left, top, screen.width * 4 // 5, bottom)), form=True)
        return label_control(words, label, left, top)

    def display_scale(self) -> float:
        density = self.shell("read fixture display density", "wm", "density")
        values = re.findall(r"(?m)^(?:Physical|Override) density: (\d+)$", density)
        if not values:
            raise RuntimeError("Android did not report a display density")
        return int(values[-1]) / 160

    def tap_chat_jump(self, composer: dict, scale: float) -> dict:
        _, top, _, height = composer["text_bounds"]
        x = round(composer["size"][0] - 34 * scale)
        y = round(top + height / 2 - 58 * scale)
        half = round(10 * scale)
        crop = (x - half, y - half, x + half, y + half)
        with self.image.open(self.output / composer["png"]) as screenshot:
            glyph = screenshot.crop(crop).convert("L")
        background = glyph.getpixel((0, 0))
        ink = glyph.point(lambda sample: 255 if abs(sample - background) >= 70 else 0)
        bounds = ink.getbbox()
        if bounds is None or min(bounds[2] - bounds[0], bounds[3] - bounds[1]) < 8 * scale:
            raise RuntimeError(f"No rendered jump arrow above the composer in {composer['png']}: {crop}")
        return {"glyph_crop": crop, "ink_bounds": bounds,
                "tap_monotonic_ns": self.tap({"label": "Jump to latest message", "tap": (x, y)})}

    def tap_composer_action(self, draft: dict, scale: float, *, label: str) -> int:
        _, y, _, height = draft["control"]["text_bounds"]
        return self.tap({"label": label, "tap": (
            round(draft["size"][0] - 40 * scale), round(y + height / 2),
        )})

    def require_single_line(self, frame: dict, text: str) -> None:
        with self.image.open(self.output / frame["png"]) as screen:
            matches = label_matches(self.words(screen), text)
        if len(matches) != 1:
            raise RuntimeError(f"{frame['png']} did not render exactly one copy of {text!r}")

    def screen_text(self, screen: Image) -> str:
        words = " ".join(row["text"] for row in self.words(screen))
        return normalized_text(words)

    def terminal(self, screen: Image, stage: str) -> dict | None:
        from PIL import ImageChops
        from watch import ANCHOR_ROWS, COLORS

        if self.geometry is None:
            return anchored_scene(screen.tobytes(), *screen.size, self.grid, stage)
        grid = self.geometry()
        if grid is None:
            return None
        self.grid = grid
        masks = [channel.point([255 if value == target else 0 for value in range(256)])
                 for channel, target in zip(screen.split(), COLORS["anchor"])]
        bounds = ImageChops.multiply(ImageChops.multiply(masks[0], masks[1]), masks[2]).getbbox()
        if bounds is None:
            return None
        left, top, _, _ = bounds
        top -= ANCHOR_ROWS.start * grid["cell_height"]
        width, height = grid["cols"] * grid["cell_width"], grid["rows"] * grid["cell_height"]
        if left < 0 or top < 0 or left + width > screen.width or top + height > screen.height:
            return None
        cropped = screen.crop((left, top, left + width, top + height))
        result = anchored_scene(cropped.tobytes(), width, height, grid, stage)
        if result is None:
            return None
        result["grid_origin_y"] += top
        result["grid_bottom_y"] += top
        for sample in result["crops"] + result["graphics"]:
            sample["window_crop"][0] += left
            sample["window_crop"][1] += top
        return result

    def capture(self, label: str, button: str | None, deadline: float, stage: str | None = None,
                *, message: str | None = None, absent: tuple[str, ...] = (), present: tuple[str, ...] = (),
                row: bool = False, bottom: bool | None = None, beside=None, text_left: int | None = None,
                text_above: int | None = None, ime_composer: bool = False) -> dict:
        # Wrapped text can split a word across rows without inserting a hyphen.
        expected = normalized_text(message).replace(" ", "") if message is not None else None
        required_text = tuple(map(normalized_text, present))
        excluded_text = tuple(map(normalized_text, absent))
        last_png = None
        while time.monotonic() < deadline:
            if self.focused_activity() == ACTIVITY:
                png, screen, sampled_at = self.screenshot()
                last_png = png
                if screen.width >= screen.height:
                    raise RuntimeError("Expected the fixture emulator in portrait orientation")
                scene = self.terminal(screen, stage) if stage else {}
                offline = stage is None and not any(self.terminal(screen, active) for active in ("before", "after"))
                control = None
                if scene is not None and (stage or offline) and (
                        button is None or (
                            (control := self.ime_composer(screen, button) if ime_composer
                             else self.button(screen, button, row=row, bottom=bottom, beside=beside))
                            and (text_left is None or control["text_bounds"][0] == text_left)
                            and (text_above is None or control["text_bounds"][1] < text_above))):
                    text = self.screen_text(screen) if message or absent or present else ""
                    if ((expected is None or expected in text.replace(" ", ""))
                            and all(required in text for required in required_text)
                            and all(excluded not in text for excluded in excluded_text)):
                        evidence = {}
                        if message is not None:
                            evidence["visible_text"] = message
                        if present:
                            evidence["required_text"] = present
                        if absent:
                            evidence["excluded_text"] = absent
                        return {**self.save(label, png), "size": list(screen.size), "control": control,
                                "sampled_monotonic_ns": sampled_at, **scene, **evidence}
            time.sleep(max(0, min(0.1, deadline - time.monotonic())))
        if last_png is not None:
            self.save(f"{label}-last", last_png)
        detail = message or stage or "no live scene"
        raise TimeoutError(f"No foreground screenshot for {label} with {button} and {detail}")

    def edit_host(self, config: dict, pin: str | None, *, replace: bool, label: str | None = None):
        prefix = label or ("android-replace" if replace else "android-add")
        def find(label, text, **kwargs):
            return self.capture(prefix + "-" + label, text, time.monotonic() + 30, row=True, **kwargs)["control"]
        def key(*args):
            if self.focused_activity() != ACTIVITY:
                raise RuntimeError("Host editor lost focus")
            self.shell("enter fixture field", "input", *args)
        self.tap(find("open", "Edit" if replace else "Add remote", bottom=not replace))
        def field(id, label):
            control = find(id, label)
            control["tap"][1] += round(28 * self.display_scale())
            self.tap(control)

        def enter(value):
            if replace:
                key("keycombination", "KEYCODE_CTRL_LEFT", "KEYCODE_A")
            if value:
                key("text", shlex.quote(value))
            elif replace:
                key("keyevent", "KEYCODE_DEL")
            key("keyevent", "KEYCODE_ENTER")

        field("form", "Address")
        for value in (config["address"], config["username"]):
            enter(value)
        if pin is not None or config.get("remote_bkpr_bin"):
            key("keyevent", "KEYCODE_ENTER")
            field("binary", "Remote Bkpr binary path")
            enter(config.get("remote_bkpr_bin", ""))
            if pin:
                if replace:
                    key("keycombination", "KEYCODE_CTRL_LEFT", "KEYCODE_A")
                algorithm, encoded = pin.split(" ")
                key("text", algorithm)
                key("keyevent", "KEYCODE_SPACE")
                key("text", encoded)
                key("keyevent", "KEYCODE_MOVE_HOME")
                self.save(prefix + "-public-pin", self.screenshot()[0])
                key("keyevent", "KEYCODE_ENTER")
            else:
                enter("")
            # The pin field's Enter has focused the primary action.
            key("keyevent", "KEYCODE_ENTER")
        else:
            if self.settled_keyboard():
                self.key("BACK")
            self.tap(find("save", "Replace profile…" if replace else "Save profile"))
        if replace:
            self.tap(find("confirm", "Replace", beside="Keep editing"))
