#!/usr/bin/env python3
r"""Exercise attachment MCP with two real managed Pi sessions and no external provider.

Run from the checkout with matching, prebuilt binaries:
  nix develop .#showcase --command python3 scripts/showcase/attachments.py \
      --bkpr target/debug/bkpr --bkprd target/debug/bkprd

Requires Linux non-root user/mount/network namespaces and peer PIDFD support.
Add --capture-channel to retain the normal #desk surface with Kitty and Xvfb.
"""
from __future__ import annotations

import argparse
import base64
from collections import Counter
from contextlib import ExitStack, suppress
import ctypes
from dataclasses import dataclass
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import shlex
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import time
import zlib

sys.dont_write_bytecode = True

from PIL import Image
from wcwidth import wcswidth

from capture import Host, Session, channel_body, native_process, objects, spawn_spec
from provider import ScriptedProvider, native_harness, prepare_pi_profile, sanitize
from runtime import (
    Changes, OwnedProcesses, digest, enter_namespace, native, private_environment,
    start_display, supervise_namespace, wait_path, write_json,
)

HERE = Path(__file__).resolve().parent
SESSION = "attachment-smoke"
WORKSPACE = "Artifact exchange"
ACTORS = ("sender", "receiver")
POSTS = {"sender": "Review artifacts from the sender.", "receiver": "Review artifacts from the receiver."}
BLUE, GOLD = (76, 177, 228), (243, 200, 101)
PNG_WIDTH, PNG_HEIGHT = 48, 32
PNG_TITLE = "\U000f021f preview.png"


def require(condition: bool, message: str) -> None:
    if not condition:
        raise RuntimeError(message)


def drop_namespace_capabilities() -> None:
    # Namespace setup needs privileges; the production path admission check must not have them.
    require(os.getuid() != 0, "Run attachment acceptance as an unprivileged Linux user")
    libc = ctypes.CDLL(None, use_errno=True)
    header = (ctypes.c_uint32 * 2)(0x20080522, 0)  # Linux capability ABI v3, calling thread.
    empty = (ctypes.c_uint32 * 6)()
    if libc.prctl(38, 1, 0, 0, 0) or libc.capset(header, empty):
        raise OSError(ctypes.get_errno(), "Could not drop fixture namespace capabilities")
    status = dict(line.split(":", 1) for line in Path("/proc/self/status").read_text().splitlines())
    require(all(int(status[key].strip(), 16) == 0 for key in ("CapEff", "CapPrm", "CapAmb")),
            "Fixture retains capabilities that could affect path permissions")


def pdf(marker: str) -> bytes:
    stream = f"BT /F1 14 Tf 12 30 Td ({marker}) Tj ET\n".encode()
    objects_ = [b"<< /Type /Catalog /Pages 2 0 R >>",
                b"<< /Type /Pages /Count 1 /Kids [3 0 R] >>",
                b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 72] /Contents 4 0 R "
                b"/Resources << /Font << /F1 5 0 R >> >> >>",
                f"<< /Length {len(stream)} >>\nstream\n".encode() + stream + b"endstream",
                b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>"]
    result = bytearray(b"%PDF-1.4\n")
    offsets = []
    for index, body in enumerate(objects_, 1):
        offsets.append(len(result))
        result.extend(f"{index} 0 obj\n".encode() + body + b"\nendobj\n")
    xref = len(result)
    result.extend(f"xref\n0 {len(offsets) + 1}\n0000000000 65535 f \n".encode())
    for offset in offsets:
        result.extend(f"{offset:010} 00000 n \n".encode())
    result.extend(f"trailer\n<< /Size {len(offsets) + 1} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n".encode())
    return bytes(result)


def png(marker: str) -> bytes:
    def chunk(kind: bytes, data: bytes) -> bytes:
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))

    first = b"\x00" + bytes(BLUE) * (PNG_WIDTH // 2) + bytes(GOLD) * (PNG_WIDTH // 2)
    second = b"\x00" + bytes(GOLD) * (PNG_WIDTH // 2) + bytes(BLUE) * (PNG_WIDTH // 2)
    return (b"\x89PNG\r\n\x1a\n"
            + chunk(b"IHDR", struct.pack(">IIBBBBB", PNG_WIDTH, PNG_HEIGHT, 8, 2, 0, 0, 0))
            + chunk(b"tEXt", b"Comment\x00" + marker.encode())
            + chunk(b"IDAT", zlib.compress(first * (PNG_HEIGHT // 2) + second * (PNG_HEIGHT // 2)))
            + chunk(b"IEND", b""))


@dataclass(frozen=True)
class Artifact:
    name: str
    mime: str
    data: bytes
    canary: str

    @property
    def sha256(self) -> str:
        return hashlib.sha256(self.data).hexdigest()


def artifacts() -> dict[str, tuple[Artifact, ...]]:
    markers = {kind: f"Private-{kind}-body-97X1V4QC" for kind in ("pdf", "png", "text", "opaque", "denied")}
    return {
        "sender": (Artifact("report.pdf", "application/pdf", pdf(markers["pdf"]), markers["pdf"]),
                   Artifact("opaque.bin", "application/octet-stream", b"\x00\xff\x80" + markers["opaque"].encode(),
                            markers["opaque"])),
        "receiver": (Artifact("preview.png", "image/png", png(markers["png"]), markers["png"]),
                     Artifact("résumé-東京.txt", "text/plain", f"Café, 東京\n{markers['text']}\n".encode(),
                              markers["text"])),
        "denied": (Artifact("denied.txt", "text/plain", markers["denied"].encode(), markers["denied"]),),
    }


def check_metadata_only(envelope: dict, fixtures: list[Artifact], tool: str) -> None:
    blocks = envelope.get("content")
    require(isinstance(blocks, list) and len(blocks) == 1 and blocks[0].get("type") == "text"
            and isinstance(envelope.get("structuredContent"), dict)
            and type(envelope.get("isError")) is bool,
            f"{tool} did not return the full metadata-only native MCP envelope")
    require(json.loads(blocks[0]["text"]) == envelope["structuredContent"],
            f"{tool} structured result differs from its model-visible text")
    forbidden_fields = {"bytes", "data", "base64", "blob", "file_bytes", "raw_bytes", "image_url"}
    for value in objects(envelope):
        require(not forbidden_fields.intersection(value), f"{tool} exposed file payload fields to the model")
    encoded = json.dumps(envelope, ensure_ascii=False, separators=(",", ":"))
    for artifact in fixtures:
        for canary in (artifact.canary, artifact.data.hex(), base64.b64encode(artifact.data).decode(),
                       base64.b64encode(artifact.canary.encode()).decode(),
                       json.dumps(list(artifact.data), separators=(",", ":"))):
            if canary in encoded:
                raise RuntimeError(f"{tool} exposed {artifact.name} contents to the model")


def verify_descriptor(descriptor: dict, artifact: Artifact, session_id: str, root: Path) -> Path:
    require(isinstance(descriptor.get("id"), str) and descriptor["id"],
            f"Missing attachment identity for {artifact.name}")
    require(descriptor["byte_len"] == len(artifact.data), f"Incorrect byte count for {artifact.name}")
    file = descriptor["file"]
    require(file["session_id"] == session_id and file["display_name"] == artifact.name
            and file["mime_type"].partition(";")[0] == artifact.mime and file["sha256"] == artifact.sha256
            and type(file["download_only"]) is bool, f"Incorrect named host-qualified metadata for {artifact.name}")
    path = Path(file["host_path"])
    require(path.is_absolute() and path.is_relative_to(root) and path.resolve(strict=True) == path,
            f"Attachment path for {artifact.name} is not a canonical path on the fixture host")
    return path


def exchange(session: Session, providers: dict[str, ScriptedProvider], dirs: dict[str, Path],
             bindings: dict, checksum: Path, results: dict) -> None:
    fixture_groups = artifacts()
    all_fixtures = [item for group in fixture_groups.values() for item in group]
    counts: Counter[tuple[str, str]] = Counter()

    def call(actor: str, name: str, args: dict | None = None, *, reject: bool = False) -> dict:
        counts[actor, name] += 1
        providers[actor].tool("pi", name, args, pi_envelope=True)
        envelope = providers[actor].wait_result("pi", name, counts[actor, name], timeout=30)
        check_metadata_only(envelope, all_fixtures, name)
        result = envelope["structuredContent"]
        require(envelope["isError"] is reject and (reject or result.get("ok") is not False),
                f"Unexpected MCP outcome for {actor}/{name}: {sanitize(result)}")
        return result

    for actor in ACTORS:
        who = call(actor, "whoami")
        require(who["attached"] and who["harness"] == "pi" and who["launch_id"] == bindings[actor]["launch_id"]
                and who["pane_id"] == bindings[actor]["pane_id"]
                and who["conversation"]["id"] == bindings[actor]["conversation"]["id"],
                f"MCP did not authenticate the actual {actor} Pi conversation")
        results[actor] = {"identity": who}
    listed = call("sender", "channel_list")
    channel = next(item for item in listed["channels"] if item["name"] == "#desk")
    channel_id = channel["id"]
    session_id = session.request("session_info")["session"]["session_id"]
    results["channel"] = channel

    blocked = dirs["sender"] / fixture_groups["denied"][0].name
    blocked.write_bytes(fixture_groups["denied"][0].data)
    blocked.chmod(0)
    try:
        with blocked.open("rb"):
            raise RuntimeError("chmod 000 source is readable; cannot establish permission denial")
    except PermissionError:
        pass
    denial = call("sender", "channel_upload", {"channel_id": channel_id, "path": str(blocked)}, reject=True)
    require("Permission denied" in denial.get("error", "") and denial.get("outcome_unknown") is False
            and denial.get("replayed") is False
            and not any("attachment" in item or "attachment_id" in item for item in objects(denial)),
            "Expected OS permission denial, with no attachment reference")
    require(call("sender", "channel_history", {"channel_id": channel_id})["messages"] == [],
            "Denied path must not produce a post")
    blocked.unlink()
    results["denied_source"] = {"kind": "OS EACCES, not harness sandbox denial", "result": denial,
                                "retried": False, "post_created": False, "fallback": False}

    for actor in ACTORS:
        require(results[actor]["identity"].get("session_id") == session_id,
                f"Authenticated {actor} identity did not match this local owning session")

    for sender, receiver in (ACTORS, ACTORS[::-1]):
        items = fixture_groups[sender]
        ids = []
        uploaded = []
        for artifact in items:
            source = dirs[sender] / artifact.name
            source.write_bytes(artifact.data)
            args = {"channel_id": channel_id, "path": str(source)}
            if not ids:
                args["transfer_key"] = f"smoke-{sender}"
            if artifact.mime == "image/png":
                args["alt_text"] = "Preview of the review"
            result = call(sender, "channel_upload", args)
            descriptor = result["attachment"]
            require(descriptor.get("alt_text") == args.get("alt_text"), "Attachment description changed")
            stored = verify_descriptor(descriptor, artifact, session_id, session.state)
            require(result["kind"] == "attachment_uploaded" and stored != source,
                    f"{artifact.name} was not staged as a separate snapshot")
            source.unlink()
            key = args.get("transfer_key", result["transfer_key"])
            status = call(sender, "channel_upload", {"channel_id": channel_id, "transfer_key": key})
            require(status.get("attachment") == descriptor, "Lost receipt could not be recovered without the source")
            ids.append(descriptor["id"])
            uploaded.append(descriptor)

        post = call(sender, "channel_post", {"channel_id": channel_id, "text": POSTS[sender],
                                             "attachments": ids, "idempotency_key": f"artifact-smoke-{sender}"})
        target = post["reply_target"]
        require(target["channel_id"] == channel_id and post["message"]["attachments"] == ids,
                f"{sender} post did not commit the exact staged attachments")
        page = call(receiver, "channel_read", {"channel_id": channel_id, "message_id": target["reply_to"]})
        exact_body = channel_body(page)
        require(page["reply_target"] == target and page["message"]["id"] == target["reply_to"]
                and page["message"]["author"] == post["message"]["author"]
                and page["message"]["author"]["kind"] == "agent"
                and page["message"]["attachments"] == ids and exact_body == POSTS[sender]
                and page["next_offset"] is None and page["attachments"] == uploaded,
                f"{receiver} did not receive the exact post and named attachment metadata")
        peer_session_id = results[receiver]["identity"]["session_id"]
        paths = [verify_descriptor(descriptor, artifact, peer_session_id, session.state)
                 for descriptor, artifact in zip(page["attachments"], items, strict=True)]
        # Resolve is separately checked below; native local use depends only on channel_read.
        providers[receiver].pi_bash(shlex.join([str(checksum), "--", *map(str, paths)]))
        stdout = providers[receiver].wait_result("pi", "bash", timeout=30)
        expected = [f"{artifact.sha256}  {path}" for artifact, path in zip(items, paths, strict=True)]
        require(stdout.splitlines() == expected,
                f"{receiver}'s native Bash could not use the received files directly; no fallback attempted")
        for descriptor in page["attachments"]:
            resolved = call(receiver, "channel_fetch", {"channel_id": channel_id, "attachment_id": descriptor["id"]})
            require(resolved == {"kind": "attachment_resolved", "attachment": descriptor},
                    "Pathless channel_fetch did not return only the existing verified attachment metadata")
        destination = dirs[receiver] / "explicit-copy"
        args = {"channel_id": channel_id, "attachment_id": ids[0], "path": str(destination)}
        saved = call(receiver, "channel_fetch", args)
        require(saved["attachment"] == uploaded[0] and digest(destination) == items[0].sha256,
                "Explicit fetch saved the wrong artifact")
        destination.write_bytes(b"local changes")
        call(receiver, "channel_fetch", args, reject=True)
        require(destination.read_bytes() == b"local changes", "Explicit fetch overwrote an existing destination")
        # Even restoring the mode changes the immutable snapshot's ctime.
        # Use a non-preview reference for this intentional loss of read authority.
        denied_path, denied_id = next((path, attachment_id)
                                      for item, path, attachment_id in zip(items, paths, ids, strict=True)
                                      if item.mime != "image/png")
        mode = denied_path.stat().st_mode & 0o777
        denied_path.chmod(0)
        try:
            command = shlex.join([str(checksum), "--", str(denied_path)])
            providers[receiver].pi_bash(f"if LC_ALL=C {command} 2>&1; then exit 1; fi")
            denial_text = providers[receiver].wait_result("pi", "bash", occurrence=2, timeout=30)
            require("Permission denied" in denial_text, "Native peer could still read the protected file")
            denied = call(receiver, "channel_fetch", {"channel_id": channel_id, "attachment_id": denied_id},
                          reject=True)
            require(denied.get("error") and denied.get("outcome_unknown") is False
                    and denied.get("replayed") is False and "attachment" not in denied,
                    "Inaccessible local reference returned an attachment or was replayed")
        finally:
            denied_path.chmod(mode)
        results[receiver]["denied_reference"] = {"native_read": denial_text, "resolve": denied}
        results[sender].update(post=post, peer_read=page, peer_local_sha256=stdout.splitlines())

    for provider in providers.values():
        provider.stop("pi", "Verified the peer attachments locally by checksum.")


def preview_samples(content: str, grid: dict, image: Image.Image) -> list[tuple[int, int]]:
    row, line = next((row, line) for row, line in enumerate(content.splitlines()) if PNG_TITLE in line)
    cw, x_margin = divmod(image.width, grid["columns"])
    ch, y_margin = divmod(image.height, grid["lines"])
    require(cw > 0 and ch > 0 and x_margin <= 1 and y_margin <= 1,
            f"Unexpected Kitty viewport for the checkerboard: {image.size}, {grid}")
    # In this full-width fixture the six-cell preview ends one cell before the header icon.
    title_col = wcswidth(line.partition(PNG_TITLE)[0])
    require(title_col >= 7 and row + 3 <= grid["lines"], "PNG card is clipped")
    slot_start, slot_end = (title_col - 7) * cw, (title_col - 1) * cw
    points = [
        (x, y)
        for y in range(row * ch, (row + 3) * ch)
        for x in range(slot_start, slot_end)
        if image.getpixel((x, y)) in (BLUE, GOLD)
    ]
    if not points:
        return []
    cols, rows = zip(*points, strict=True)
    left, top = min(cols), min(rows)
    width, height = max(cols) - left + 1, max(rows) - top + 1
    if width < 8 or height < 8 or abs(width * PNG_HEIGHT - height * PNG_WIDTH) > 2 * PNG_WIDTH:
        return []
    return [(left + width * i // 4, top + height * j // 4) for j in (1, 3) for i in (1, 3)]


def capture_channel(session: Session, owned: OwnedProcesses, root: Path) -> dict:
    tools = {name: native(name) for name in ("Xvfb", "kitty", "script", "xdotool", "import")}
    env, pair, evidence = owned.env, session.pair, owned.evidence
    env["DISPLAY"] = start_display(owned, tools)
    listen, transcript = root / "kitty", evidence / "channel.terminal"
    client = [pair / "bkpr", "--bkprd", pair / "bkprd", "--session", SESSION, "--clipboard", "deny"]
    terminal = owned.start("kitty", [tools["kitty"], "--config", "NONE", "--listen-on", f"unix:{listen}",
                                     "-o", "allow_remote_control=socket-only", "-o", "confirm_os_window_close=0",
                                     "-o", "remember_window_size=no", "-o", "hide_window_decorations=yes",
                                     "-o", "window_padding_width=0", "-o", "initial_window_width=140c",
                                     "-o", "initial_window_height=52c", "-o", f"font_family={env.get('SHOWCASE_FONT', 'monospace')}",
                                     tools["script"], "--quiet", "--return", "--flush", "--echo", "never",
                                     "--log-out", transcript, "--command", shlex.join(map(str, client))],
                           cwd=session.root)
    with suppress(FileExistsError):
        transcript.touch()
    wait_path(listen)

    def kitty(*args):
        return owned.command([tools["kitty"], "@", "--to", f"unix:{listen}", *args]).stdout.decode()

    def screen(predicate, label):
        with Changes([transcript]) as changes:
            def observe():
                require(terminal.poll() is None, "Kitty exited before the native channel surface was ready")
                content = kitty("get-text", "--extent", "screen")
                return content if predicate(content) else None
            return changes.until(observe, label, timeout=30)

    content = screen(lambda text: WORKSPACE in text, "Actual workspace sidebar label")
    row, line = next((row, line) for row, line in enumerate(content.splitlines()) if WORKSPACE in line)
    window = json.loads(kitty("ls"))[0]
    grid = window["tabs"][0]["windows"][0]
    window_id = window["platform_window_id"]
    geometry = dict(line.split("=", 1) for line in owned.command(
        [tools["xdotool"], "getwindowgeometry", "--shell", window_id]).stdout.decode().splitlines() if "=" in line)
    x = int((line.index(WORKSPACE) + len(WORKSPACE) / 2) * int(geometry["WIDTH"]) / grid["columns"])
    y = int((row + 0.5) * int(geometry["HEIGHT"]) / grid["lines"])
    owned.command([tools["xdotool"], "mousemove", "--window", window_id, x, y, "click", "1"])
    owned.command([tools["xdotool"], "mousemove", "--window", window_id,
                   int(geometry["WIDTH"]) * 3 // 4, int(geometry["HEIGHT"]) * 4 // 5])
    expected = ["#desk", PNG_TITLE, *POSTS.values(), *(item.name for actor in ACTORS for item in artifacts()[actor])]
    content = screen(lambda text: "Details" not in text and all(item in text for item in expected),
                     "Both posts and their named PDF and image cards on the actual #desk surface")
    require("channel-artifacts/" not in content and "local:/" not in content,
            "Managed attachment cards exposed a private snapshot path in history")
    text_path, image_path = evidence / "channel.txt", evidence / "channel.png"
    text_path.write_text(content, encoding="utf-8")
    # Kitty's text grid can be ready before its graphics are physically visible.
    with tempfile.TemporaryDirectory(dir=evidence) as samples:
        candidate = Path(samples) / image_path.name
        deadline = time.monotonic() + 15
        while (remaining := deadline - time.monotonic()) > 0:
            owned.command([tools["import"], "-window", window_id, candidate], timeout=remaining)
            with Image.open(candidate) as frame, frame.convert("RGB") as rgb:
                points = preview_samples(content, grid, rgb)
                if ([rgb.getpixel(point) for point in points] == [BLUE, GOLD, GOLD, BLUE]
                        and time.monotonic() < deadline):
                    break
            time.sleep(min(0.1, max(0.0, deadline - time.monotonic())))
        else:
            raise RuntimeError("PNG card did not present all four checkerboard quadrants")
        candidate.rename(image_path)
    kitty("send-text", "--", "\x02d")
    require(terminal.wait(timeout=30) == 0, "Native TUI did not detach cleanly")
    return {"both_posts_visible": True, "screen_sha256": digest(text_path), "frame_sha256": digest(image_path),
            "checkerboard_quadrants": points,
            "names_visible_without_hover": [artifact.name for actor in ACTORS for artifact in artifacts()[actor]
                                            if artifact.name in content],
            "scope": "Ordinary #desk rendering; inspect the framebuffer for #124 cards, not opener or hover proof."}


def run_inside(args) -> None:
    require({name for _, name in socket.if_nameindex()} == {"lo"}, "Expected only the private loopback interface")
    drop_namespace_capabilities()
    pair, evidence = args.evidence / "pair", args.evidence
    manifest = {"passed": False, "network_interfaces": ["lo"], "external_provider_calls": 0,
                "approvals_automated": False, "model": "Scripted loopback; native Pi performs every tool call",
                "pair": {}, "exchange": {}}
    root = Path(tempfile.mkdtemp(prefix="ba-", dir="/tmp"))
    owned = None
    try:
        with ExitStack() as exits:
            env = private_environment(root, dict(os.environ))
            pi, bash, checksum = native_harness("pi"), native("bash"), native("sha256sum")
            bin_dir = root / "bin"
            bin_dir.mkdir(mode=0o700)
            for name, path in {"pi": pi, "bkpr": pair / "bkpr", "bkprd": pair / "bkprd"}.items():
                (bin_dir / name).symlink_to(path)
            env.update(PATH=f"{bin_dir}:{env['PATH']}", SHELL=str(bash), PI_OFFLINE="1", PI_SKIP_VERSION_CHECK="1",
                       PI_TELEMETRY="0", PI_NO_TITLE="1")
            for name, path in {"pi": pi, "bkpr": pair / "bkpr", "bkprd": pair / "bkprd"}.items():
                version = subprocess.run([str(path), "--version"], env=env, capture_output=True, check=True, timeout=15)
                manifest["pair"][name] = {"version": version.stdout.decode().strip(), "sha256": digest(path)}
            owned = OwnedProcesses(env, evidence)
            providers = {actor: ScriptedProvider(evidence / actor) for actor in ACTORS}
            for provider in providers.values():
                exits.callback(provider.close)
            prepare_pi_profile(Path(env["HOME"]), {actor: provider.base_url for actor, provider in providers.items()},
                               default=ACTORS[0])
            dirs = {actor: root / actor for actor in ACTORS}
            for directory in dirs.values():
                directory.mkdir(mode=0o700)
            host = Host("attachments", env, pair, owned, root)
            session = Session(SESSION, host, root)
            exits.callback(host.stop)
            exits.callback(session.stop)
            session.start()

            def launch(actor: str) -> dict:
                return spawn_spec([pair / "bkpr", "run", "pi", "--model", f"{actor}/pi", "--thinking", "off", "--",
                                   f"Exercise local file exchange as the {actor}."], dirs[actor], env, f"Pi {actor}")

            session.request("workspace_create", name=WORKSPACE, initial=launch("sender"))
            snapshot = session.registry()
            workspace = snapshot["workspaces"][0]
            window = workspace["windows"][0]
            sender_pane = snapshot["panes"][0]["id"]
            session.request("pane_spawn", workspace_id=workspace["id"], window_id=window["id"],
                            expected_revision=window["revision"],
                            panes=[{"reference": "receiver", "spec": launch("receiver")}],
                            layout={"kind": "split", "axis": "horizontal", "ratio": 500,
                                    "first": {"kind": "existing", "pane_id": sender_pane},
                                    "second": {"kind": "new", "reference": "receiver"}})

            def ready(snapshot):
                bindings = {}
                for pane in snapshot["panes"]:
                    harness = pane.get("harness") or {}
                    managed = harness.get("managed") or {}
                    require(not managed.get("error"), f"Native Pi capture failed: {managed.get('error')}")
                    conversation = managed.get("conversation") or {}
                    if harness.get("kind") == "pi" and managed.get("launch_id") and conversation.get("id"):
                        require(conversation["source"] == "pi_extension", "Unexpected native binding source")
                        actor = "sender" if pane["id"] == sender_pane else "receiver"
                        bindings[actor] = {"pane_id": pane["id"], **managed, **native_process(pane, pi)}
                if len(bindings) == len(ACTORS):
                    for field in ("launch_id", "pane_id"):
                        require(len({binding[field] for binding in bindings.values()}) == len(ACTORS),
                                f"Native Pi bindings do not have distinct {field}")
                    require(bindings["sender"]["conversation"]["id"] != bindings["receiver"]["conversation"]["id"],
                            "Native Pi conversations are not distinct")
                    return bindings
                return None

            manifest["native_pi"] = session.wait(ready, "Two independently bound managed Pi conversations", timeout=45)
            exchange(session, providers, dirs, manifest["native_pi"], checksum, manifest["exchange"])
            if args.capture_channel:
                manifest["channel_surface"] = capture_channel(session, owned, root)
        manifest["passed"] = True
    except BaseException as error:
        manifest["failure"] = {"type": type(error).__name__, "message": str(error)}
        raise
    finally:
        try:
            if owned is not None:
                manifest["cleanup"] = owned.close()
        except Exception:
            manifest["passed"] = False
            raise
        finally:
            shutil.rmtree(root)
            write_json(evidence / "manifest.json", sanitize(manifest))


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--bkpr", type=Path, required=True, help="Verified prebuilt native client")
    parser.add_argument("--bkprd", type=Path, required=True, help="Matching verified prebuilt native daemon")
    parser.add_argument("--evidence", type=Path, help="New evidence directory (default: target/smoke/attachments-*)")
    parser.add_argument("--capture-channel", action="store_true", help="Capture the real #desk channel on Kitty")
    parser.add_argument("--namespace-root", type=Path, help=argparse.SUPPRESS)
    parser.add_argument("--inside", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
    if sys.platform != "linux" or os.getuid() == 0:
        parser.error("The acceptance fixture requires Linux and a non-root user")
    if args.namespace_root:
        switches = ["--bkpr", str(args.bkpr), "--bkprd", str(args.bkprd), "--evidence", str(args.evidence),
                    *(["--capture-channel"] if args.capture_channel else [])]
        enter_namespace(args.namespace_root, [(args.evidence, True)], [str(HERE / "attachments.py"), "--inside", *switches])
    if args.inside:
        run_inside(args)
        return
    binaries = {name: native(getattr(args, name)) for name in ("bkpr", "bkprd")}
    stamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%S%fZ")
    evidence = (args.evidence or Path("target/smoke") / f"attachments-{stamp}").resolve()
    evidence.mkdir(parents=True, mode=0o700, exist_ok=False)
    pair, controller = evidence / "pair", evidence / "controller"
    for directory in (pair, controller):
        directory.mkdir(mode=0o700)
    for name, source in binaries.items():
        path = pair / name
        shutil.copyfile(source, path)
        path.chmod(0o500)
        require(digest(path) == digest(source), f"{name} changed while freezing the prebuilt pair")
    for name in ("attachments.py", "capture.py", "provider.py", "runtime.py", "frame.py"):
        shutil.copyfile(HERE / name, controller / name)
        (controller / name).chmod(0o400)
    write_json(evidence / "invocation.json", {"argv": sys.argv, "cwd": str(Path.cwd()),
                                             "controller": {path.name: digest(path) for path in controller.iterdir()}})
    supervise_namespace(evidence, controller / "attachments.py",
                        ["--bkpr", str(pair / "bkpr"), "--bkprd", str(pair / "bkprd"), "--evidence", str(evidence),
                         *(["--capture-channel"] if args.capture_channel else [])])
    require(json.loads((evidence / "manifest.json").read_text())["passed"], "Native attachment acceptance failed")
    print(evidence)


if __name__ == "__main__":
    main()
