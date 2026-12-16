#!/usr/bin/env python3
"""Capture real channel Markdown in a private native daemon and Kitty display."""
from __future__ import annotations

import argparse
import json
import os
import shlex
import socket
from pathlib import Path
import shutil
import sys
import tempfile
import time

from PIL import Image, ImageChops, ImageDraw

sys.dont_write_bytecode = True

from capture import PALETTE, Host, Session, spawn_spec, start_ssh
from composer import Surface, file_view
from attachments import drop_namespace_capabilities
from runtime import (Changes, OwnedProcesses, digest, enter_namespace, native, private_environment,
                     start_display, supervise_namespace, write_json)


TABLE = r"""## Status

| Work | Status | Evidence |
| :--- | :--- | ---: |
| Markdown tables | In progress: narrow cells should wrap without losing which status belongs to which work item. | 12 checks |
| Unicode 界 | Café and **e**́quipe stay together, including wide 界 glyphs. | 3 checks |
| Code | `a  b` and escaped \| pipes stay readable. | 2 checks |

Table complete.
"""
CODE = """## Code and prose

Prose wraps at words; code preserves indentation and every space.

```rust
fn main() {
    let label = "Café 界";
    if ready {
        report("a very long code line with  two spaces and wide 界 characters that must not become prose");
    }
}
```

    indented code
        child();

Code complete.
"""
CONSTRUCTS = """# Heading

A **strong** word, *emphasis*, `inline  code`, and [a link](https://example.test).

> Quoted text with **emphasis** and a long explanation that should wrap inside the quote.

1. First ordered item with enough words to wrap in a narrow channel pane.
2. Second item
   - Nested bullet with Café 界

---

![Unavailable illustration](https://example.test/no-fetch.png)

[Open reference](https://example.test/markdown)

Constructs complete.
"""

def posted(text: str, marker: str) -> bool:
    lines = text.splitlines()
    body = next((i for i, line in enumerate(lines) if marker in line), len(lines))
    composer = next((i for i, line in enumerate(lines) if "Attach" in line and "Alt-a" not in line), 0)
    return body < composer - 1 and not any(
        label in text for label in ("Normal chrome", "Fancy chrome requested", "Details")
    )

def presentation(surface: Surface, mode: str) -> None:
    surface.key("ctrl+b")
    surface.key("g")
    label = "Normal chrome" if mode == "plain" else "Fancy chrome requested"
    surface.screen(lambda text: label in text, f"Applied {mode} presentation")

def code_background(path: Path, text: str, columns: int, rows: int) -> dict[str, tuple[int, int, int]]:
    lines = text.splitlines()
    header = next(i for i, line in enumerate(lines) if "Rust" in line)
    prose = next(i for i, line in enumerate(lines) if "Prose wraps" in line)
    with Image.open(path) as source:
        image = source if source.mode == "RGB" else source.convert("RGB")
        x = int((lines[header].index("Rust") + 6.5) * image.width / columns)
        code = image.getpixel((x, int((header + .5) * image.height / rows)))
        ordinary = image.getpixel((x, int((prose - .5) * image.height / rows)))
    if code == ordinary:
        raise RuntimeError(f"Code and prose backgrounds both {code}; grid={columns}×{rows}, rows={header}/{prose}")
    return {"code_background": code, "prose_background": ordinary}


def activate_reference(surface: Surface, opened: Path) -> dict:
    opened.write_text("")
    with Changes([opened]) as changes:
        surface.click("Open reference", modifiers=("Control_L", "Shift_L"))
        actual = changes.until(lambda: opened.read_text().splitlines() or None,
                               "Real Kitty hyperlink activation", timeout=10)
    expected = ["https://example.test/markdown"]
    if actual != expected:
        raise RuntimeError(f"Hyperlink opener received {actual!r}, expected {expected!r}")
    return {"target": actual[0], "endpoint": "Kitty click to isolated logging opener; no browser/network"}


ILLUSTRATION_COLORS = ((230, 43, 130), (70, 211, 79))


def make_illustration(path: Path, color: tuple[int, int, int]) -> None:
    with Image.new("RGB", (512, 256), color) as image:
        draw = ImageDraw.Draw(image)
        # A two-pixel pattern retains contrast at the inline size, but not at 160 px.
        draw.rectangle((0, 100, 511, 155), fill="black")
        for x in range(0, 512, 4):
            draw.rectangle((x, 100, x + 1, 155), fill="white")
        image.save(path)


def inline_proof(path: Path, rows: tuple[int, int, int], packed: bool) -> dict | None:
    first, last, total = rows
    with Image.open(path) as frame, frame.convert("RGB") as rgb, rgb.crop(
        (0, first * rgb.height // total, rgb.width, last * rgb.height // total)
    ) as image:
        boxes = []
        contrasts = []
        for color in ILLUSTRATION_COLORS:
            r, g, b = ImageChops.difference(image, Image.new("RGB", image.size, color)).split()
            mask = ImageChops.lighter(r, ImageChops.lighter(g, b)).point(lambda d: 255 if d == 0 else 0)
            if not (box := mask.getbbox()):
                return None
            left, top, right, bottom = box
            if right - left <= 160 or bottom - top < 60:
                return None
            detail = image.getchannel("R").crop((left + 5, (top + bottom) // 2, right - 5, (top + bottom) // 2 + 1))
            low, high = detail.getextrema()
            if high - low < 128:
                return None
            boxes.append(box)
            contrasts.append(high - low)
    left, right = boxes
    arranged = abs(left[1] - right[1]) <= 1 and left[2] <= right[0] if packed else left[3] <= right[1]
    return {"rectangles_px": boxes, "stripe_contrast": contrasts} if arranged else None


def capture_inline(surface: Surface, label: str, packed: bool) -> dict:
    target = surface.owned.evidence / f"{label}.png"
    deadline = time.monotonic() + 25
    while (remaining := deadline - time.monotonic()) > 0:
        content = surface.rc("get-text", "--extent", "screen")
        if posted(content, "Illustration complete.") and (
            ("After illustration, before attachment cards." in content) == packed
        ):
            lines = content.splitlines()
            before = next((i for i, line in enumerate(lines) if "Before illustration." in line), None)
            after = next((i for i, line in enumerate(lines) if "After illustration" in line), None)
            if before is not None and after is not None and after > before + 1:
                grid = json.loads(surface.rc("ls"))[0]["tabs"][0]["windows"][0]
                rows = (before + 1, after, int(grid["lines"]))
                surface.owned.command(
                    [surface.tools["import"], "-window", surface.window, target],
                    timeout=remaining,
                )
                if proof := inline_proof(target, rows, packed):
                    settled = surface.rc("get-text", "--extent", "screen")
                    settled_grid = json.loads(surface.rc("ls"))[0]["tabs"][0]["windows"][0]
                    if settled == content and int(settled_grid["lines"]) == rows[2]:
                        target.with_suffix(".txt").write_text(settled, encoding="utf-8")
                        return proof | {"frame_sha256": digest(target)}
        time.sleep(min(0.1, max(0.0, deadline - time.monotonic())))
    raise RuntimeError(f"Original inline images did not present {'side by side' if packed else 'on separate rows'}")


def run(pair: Path, evidence: Path, label: str, *, remote: bool, inline_only: bool) -> None:
    evidence.mkdir(parents=True, exist_ok=False)
    root = Path(tempfile.mkdtemp(prefix="m-", dir="/tmp"))
    client_root = root / "c" if remote else root
    server_root = root / "s" if remote else root
    if remote:
        client_root.mkdir(mode=0o700)
        server_root.mkdir(mode=0o700)
        (root / "bin").mkdir(mode=0o700)
    env = private_environment(client_root, dict(os.environ))
    host_env = private_environment(server_root, dict(os.environ)) if remote else env
    for directory, environment in ((client_root, env), (server_root, host_env)):
        temp = directory / "tmp"
        temp.mkdir(mode=0o700, exist_ok=True)
        environment["TMPDIR"] = str(temp)
    tools = {name: native(name) for name in ("kitty", "Xvfb", "bash", "script", "xdotool", "import")}
    if remote:
        tools.update({name: native(name) for name in ("ssh-keygen", "sshd", "env", "setpriv")})
    env["SHELL"] = host_env["SHELL"] = str(tools["bash"])
    owned = OwnedProcesses(env, evidence)
    server_prefix = file_view(root, pair, server_root) if remote else ()
    client_prefix = file_view(root, pair, client_root) if remote else ()
    host = Host("markdown", host_env, pair, owned, server_root, launch_prefix=server_prefix)
    session = Session("markdown", host, server_root)
    result = {"label": label, "mode": "debug", "pair": {name: digest(pair / name) for name in ("bkpr", "bkprd")}, "passed": False}
    result["theme"] = {"name": "Catppuccin Mocha", "palette": PALETTE}
    result["code_source"] = CODE
    result["route"] = "ssh" if remote else "local"
    try:
        if remote:
            config, helper, facts = start_ssh(owned, tools, root, host_env, pair,
                                             launch_prefix=server_prefix)
            result["ssh"] = facts
        session.start()
        session.request("workspace_create", name="Markdown", initial=spawn_spec(
            [tools["bash"], "--noprofile", "--norc"], server_root, host_env, "Private shell"))
        opened = client_root / "opened-url"
        opener = client_root / "open-url"
        opener.write_text(f"#!{tools['bash']}\nprintf '%s\\n' \"$@\" >> {shlex.quote(str(opened))}\n")
        opener.chmod(0o700)
        client = [*client_prefix, pair / "bkpr"]
        if remote:
            client += ["-s", "forgebox:markdown", "--ssh-config", config, "--remote-bkpr-bin", helper]
        else:
            client += ["-s", "markdown", "--bkprd", pair / "bkprd"]
        client += ["--clipboard", "deny"]
        env["DISPLAY"] = start_display(owned, tools)
        surface = Surface(owned, tools, root, client,
                          kitty_overrides=PALETTE | {"open_url_with": str(opener)})
        surface.click("Markdown")
        owned.command([tools["xdotool"], "mousemove", "1", "1"])
        surface.screen(lambda text: "#desk" in text and "Details" not in text, "Opened actual channel")
        markdown_examples = () if inline_only else (("table", TABLE), ("code", CODE), ("constructs", CONSTRUCTS))
        for name, message in markdown_examples:
            marker = f"{name.capitalize()} complete."
            surface.rc("send-text", "--bracketed-paste", "enable", "--", message)
            surface.screen(lambda text: marker in text, f"Pasted complete {name} draft")
            surface.key("Return")
            surface.screen(lambda text: posted(text, marker), f"Posted {name}")
            for mode in ("plain", "fancy"):
                presentation(surface, mode)
                for width in (140, 96):
                    before = surface.output.stat().st_size
                    surface.rc("resize-os-window", "--action", "resize", "--unit", "cells", "--width", str(width), "--height", "48")
                    text = surface.screen(lambda text: posted(text, marker) and len(text.splitlines()) >= 47
                                          and (width == 140 or surface.output.stat().st_size > before)
                                          and (name != "code" or
                                               (("a very long code line" in text) == (width == 140))),
                                          f"Complete {name} at {width} columns")
                    surface.capture(f"{name}-{mode}-{width}", text)
                    if name == "code":
                        grid = json.loads(surface.rc("ls"))[0]["tabs"][0]["windows"][0]
                        result[f"code-grid-{mode}-{width}"] = {key: grid[key] for key in ("columns", "lines")}
                        result[f"code-{mode}-{width}"] = code_background(
                            evidence / f"{name}-{mode}-{width}.png", text, grid["columns"], grid["lines"])
                    elif name == "constructs":
                        result[f"link-{mode}-{width}"] = activate_reference(surface, opened)
                surface.rc("resize-os-window", "--action", "resize", "--unit", "cells", "--width", "140", "--height", "48")
        workspace = session.registry()["workspaces"][0]["id"]
        sources = [server_root / f"illustration-{i}.png" for i in range(len(ILLUSTRATION_COLORS))]
        for source, color in zip(sources, ILLUSTRATION_COLORS, strict=True):
            make_illustration(source, color)
        probe = native(pair / "markdown_fixture")
        seeded = owned.command([*server_prefix, probe, session.endpoint, workspace, *sources])
        receipt = json.loads(seeded.stdout)
        surface.screen(lambda text: posted(text, "Illustration complete."), "Inline illustration post")
        result["illustration"] = receipt
        if remote:
            denial = """import errno
import sys
try:
    open(sys.argv[1], 'rb')
except PermissionError as error:
    if error.errno != errno.EACCES:
        raise
else:
    raise SystemExit('Client can read owner-side PNG')
print('EACCES')
"""
            denied = owned.command([*client_prefix, native(sys.executable), "-c", denial, sources[0]])
            result["client_owner_path"] = denied.stdout.decode().strip()
        for mode in ("plain", "fancy"):
            presentation(surface, mode)
            for width, packed in ((240, True), (76, False)):
                surface.rc("resize-os-window", "--action", "resize", "--unit", "cells",
                           "--width", str(width), "--height", "64")
                name = f"inline-{mode}-{width}"
                result[name] = capture_inline(surface, name, packed)
        surface.key("ctrl+b")
        surface.key("d")
        if surface.terminal.wait(timeout=20) != 0:
            raise RuntimeError("TUI failed to detach")
        result["session_shutdown"] = session.stop()
        result["host_shutdown"] = host.stop()
        result["passed"] = True
    finally:
        result["cleanup"] = owned.close()["survivors"]
        for name in ("terminal.in", "terminal.out"):
            if (root / name).exists():
                shutil.copyfile(root / name, evidence / name)
        write_json(evidence / "result.json", result)
        shutil.rmtree(root)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pair", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--label", default="markdown")
    parser.add_argument("--remote", action="store_true")
    parser.add_argument("--inline-only", action="store_true", help="Run the real inline image checks only")
    parser.add_argument("--namespace-root", type=Path)
    parser.add_argument("--inside", action="store_true")
    args = parser.parse_args()
    pair, evidence = args.pair.resolve(strict=True), args.out.resolve()
    inline_only = ["--inline-only"] if args.inline_only else []
    if args.namespace_root:
        enter_namespace(args.namespace_root, [(evidence, True), (pair, False)], [
            str(Path(__file__).resolve()), "--inside", "--remote",
            "--pair", str(pair), "--out", str(evidence / "ssh"), "--label", args.label, *inline_only])
    if args.inside:
        if {name for _, name in socket.if_nameindex()} != {"lo"}:
            raise RuntimeError("Remote fixture is not offline")
        drop_namespace_capabilities()
    elif args.remote:
        evidence.mkdir(parents=True, mode=0o700, exist_ok=False)
        controller = evidence / "controller"
        controller.mkdir(mode=0o700)
        for name in ("markdown.py", "composer.py", "attachments.py", "capture.py", "provider.py", "runtime.py", "frame.py"):
            shutil.copyfile(Path(__file__).with_name(name), controller / name)
        supervise_namespace(evidence, controller / "markdown.py", [
            "--remote", "--pair", str(pair), "--out", str(evidence), "--label", args.label, *inline_only])
        return
    run(pair, evidence, args.label, remote=args.remote, inline_only=args.inline_only)


if __name__ == "__main__":
    main()
