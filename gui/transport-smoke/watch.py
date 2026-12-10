"""Read and close the actual Slint lab window on an owned Linux Xvfb."""

from __future__ import annotations

import csv
import io
from itertools import groupby
import math
import os
from pathlib import Path
import re
import shutil
import struct
import subprocess
import sys
import time

from runtime import OwnedProcesses, digest, start_display

CHANGING_ROWS = range(1, 3)
ANCHOR_ROWS = range(4, 6)
COLORS = {"before": (229, 37, 97), "after": (20, 198, 142), "anchor": (53, 104, 219)}
GRAPHIC = {
    "id": 7,
    "placement_id": 1,
    "source_side": 16,
    "cells": (8, 4),
    "anchors": {"before": (8, 8), "after": (24, 8)},
    "rgb": (248, 219, 24),
    "background": (22, 41, 73),
}
WINDOW_TIMEOUT = 10


def ocr_rows(data: bytes):
    return [row for row in csv.DictReader(io.StringIO(data.decode()), delimiter="\t", quoting=csv.QUOTE_NONE)
            if row["text"].strip()]


def label_control(words, label, left=0, top=0, *, beside=None, below=None):
    if beside:
        anchor = label_control(words, beside, left, top)
        if anchor is None:
            return None
        _, y, _, h = anchor["text_bounds"]
        words = [row for row in words if abs(top + int(row["top"]) + int(row["height"]) / 2 - (y + h / 2)) <= h]
    if below:
        name, distance = below
        anchor = label_control(words, name, left, top)
        if anchor is None:
            return None
        _, y, _, _ = anchor["text_bounds"]
        words = [row for row in words if 0 < top + int(row["top"]) - y <= distance]
    matches = label_matches(words, label)
    if len(matches) != 1:
        return None
    boxes = [tuple(int(row[key]) for key in ("left", "top", "width", "height")) for row in matches[0]]
    x0, y0 = left + min(x for x, _, _, _ in boxes), top + min(y for _, y, _, _ in boxes)
    x1, y1 = left + max(x + w for x, _, w, _ in boxes), top + max(y + h for _, y, _, h in boxes)
    return {"label": label, "text_bounds": [x0, y0, x1 - x0, y1 - y0], "tap": [(x0 + x1) // 2, (y0 + y1) // 2]}


def label_matches(words, label):
    line_id = ("page_num", "block_num", "par_num", "line_num")
    expected = "".join(label.casefold().split()).rstrip(".…")
    endpoint = re.fullmatch(r"\d{1,3}(?:\.\d{1,3}){3}:\d+", expected) is not None
    matches = []
    for _, group in groupby(words, key=lambda row: tuple(row[key] for key in line_id)):
        line = list(group)
        if endpoint:
            # OCR can join the server icon, SSH user, and exact address into one word.
            matches.extend([word] for word in line if re.search(
                rf"(?<![\d.]){re.escape(expected)}$", word["text"].rstrip(".…")))
            continue
        for start in range(len(line)):
            text = ""
            for end in range(start, len(line)):
                text += line[end]["text"].strip().casefold().rstrip(".…")
                # At native phone width Tesseract can read the trailing ellipsis as a dash.
                if text == expected or (label.endswith("…") and text.removesuffix("-") == expected):
                    matches.append(line[start:end + 1])
                    break
                if not expected.startswith(text):
                    break
    return matches



def anchored_scene(pixels: bytes, width: int, height: int, grid: dict[str, int],
                   stage: str) -> dict | None:
    ch = width * grid["cell_height"] / (grid["cols"] * grid["cell_width"])
    x = width * min(54, grid["cols"] - 2) // grid["cols"] * 3
    stride = width * 3
    column = (pixels[y + x:y + x + 3] for y in range(0, len(pixels), stride))
    offset = 0
    for color, group in groupby(column):
        size = sum(1 for _ in group)
        if color == bytes(COLORS["anchor"]) and abs(size - len(ANCHOR_ROWS) * ch) <= 2:
            origin = offset + size / 2 - (ANCHOR_ROWS.start + len(ANCHOR_ROWS) / 2) * ch
            if origin >= -1 and origin + ch * grid["rows"] <= height:
                if match := scene_pixels(pixels, width, height, grid, stage, origin):
                    return {"grid_origin_y": origin, "grid_bottom_y": origin + ch * grid["rows"], **match}
        offset += size
    return None


def scene_pixels(pixels: bytes, width: int, height: int, grid: dict[str, int],
                 stage: str, origin_y: float) -> dict | None:
    if len(pixels) != width * height * 3:
        raise RuntimeError("screenshot did not decode to its reported RGB dimensions")
    cw = width / grid["cols"]
    ch = cw * grid["cell_height"] / grid["cell_width"]
    # Stay right of the text and off potentially rounded fractional cell edges.
    columns = range(min(44, max(0, grid["cols"] - 4)), min(72, grid["cols"] - 1))
    spans = [(math.ceil(cw * (col + 0.25)), math.floor(cw * (col + 0.75))) for col in columns]
    stride = width * 3
    left, right = spans[0][0], spans[-1][1]
    crops = []
    for rows, color in ((CHANGING_ROWS, COLORS[stage]), (ANCHOR_ROWS, COLORS["anchor"])):
        colors = [bytes(color) * (end - start) for start, end in spans]
        for row in rows:
            top = math.ceil(origin_y + ch * (row + 0.25))
            bottom = math.floor(origin_y + ch * (row + 0.75))
            if not (0 <= left < right <= width and 0 <= top < bottom <= height
                    and all(start < end for start, end in spans)):
                raise RuntimeError("expected terminal band falls outside the lab surface")
            if not all(pixels[y * stride + start * 3:y * stride + end * 3] == expected
                       for y in range(top, bottom) for (start, end), expected in zip(spans, colors)):
                return None
            crops.append({"window_crop": [left, top, right - left, bottom - top], "native_row": row,
                          "tested_columns": [columns.start, columns.stop], "rgb": color,
                          "exact_pixels": (bottom - top) * sum(end - start for start, end in spans)})
    graphics = []
    cell_cols, cell_rows = GRAPHIC["cells"]
    for position, (col, row) in GRAPHIC["anchors"].items():
        # Check every pixel inside the known placement, excluding its rasterized edge.
        x0, x1 = math.ceil(col * cw) + 1, math.floor((col + cell_cols) * cw) - 1
        y0 = math.ceil(origin_y + row * ch) + 1
        y1 = math.floor(origin_y + (row + cell_rows) * ch) - 1
        if not (0 <= x0 < x1 <= width and 0 <= y0 < y1 <= height):
            raise RuntimeError("expected Kitty graphic falls outside the lab surface")
        placed = position == stage
        rgb = GRAPHIC["rgb"] if placed else GRAPHIC["background"]
        expected = bytes(rgb) * (x1 - x0)
        if not all(pixels[y * stride + x0 * 3:y * stride + x1 * 3] == expected for y in range(y0, y1)):
            return None
        graphics.append({"anchor_cell": [col, row], "content": "image" if placed else "cell background",
                         "window_crop": [x0, y0, x1 - x0, y1 - y0], "rgb": rgb,
                         "exact_pixels": (x1 - x0) * (y1 - y0)})
    return {"crops": crops, "graphics": graphics}


def delete_window(display_name: str, window: int, pid: int) -> None:
    from contextlib import closing

    from Xlib import X, Xatom, error
    from Xlib.display import Display
    from Xlib.protocol.event import ClientMessage

    with closing(Display("unix" + display_name)) as display:
        target = display.create_resource_object("window", window)
        pid_atom = display.intern_atom("_NET_WM_PID", only_if_exists=True)
        owner = target.get_full_property(pid_atom, Xatom.CARDINAL) if pid_atom else None
        if (owner is None or owner.format != 32 or list(owner.value) != [pid]
                or target.get_attributes().map_state != X.IsViewable):
            raise RuntimeError("fixture window is no longer viewable and owned by the lab process")
        wm_protocols = display.intern_atom("WM_PROTOCOLS", only_if_exists=True)
        wm_delete = display.intern_atom("WM_DELETE_WINDOW", only_if_exists=True)
        if not (wm_protocols and wm_delete and wm_delete in target.get_wm_protocols()):
            raise RuntimeError("fixture window does not support WM_DELETE_WINDOW")
        # With no WM in Xvfb, deliver the same ICCCM request directly to the owned window.
        close = ClientMessage(window=target, client_type=wm_protocols, data=(32, [wm_delete, X.CurrentTime, 0, 0, 0]))
        failed = error.CatchError()
        target.send_event(close, event_mask=X.NoEventMask, onerror=failed)
        display.sync()
        if failure := failed.get_error():
            raise RuntimeError(f"could not deliver WM_DELETE_WINDOW: {failure}")


class NativeWindow:
    def __init__(self, owned: OwnedProcesses, tools: dict[str, Path], env: dict[str, str],
                 output: Path, grid: dict[str, int]):
        self.tools = tools
        self.display = start_display(owned, tools)
        env.update(DISPLAY=self.display, SLINT_BACKEND="winit-software", WINIT_X11_SCALE_FACTOR="1")
        self.env = env
        self.output = output
        self.candidate = owned.evidence / "window-candidate.png"
        self.grid = grid

    def command(self, tool: str, *args, deadline: float, check: bool = True) -> subprocess.CompletedProcess:
        timeout = deadline - time.monotonic()
        if timeout <= 0:
            raise TimeoutError(f"X11 window probe deadline before running {tool}")
        result = subprocess.run([self.tools[tool], *map(str, args)], cwd=self.env["HOME"],
                                env=self.env, stdin=subprocess.DEVNULL, capture_output=True, timeout=timeout)
        if check and result.returncode:
            raise RuntimeError(f"{tool} exited {result.returncode}: {result.stderr.decode(errors='replace').strip()}")
        return result

    def await_window(self, client: subprocess.Popen, predicate, label: str, deadline: float):
        deadline = min(deadline, time.monotonic() + WINDOW_TIMEOUT)
        while time.monotonic() < deadline:
            if (code := client.poll()) is not None:
                raise RuntimeError(f"foreground client exited {code} before {label}")
            if result := predicate(deadline):
                return result
            time.sleep(max(0, min(0.05, deadline - time.monotonic())))
        raise TimeoutError(f"no {label} on the fixture display within the window deadline")

    def find(self, client: subprocess.Popen, deadline: float) -> int:
        def viewable(limit):
            result = self.command("xdotool", "search", "--onlyvisible", "--pid", client.pid,
                                  deadline=limit, check=False)
            if result.returncode == 1:
                return None
            ids = result.stdout.split()
            if result.returncode or len(ids) != 1:
                raise RuntimeError(f"expected one viewable Slint window for pid {client.pid}: {result}")
            return int(ids[0])

        return self.await_window(client, viewable, "viewable Slint window", deadline)

    def geometry(self, window: int, deadline: float) -> dict:
        info = self.command("xwininfo", "-id", window, deadline=deadline).stdout.decode(errors="replace")
        if "Map State: IsViewable" not in info:
            raise RuntimeError("the Slint window is not mapped on the fixture display")
        fields = ("Absolute upper-left X", "Absolute upper-left Y", "Width", "Height", "Depth")
        matches = [re.search(rf"^\s*{field}:\s*(-?\d+)\s*$", info, re.MULTILINE) for field in fields]
        if not all(matches):
            raise RuntimeError(f"xwininfo did not report complete fixture window geometry: {info}")
        left, top, width, height, depth = (int(match[1]) for match in matches)
        return {"position": [left, top], "size": [width, height], "depth": depth, "map_state": "IsViewable"}

    def observe_label(self, client, window, text, label, deadline, *,
                      absent=(), present=(), bottom=False, beside=None, text_left=None):
        observed = self.click_label(client, window, text, label, deadline, observe_only=True,
                                    absent=absent, present=present, bottom=bottom, beside=beside, text_left=text_left)
        path = self.output / f"{label}.png"
        if absent:
            observed["excluded_text"] = absent
        if present:
            observed["required_text"] = present
        return {**observed, "png": path.name, "sha256": digest(path)}

    def click_label(self, client, window, text, label, deadline, *,
                    field=False, beside=None, below=None, bottom=False, form=False, observe_only=False,
                    absent=(), present=(), text_left=None):
        candidate = self.candidate.with_name("window-probe.png")
        def find(limit):
            try:
                self.command("magick", "import", "-silent", "-window", window, f"PNG24:{candidate}", deadline=limit)
            except subprocess.TimeoutExpired:
                return None
            candidate.replace(self.candidate)
            sampled_at = time.monotonic_ns()
            data = ["--tessdata-dir", os.environ["TESSDATA_PREFIX"]] if os.environ.get("TESSDATA_PREFIX") else []
            try:
                tsv = self.command("tesseract", self.candidate, "stdout", *data, "-l", "eng",
                                   "--psm", "6" if form else "11", "tsv", deadline=limit).stdout
            except subprocess.TimeoutExpired:
                return None
            rows = ocr_rows(tsv)
            if any(label_matches(rows, label) for label in absent):
                return None
            if not all(label_matches(rows, label) for label in present):
                return None
            if bottom:
                with self.candidate.open("rb") as png:
                    height = int.from_bytes(png.read(24)[20:24], "big")
                rows = [r for r in rows if int(r["top"]) > height * 3 // 4]
            if (control := label_control(rows, text, beside=beside, below=below)) and (
                    text_left is None or control["text_bounds"][0] == text_left):
                return {**control, "sampled_monotonic_ns": sampled_at}

        try:
            control = self.await_window(client, find, text, deadline)
        finally:
            if self.candidate.exists():
                shutil.copyfile(self.candidate, self.output / f"{label}.png")
        if observe_only:
            return control
        if field:
            control["tap"][1] += 28
        return {**control, "tap_monotonic_ns": self.tap(control, window, deadline)}

    def tap(self, control, window, deadline):
        triggered = time.monotonic_ns()
        self.command("xdotool", "windowfocus", "--sync", window, "mousemove", "--window", window,
                     *control["tap"], "click", 1, deadline=deadline)
        return triggered

    def edit_host(self, client, window, config, pin, deadline, *, replace=False):
        prefix = "replace" if replace else f"add-{config['address'].rpartition(':')[2]}"
        def press(*keys):
            self.command("xdotool", "key", "--clearmodifiers", *keys, deadline=deadline)
        self.click_label(client, window, "Edit" if replace else "Add remote", prefix + "-start", deadline,
                         bottom=not replace)
        self.click_label(client, window, "Address", prefix + "-form", deadline, field=True)
        for value in (config["address"], config["username"]):
            press("ctrl+a")
            self.command("xdotool", "type", "--clearmodifiers", "--delay", "1", "--", value, deadline=deadline)
            press("Return")
        self.click_label(client, window, "Advanced options", prefix + "-advanced", deadline)
        self.click_label(client, window, "Remote Bkpr binary path", prefix + "-binary", deadline, field=True)
        for value in (config["remote_bkpr_bin"], pin):
            press("ctrl+a")
            self.command("xdotool", "type", "--clearmodifiers", "--delay", "1", "--", value, deadline=deadline)
            press("Return")
        # Enter in the pin field focuses the primary action; the next press activates it.
        press("Return")
        if replace:
            self.click_label(client, window, "Keep editing", "replace-cancel", deadline, form=True)
            press("Return")
            self.click_label(client, window, "Replace", "replace-confirm", deadline, beside="Keep editing", form=True)

    def capture(self, client: subprocess.Popen, window: int, stage: str, deadline: float) -> dict:
        self.candidate.unlink(missing_ok=True)

        def sample(limit):
            geometry = self.geometry(window, limit)
            width, height = geometry["size"]
            self.command("magick", "import", "-silent", "-window", window, "-depth", 8,
                         f"PNG24:{self.candidate}", deadline=limit)
            sampled_at = time.monotonic_ns()
            with self.candidate.open("rb") as image:
                header = image.read(24)
            if (len(header) != 24 or header[:16] != b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR"
                    or struct.unpack(">II", header[16:]) != (width, height)):
                raise RuntimeError("native screenshot dimensions did not match xwininfo")
            pixels = self.command("magick", self.candidate, "-depth", 8, "rgb:-", deadline=limit).stdout
            match = anchored_scene(pixels, width, height, self.grid, stage)
            if match is None:
                return None
            path = self.output / f"window-{stage}.png"
            shutil.copyfile(self.candidate, path)
            return {"window_id": window, **geometry, "png": path.name, "sha256": digest(path),
                    "sampled_monotonic_ns": sampled_at, **match}

        try:
            return self.await_window(client, sample, f"{stage} native truecolor bands and Kitty graphic", deadline)
        except (RuntimeError, OSError, subprocess.SubprocessError):
            if self.candidate.is_file():
                shutil.copyfile(self.candidate, self.output / f"last-window-{stage}.png")
            raise

    def close(self, window: int, pid: int) -> None:
        # python-xlib reads Xauthority from its environment; give it the same private HOME as the client.
        bootstrap = """
import os
import sys

sys.path[:0] = sys.argv[1].split(os.pathsep)
from watch import delete_window

delete_window(sys.argv[2], int(sys.argv[3]), int(sys.argv[4]))
"""
        modules = os.pathsep.join(path for path in sys.path if os.path.isabs(path))
        self.command("python", "-BIS", "-c", bootstrap, modules, self.display, window, pid,
                     deadline=time.monotonic() + WINDOW_TIMEOUT)

    def require_closed(self, window: int) -> None:
        result = self.command("xwininfo", "-id", window, deadline=time.monotonic() + WINDOW_TIMEOUT, check=False)
        if not result.returncode or not any(marker in result.stderr for marker in (b"No such window", b"Bad Drawable", b"Bad Window")):
            raise RuntimeError(f"fixture window was not proved destroyed after WM_DELETE_WINDOW: {result}")
