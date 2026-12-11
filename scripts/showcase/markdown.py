#!/usr/bin/env python3
"""Capture real channel Markdown in a private native daemon and Kitty display."""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import shutil
import sys
import tempfile

from PIL import Image

sys.dont_write_bytecode = True

from capture import PALETTE, Host, Session, spawn_spec
from composer import Surface, pasted_preview
from attachments import png
from runtime import OwnedProcesses, digest, native, private_environment, start_display, write_json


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


def run(pair: Path, evidence: Path, label: str) -> None:
    evidence.mkdir(parents=True, exist_ok=False)
    root = Path(tempfile.mkdtemp(prefix="bkm-", dir="/tmp"))
    env = private_environment(root, dict(os.environ))
    tools = {name: native(name) for name in ("kitty", "Xvfb", "bash", "script", "xdotool", "import")}
    env["SHELL"] = str(tools["bash"])
    owned = OwnedProcesses(env, evidence)
    host = Host("markdown", env, pair, owned, root)
    session = Session("markdown", host, root)
    result = {"label": label, "mode": "debug", "pair": {name: digest(pair / name) for name in ("bkpr", "bkprd")}, "passed": False}
    result["theme"] = {"name": "Catppuccin Mocha", "palette": PALETTE}
    result["code_source"] = CODE
    try:
        session.start()
        session.request("workspace_create", name="Markdown", initial=spawn_spec(
            [tools["bash"], "--noprofile", "--norc"], root, env, "Private shell"))
        env["DISPLAY"] = start_display(owned, tools)
        surface = Surface(owned, tools, root, [pair / "bkpr", "-s", "markdown", "--bkprd", pair / "bkprd", "--clipboard", "deny"],
                          palette=PALETTE)
        surface.click("Markdown")
        owned.command([tools["xdotool"], "mousemove", "1", "1"])
        surface.screen(lambda text: "#desk" in text and "Details" not in text, "Opened actual channel")
        for name, message in (("table", TABLE), ("code", CODE), ("constructs", CONSTRUCTS)):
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
                surface.rc("resize-os-window", "--action", "resize", "--unit", "cells", "--width", "140", "--height", "48")
        workspace = session.registry()["workspaces"][0]["id"]
        source = root / "illustration.png"
        source.write_bytes(png("markdown"))
        probe = native(pair / "markdown_fixture")
        seeded = owned.command([probe, session.endpoint, workspace, source])
        receipt = json.loads(seeded.stdout)
        surface.screen(lambda text: posted(text, "Illustration complete."), "Inline illustration post")
        result["illustration"] = receipt
        for mode in ("plain", "fancy"):
            presentation(surface, mode)
            for width in (140, 96):
                surface.rc("resize-os-window", "--action", "resize", "--unit", "cells",
                           "--width", str(width), "--height", "48")
                content = surface.screen(
                    lambda text: posted(text, "Illustration complete.") and
                    (("After illustration, before attachment cards." in text) == (width == 140)),
                    "Complete inline illustration after resize")
                lines = content.splitlines()
                before = next(i for i, line in enumerate(lines) if "Before illustration." in line)
                after = next(i for i, line in enumerate(lines) if "After illustration" in line)
                grid = json.loads(surface.rc("ls"))[0]["tabs"][0]["windows"][0]
                proof = pasted_preview(surface, content, rows=(before + 1, after, grid["lines"]))
                if proof["size_px"][0] < 100:
                    raise RuntimeError(f"Only a thumbnail appeared, not an inline illustration: {proof}")
                result[f"inline-{mode}-{width}"] = proof
                surface.capture(f"inline-{mode}-{width}")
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
    args = parser.parse_args()
    run(args.pair.resolve(strict=True), args.out.resolve(), args.label)


if __name__ == "__main__":
    main()
