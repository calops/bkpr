"""Touch and inspect the foreground NativeActivity on the owned API 35 emulator."""

from __future__ import annotations

import base64
from contextlib import contextmanager
import csv
import io
from itertools import groupby
import json
from pathlib import Path
import re
import shlex
import struct
import subprocess
import time
from typing import TYPE_CHECKING

from runtime import digest
from watch import ANCHOR_ROWS, COLORS, scene_pixels

if TYPE_CHECKING:
    from PIL.Image import Image

PACKAGE = "dev.bkpr.foreground"
ACTIVITY = f"{PACKAGE}/android.app.NativeActivity"
SERIAL = "emulator-5556"
AVD = "bkpr-ci"
DEVICE_KEY_TYPE = b"ecdsa-sha2-nistp256"


class AndroidLab:
    def __init__(self, adb: Path, aapt2: Path, ocr: Path, port: int, env: dict[str, str],
                 output: Path, grid: dict[str, int], receipt: dict):
        try:
            from PIL import Image, ImageOps
        except ImportError as error:
            raise RuntimeError("Android screenshot verification requires Pillow") from error

        self.image = Image
        self.image_ops = ImageOps
        self.adb_server = (adb, "-H", "127.0.0.1", "-P", str(port))
        self.adb = (*self.adb_server, "-s", SERIAL)
        self.aapt2 = aapt2
        self.ocr = ocr
        self.env = env
        self.output = output
        self.grid = grid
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
        devices = self.command("list transports", *self.adb_server, "devices", "-l").decode().splitlines()[1:]
        entries = [line.split() for line in devices if line.strip()]
        if len(entries) != 1 or entries[0][:2] != [SERIAL, "device"]:
            raise RuntimeError("ADB server must contain only the online fixture emulator")
        transport = next((field.partition(":")[2] for field in entries[0] if field.startswith("transport_id:")), "")
        avd = self.command("read AVD identity", *self.adb, "emu", "avd", "name").decode().splitlines()
        if not transport.isdecimal() or [line.strip() for line in avd] != [AVD, "OK"]:
            raise RuntimeError("ADB transport is not the owned bkpr-ci AVD")
        self.adb = (*self.adb_server, "-t", transport)
        if self.command("check transport serial", *self.adb, "get-serialno").strip() != SERIAL.encode():
            raise RuntimeError("ADB serial changed during fixture selection")
        qemu = self.shell("check emulator property", "getprop", "ro.kernel.qemu")
        if qemu != "1" and self.shell("check boot emulator property", "getprop", "ro.boot.qemu") != "1":
            raise RuntimeError("Selected transport is not an emulator")
        if (self.shell("check boot completion", "getprop", "sys.boot_completed") != "1"
                or self.shell("check Android user", "am", "get-current-user") != "0"):
            raise RuntimeError("Fixture requires a booted emulator running as Android user 0")
        self.receipt.update(serial=SERIAL, avd=AVD, transport_id=int(transport),
                            sdk=self.shell("read API", "getprop", "ro.build.version.sdk"))

    def check_apk(self, apk: Path) -> None:
        permissions = self.command("inspect APK permissions", self.aapt2, "dump", "permissions", apk).decode()
        requested = [line.strip() for line in permissions.splitlines() if line.strip().startswith("uses-permission")]
        badging = self.command("inspect APK identity", self.aapt2, "dump", "badging", apk).decode().splitlines()
        if (requested != ["uses-permission: name='android.permission.INTERNET'"]
                or not badging or not badging[0].startswith(f"package: name='{PACKAGE}' ")
                or "application-debuggable" not in badging
                or not any(line.startswith("launchable-activity: name='android.app.NativeActivity'")
                           for line in badging)):
            raise RuntimeError("APK must be the debuggable foreground NativeActivity with only INTERNET")
        self.receipt["apk"] = {"package": PACKAGE, "sha256": digest(apk),
                               "permissions": ["android.permission.INTERNET"]}

    def installed(self) -> bool:
        packages = self.shell("check package presence", "pm", "list", "packages", "-u", "--user", 0, PACKAGE)
        return f"package:{PACKAGE}" in packages.splitlines()

    def stage_file(self, name: str, data: bytes) -> None:
        script = f'umask 077; mkdir -p files && cat > files/{name} && test "$(stat -c %a files/{name})" = 600'
        self.shell("stage private app file", "run-as", PACKAGE, "sh", "-c", shlex.quote(script), data=data)

    def device_key(self) -> bytes | None:
        script = """
            test ! -e files/identity && test ! -L files/identity && test ! -L files/device.pub || exit 1
            if test -f files/device.pub; then head -c 513 files/device.pub; fi
        """
        public = self.shell("verify no private file key and read exported device public key",
                            "run-as", PACKAGE, "sh", "-c", shlex.quote(script)).encode()
        if not public:
            return None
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

    @contextmanager
    def staged(self, apk: Path, config: dict, target: dict, initial_pin: bytes):
        self.verify_emulator()
        self.check_apk(apk)
        if self.installed():
            raise RuntimeError("Refusing to overwrite an existing foreground package")
        failure = None
        try:
            report = self.command("install foreground APK", *self.adb, "install", apk, timeout=60)
            if b"Success" not in report.splitlines() or not self.installed():
                raise RuntimeError("Foreground package was not installed")
            self.stage_file("config.json", json.dumps(config).encode())
            self.stage_file("target.json", json.dumps(target).encode())
            self.stage_file("host.pub", initial_pin)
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

    def focused_activity(self) -> str | None:
        output = self.shell("read current focus", "dumpsys", "window", "windows")
        match = re.search(r"(?m)^\s*mCurrentFocus=Window\{\S+ u0 (\S+)\}", output)
        return match[1] if match else None

    def process(self) -> int:
        pids = self.shell("read foreground app PID", "pidof", PACKAGE).split()
        if len(pids) != 1 or not pids[0].isdecimal():
            raise RuntimeError("Foreground app did not have one live Android process")
        return int(pids[0])

    def tap(self, control: dict) -> int:
        if self.focused_activity() != ACTIVITY:
            raise RuntimeError("Refusing to tap an unfocused foreground fixture")
        x, y = control["tap"]
        triggered = time.monotonic_ns()
        self.shell(f"tap {control['label']}", "input", "tap", x, y)
        return triggered

    def home(self) -> None:
        if self.focused_activity() != ACTIVITY:
            raise RuntimeError("Refusing to send Home outside the foreground fixture")
        self.shell("send Home", "input", "keyevent", "KEYCODE_HOME")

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

    def words(self, screen: Image) -> list:
        crop = self.image_ops.invert(screen.convert("L"))
        image = io.BytesIO()
        crop.save(image, format="PNG")
        tsv = self.command("read screen text", self.ocr, "stdin", "stdout", "-l", "eng",
                           "--psm", "11", "tsv", data=image.getvalue()).decode()
        return [row for row in csv.DictReader(io.StringIO(tsv), delimiter="\t", quoting=csv.QUOTE_NONE)
                if row["text"].strip()]

    def button(self, screen: Image, label: str) -> dict | None:
        left, top = screen.width // 2, screen.height * 3 // 4
        words = self.words(screen.crop((left, top, screen.width, screen.height)))
        line_id = ("page_num", "block_num", "par_num", "line_num")
        expected = label.casefold().split()
        matches = []
        for _, group in groupby(words, key=lambda row: tuple(row[key] for key in line_id)):
            line = list(group)
            for start in range(len(line) - len(expected) + 1):
                run = line[start:start + len(expected)]
                if [row["text"].strip().casefold() for row in run] == expected:
                    matches.append(run)
        if len(matches) != 1:
            return None
        boxes = [tuple(int(row[key]) for key in ("left", "top", "width", "height")) for row in matches[0]]
        x0, y0 = left + min(x for x, _, _, _ in boxes), top + min(y for _, y, _, _ in boxes)
        x1 = left + max(x + w for x, _, w, _ in boxes)
        y1 = top + max(y + h for _, y, _, h in boxes)
        return {"label": label, "text_bounds": [x0, y0, x1 - x0, y1 - y0],
                "tap": [(x0 + x1) // 2, (y0 + y1) // 2]}

    def message_visible(self, screen: Image, message: str) -> bool:
        center = screen.crop((0, screen.height // 4, screen.width, screen.height * 3 // 4))
        words = " ".join(row["text"] for row in self.words(center))
        return message.casefold() in " ".join(re.findall(r"[a-z0-9]+", words.casefold()))

    def terminal(self, screen: Image, stage: str) -> dict | None:
        # Android adds a top system inset. Recover it from the unchanging band at a known column,
        # then check the independent changing rows and both exact image rectangles at that origin.
        ch = screen.width * self.grid["cell_height"] / (self.grid["cols"] * self.grid["cell_width"])
        x = screen.width * 54 // self.grid["cols"]
        column = list(screen.crop((x, 0, x + 1, screen.height)).getdata())
        offset = 0
        for color, group in groupby(column):
            size = sum(1 for _ in group)
            if color == COLORS["anchor"] and abs(size - len(ANCHOR_ROWS) * ch) <= 2:
                y = offset + size / 2 - (ANCHOR_ROWS.start + len(ANCHOR_ROWS) / 2) * ch
                if y >= -1:
                    if result := scene_pixels(screen.tobytes(), *screen.size, self.grid, stage, y):
                        return {"grid_origin_y": y, **result}
            offset += size
        return None

    def capture(self, label: str, button: str, deadline: float, stage: str | None = None,
                *, message: str | None = None) -> dict:
        while time.monotonic() < deadline:
            if self.focused_activity() == ACTIVITY:
                png, screen, sampled_at = self.screenshot()
                if screen.width >= screen.height:
                    raise RuntimeError("Expected the fixture emulator in portrait orientation")
                scene = self.terminal(screen, stage) if stage else {}
                offline = stage is None and not any(self.terminal(screen, active) for active in ("before", "after"))
                if scene is not None and (stage or offline) and (control := self.button(screen, button)):
                    if message and not self.message_visible(screen, message):
                        continue
                    return {**self.save(label, png), "size": list(screen.size), "control": control,
                            "sampled_monotonic_ns": sampled_at, **scene}
            time.sleep(max(0, min(0.1, deadline - time.monotonic())))
        detail = message or stage or "no live scene"
        raise TimeoutError(f"No foreground screenshot for {label} with {button} and {detail}")
