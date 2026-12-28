#!/usr/bin/env python3
"""Focused Android attachment-download notification acceptance.

Run inside .#mobile-android-lab. Boots a fresh API 35 emulator in a private
network namespace, seeds one real file attachment via `channel_file_fixture`,
and uses real SSH to drive Save and observe MediaStore bytes and notifications.
No prebooted emulator, build tools, model service or physical device is used.

  python3 -I -B gui/transport-smoke/download.py \
    --pair target/debug --seeder target/debug/examples/channel_file_fixture \
    --apk target/gui-rune/android/bkpr-mobile-local-x86_64-debug.apk \
    --sdk "$BKPR_ANDROID_EMULATOR_SDK" --out target/smoke/android-download

Run once with --permission allow and once with --permission deny.
Use --move-before-tap or --remove-before-tap for a renamed or deleted file.
--mime application/x-bkpr-unhandled checks the unavailable-handler path.
"""

from __future__ import annotations

import argparse
import contextlib
import hashlib
import json
import os
from pathlib import Path
import re
import struct
import subprocess
import sys
import tempfile
import time
import zlib

sys.dont_write_bytecode = True
here = Path(__file__).resolve().parent
sys.path[:0] = [str(here), str(here.parents[1] / "scripts/showcase")]

from android import ACTIVITY, PACKAGE, AndroidLab
from android_prompts import SMALL_SCREEN, set_screen
from push import (
    background,
    boot_device,
    connect_host,
    foreground_control,
    install,
    native_xml,
    private_network,
    tap_native_element,
)
from push_host import Host, SESSION, WORKSPACE, ssh_connections
from run import private_env, require, wait_for
from runtime import OwnedProcesses, digest, native, write_json

SEED_MARKER = "Download fixture attachment"
STAMP = str(int(time.time() * 1000))


def make_png(path: Path, target_bytes: int) -> None:
    width, height = 64, 64
    rows = bytearray()
    for y in range(height):
        rows.append(0)
        for x in range(width):
            rows.extend(((x * 4) & 0xFF, (y * 4) & 0xFF, ((x + y) * 2) & 0xFF))

    def chunk(kind: bytes, data: bytes) -> bytes:
        return (struct.pack(">I", len(data)) + kind + data
                + struct.pack(">I", zlib.crc32(kind + data) & 0xFFFFFFFF))

    base = (b"\x89PNG\r\n\x1a\n"
            + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(bytes(rows), 9)))
    payload = max(0, target_bytes - len(base) - 12 - 12)
    with path.open("wb") as output:
        output.write(base)
        piece = b"\xa5" * (1024 * 1024)
        while payload > 0:
            count = min(payload, len(piece))
            output.write(chunk(b"bkPr", piece[:count]))
            payload -= count
        output.write(chunk(b"IEND", b""))


def make_file(path: Path, target_bytes: int) -> None:
    with path.open("wb") as output:
        block = bytes(range(256)) * 4096
        remaining = target_bytes
        while remaining > 0:
            count = min(remaining, len(block))
            output.write(block[:count])
            remaining -= count


def notification_records(lab: AndroidLab) -> list[str]:
    raw = lab.shell("read active notification records", "dumpsys", "notification", "--noredact")
    _, _, listing = raw.partition("Notification List:")
    active = listing.partition("\n  mMaxPackageEnqueueRate=")[0]
    return [record for record in re.split(r"(?m)(?=^\s*NotificationRecord\()", active)
            if re.search(r"\bpkg=" + re.escape(PACKAGE) + r"\b", record)]


def record_kind(record: str) -> str | None:
    header = record.splitlines()[0]
    if "tag=bkpr-attachment-progress:" in header:
        return "progress"
    if "tag=bkpr-attachment-complete:" in header:
        return "complete"
    return None


def record_flags(record: str) -> int | None:
    match = re.search(r"\bflags=0x([0-9a-fA-F]+)", record)
    return int(match.group(1), 16) if match else None


PROGRESS_PHASES = {"Downloading…", "Saving…"}


def record_identity(record: str) -> str | None:
    header = record.splitlines()[0]
    match = re.search(r"\btag=(bkpr-attachment-progress:\S+)", header)
    return match.group(1) if match else None


def record_phase(record: str) -> str | None:
    match = re.search(r"\bandroid\.text=(?:String\s*\()?([^\n)]*)", record)
    return match.group(1).strip() if match else None


def record_progress(record: str) -> tuple[int, int] | None:
    def number(names: tuple[str, ...]) -> int | None:
        for name in names:
            match = re.search(rf"\b{re.escape(name)}\s*=\s*(?:Integer\s*\()?\s*(\d+)", record)
            if match:
                return int(match.group(1))
        return None

    value = number(("android.progress", "progress"))
    maximum = number(("android.progressMax", "progressMax", "max"))
    if value is None or maximum is None:
        return None
    return value, maximum


def wait_permission(lab: AndroidLab, allow: bool, timeout: float = 45) -> dict:
    resource = "permission_allow_button" if allow else "permission_deny_button"

    def found():
        for node in native_xml(lab).iter("node"):
            if node.attrib.get("resource-id", "").endswith(":id/" + resource):
                return node.attrib
        return None

    element = wait_for(found, f"notification permission dialog ({allow})", timeout)
    tap_native_element(lab, element, f"answer notification permission {'allow' if allow else 'deny'}")
    return element


def tap_if_visible(lab: AndroidLab, label: str, *, timeout: float = 5, **kwargs) -> bool:
    try:
        control = foreground_control(lab, label, timeout=timeout, **kwargs)
    except TimeoutError:
        return False
    lab.tap(control)
    return True


def open_fixture_chat(lab: AndroidLab, receipt: dict) -> None:
    for attempt in range(24):
        if tap_if_visible(lab, "Open chat", timeout=2, beside=WORKSPACE):
            break
        if tap_if_visible(lab, "Open chat", timeout=1):
            break
        if tap_if_visible(lab, WORKSPACE, timeout=2):
            continue
        if tap_if_visible(lab, SESSION, timeout=2):
            continue
        time.sleep(1)
    else:
        raise RuntimeError("Could not reach the fixture workspace chat")
    foreground_control(lab, SEED_MARKER, save="android-fixture-chat", timeout=45, text_only=True)
    receipt["chat_open"] = True


def tap_save(lab: AndroidLab, receipt: dict) -> None:
    # A post's attachments start collapsed under their count.
    if not receipt.get("attachments_open"):
        lab.tap(foreground_control(lab, "Attachments", save="before-attachments", timeout=30))
        receipt["attachments_open"] = True
    control = foreground_control(lab, "Save file", save="before-save", timeout=30)
    lab.tap(control)
    receipt["save_tap_monotonic_ns"] = time.monotonic_ns()


def saved_rows(lab: AndroidLab, name: str) -> list[dict]:
    raw = lab.shell("query saved downloads", "content", "query",
                    "--uri", "content://media/external/downloads",
                    "--projection", "_id:_display_name:_size:relative_path")
    path = Path(name)
    duplicate = r"(?: \(\d+\))"
    display_name = re.compile(
        rf"{re.escape(name)}{duplicate}?|{re.escape(path.stem)}{duplicate}{re.escape(path.suffix)}")
    rows = []
    for line in raw.splitlines():
        if not line.startswith("Row:"):
            continue
        row = dict(re.findall(r"([_a-z]+)=([^,]+)", line))
        if "_id" in row and display_name.fullmatch(row.get("_display_name", "")):
            rows.append(row)
    return rows


def saved_file_digest(lab: AndroidLab, name: str) -> str | None:
    for path in (f"/sdcard/Download/{name}", f"/storage/emulated/0/Download/{name}"):
        try:
            data = lab.command("read saved download bytes", *lab.adb, "exec-out", "cat", path,
                               timeout=60)
        except (RuntimeError, subprocess.SubprocessError):
            continue
        if data:
            return hashlib.sha256(data).hexdigest()
    return None


def open_shade_tap(lab: AndroidLab, name: str, label: str) -> None:
    lab.shell("open Android notification shade", "cmd", "statusbar", "expand-notifications")

    def displayed():
        tree = native_xml(lab)
        for node in tree.iter("node"):
            attrs = node.attrib
            if (attrs.get("package") == "com.android.systemui"
                    and attrs.get("resource-id") == "android:id/title"
                    and attrs.get("text") == name):
                return attrs
        for node in tree.iter("node"):
            descendants = [child.attrib for child in node.iter("node")]
            if not any(name in child.get("text", "") for child in descendants):
                continue
            expand = [child for child in descendants
                      if child.get("resource-id", "").endswith(":id/expand_button")
                      and child.get("clickable") == "true"]
            if len(expand) == 1:
                tap_native_element(lab, expand[0], "expand grouped completion notifications")
                break
        return None

    node = wait_for(displayed, f"completion notification for {name} in shade", 30)
    lab.save(label + "-shade", lab.screenshot()[0])
    lab.shell("clear the private emulator's activity events", "logcat", "-b", "events", "-c")
    tap_native_element(lab, node, f"tap {label} completion notification")


def wait_viewer(lab: AndroidLab, expected: set[str], timeout: float = 25) -> dict:
    def viewer():
        focused = lab.focused_activity()
        if not focused or focused.startswith(PACKAGE + "/"):
            return None
        package = focused.split("/", 1)[0]
        packages = lab.shell("identify the viewer UID", "pm", "list", "packages", "-U", package)
        uid = re.search(rf"^package:{re.escape(package)} uid:(\d+)$", packages, re.MULTILINE)
        if not uid:
            return None
        opens = lab.shell("inspect MediaStore viewer reads", "logcat", "-d", "-s", "MediaProvider:I")
        for name in sorted(expected):
            if f"/Download/{name}. Uid: {uid.group(1)}" in opens:
                return {"focused": focused, "display_name": name}
        return None

    return wait_for(viewer, "system viewer reading the exact saved attachment", timeout)


def require_launcher(lab: AndroidLab, home: dict) -> None:
    wait_for(lambda: lab.focused_activity() == home["focused"]
             and lab.top_resumed_activity() == home["top_resumed"],
             "return to the launcher, not to the Bkpr task")


def no_app_landing(lab: AndroidLab, label: str) -> None:
    events = lab.shell("read activity launches and resumes after the tap",
                       "logcat", "-b", "events", "-d", "-s",
                       "wm_create_activity", "wm_resume_activity", "wm_on_resume_called")
    (lab.output / f"{label}-events.txt").write_text(events)
    require("BkprActivity" not in events, "The file tap started or resumed the Bkpr activity")
    require(not ssh_connections(), "The file tap opened a foreground SSH connection")


def completion_records(lab: AndroidLab) -> list[str]:
    return [record for record in notification_records(lab) if record_kind(record) == "complete"]


def view_and_return(lab: AndroidLab, filename: str, label: str, home: dict,
                    expected: dict[str, str], remaining: int) -> dict:
    open_shade_tap(lab, filename, label)
    viewer = wait_viewer(lab, set(expected))
    viewer["sha256"] = expected[viewer["display_name"]]

    def displayed():
        # make_png's red and green gradients distinguish the rendered image from Gallery chrome.
        png, frame, _ = lab.screenshot()
        x, y = frame.width // 2, frame.height // 2
        left, right = (frame.getpixel((x + offset, y))[0] for offset in (-16, 16))
        top, bottom = (frame.getpixel((x, y + offset))[1] for offset in (-16, 16))
        return png if right - left > 4 and bottom - top > 4 else None

    png = wait_for(displayed, "Gallery did not render the saved image", 25)
    viewer["screenshot"] = lab.save(label + "-viewer", png)
    tasks = lab.shell("read task assignment before Back", "dumpsys", "activity", "activities")
    (lab.output / f"{label}-tasks.txt").write_text(tasks)
    wait_for(lambda: len(completion_records(lab)) == remaining,
             f"exactly {remaining} remaining completion notifications")
    lab.key("BACK", focus=viewer["focused"])
    require_launcher(lab, home)
    no_app_landing(lab, label)
    return viewer


def progress_observed(lab: AndroidLab, deadline: float, expected_complete: int) -> dict:
    seen = []
    while time.monotonic() < deadline:
        records = notification_records(lab)
        progress = [record for record in records if record_kind(record) == "progress"]
        complete = [record for record in records if record_kind(record) == "complete"]
        snapshot = {"progress": [], "complete": len(complete)}
        for record in progress:
            info = {"flags": record_flags(record), "progress": record_progress(record),
                    "identity": record_identity(record), "phase": record_phase(record),
                    "raw": record[:2000]}
            snapshot["progress"].append(info)
        if snapshot["progress"] and (not seen or seen[-1]["progress"] != snapshot["progress"]):
            seen.append(snapshot)
        if len(complete) >= expected_complete:
            seen.append({**snapshot, "completion_seen": True})
            return {"samples": seen, "complete": len(complete)}
        time.sleep(0.08)
    return {"samples": seen, "complete": 0}


def install_fixture(lab: AndroidLab, apk: Path) -> dict:
    """Verify the foreground debug package using Android's installed package metadata."""
    identity = install(lab, apk, PACKAGE)
    state = lab.shell("read requested APK permissions", "dumpsys", "package", PACKAGE)
    requested = re.search(r"(?m)^[ \t]*requested permissions:\n((?:[ \t]+[\w.]+\n)+)", state)
    permissions = sorted(requested[1].split()) if requested else []
    require(permissions == ["android.permission.INTERNET", "android.permission.POST_NOTIFICATIONS",
                            "android.permission.WAKE_LOCK"], "APK does not request the exact foreground permissions")
    lab.shell("verify debuggable fixture package", "run-as", PACKAGE, "id")
    return identity | {"package": PACKAGE, "permissions": permissions}


def run_child(args, root: Path, receipt: dict) -> None:
    os.umask(0o077)
    network = private_network()
    receipt.update({
        "permission_mode": args.permission,
        "network": network,
        "network_namespace": network["namespace"],
        "mount_namespace": os.readlink("/proc/self/ns/mnt"),
    })
    owned = OwnedProcesses(private_env(root / "env"), args.out)
    host = None
    lab = None
    try:
        ca = root / "ca.pem"
        owned.command([native("openssl"), "req", "-x509", "-newkey", "rsa:2048", "-nodes",
                       "-days", "1", "-subj", "/CN=Bkpr download fixture", "-keyout", root / "ca.key",
                       "-out", ca])
        host = Host(args.pair, owned, root, ca, receipt)
        workspace, = (item for item in host.request(host.session_endpoint, "inspect")["registry"]["workspaces"]
                      if item["name"] == WORKSPACE)
        source = root / "fixture-source"
        mime = args.mime
        filename = f"bkpr-{STAMP}.png" if mime == "image/png" else f"bkpr-{STAMP}.bin"
        target = args.size_mib * 1024 * 1024
        if mime == "image/png":
            make_png(source, target)
        else:
            make_file(source, target)
        source_sha = digest(source)
        seeder = args.seeder or args.pair / "channel_file_fixture"
        require(seeder.is_file() and os.access(seeder, os.X_OK),
                f"channel_file_fixture seeder is missing or not executable: {seeder}")
        seeded = json.loads(owned.command([
            str(seeder), str(host.session_endpoint), SESSION, workspace["id"], str(source),
            filename, mime, f"{SEED_MARKER} {STAMP}",
        ], timeout=60).stdout)
        source_size = source.stat().st_size
        require(seeded["file"]["sha256"] == source_sha
                and int(seeded["attachment"]["byte_len"]) == source_size,
                "seeded file attachment descriptor did not match exact fixture bytes")
        receipt["seeded"] = {"attachment": seeded["attachment"], "source_sha256": source_sha,
                             "filename": filename, "mime": mime, "size": source_size,
                             "workspace": workspace["id"]}

        lab = boot_device(args, root, owned, args.out)
        receipt["android"] = lab.receipt
        if args.small_screen:
            set_screen(lab, SMALL_SCREEN)
        receipt["android"]["screen_pixels"] = lab.screenshot()[1].size
        receipt["android"]["apk"] = install_fixture(lab, args.apk)
        connect_host(lab, host, receipt, enable_session=True)
        open_fixture_chat(lab, receipt)
        tap_save(lab, receipt)
        permission = wait_permission(lab, args.permission == "allow")
        receipt["permission_dialog"] = permission
        wait_for(lambda: lab.focused_activity() == ACTIVITY, "Android returned to Bkpr", 20)
        rows = wait_for(lambda: (items := saved_rows(lab, filename)) or None,
                        "saved MediaStore download row", 35)
        receipt["media_rows"] = rows
        require(any(int(row.get("_size", "0")) == source_size for row in rows),
                "MediaStore row did not report the exact saved size")
        names = [row["_display_name"] for row in rows]
        digests = {name: saved_file_digest(lab, name) for name in names}
        receipt["saved_files"] = {"names": names, "digests": digests}
        require(source_sha in digests.values(), "saved file bytes did not match exact source")

        if args.permission == "deny":
            require(not any(record_kind(record) for record in notification_records(lab)),
                    "A download notification was posted after permission denial")
            # A later save must remain possible and truthful without prompting again.
            foreground_control(lab, SEED_MARKER, timeout=25, text_only=True)
            tap_save(lab, receipt)
            rows = wait_for(lambda: (items := saved_rows(lab, filename))
                            and len(items) >= 2 and items or None,
                            "second saved row after permission denial", 35)
            receipt["media_rows_after_denial"] = rows
            require(not any(record_kind(record) for record in notification_records(lab)),
                    "Denied notifications reappeared on a later save")
            require(not any(node.attrib.get("resource-id", "").endswith("permission_allow_button")
                            for node in native_xml(lab).iter("node")),
                    "Permission prompt was shown again after denial")
            digest_map = {row["_display_name"]: saved_file_digest(lab, row["_display_name"])
                          for row in rows}
            require(sum(1 for value in digest_map.values() if value == source_sha) >= 2,
                    "Denied notification permission blocked or corrupted saving")
            return

        def completed():
            seen = notification_records(lab)
            return seen if any(record_kind(record) == "complete" for record in seen) else None

        records = wait_for(completed, "completion notification after permission", 35)
        completion = next(record for record in records if record_kind(record) == "complete")
        require(not any(record_kind(record) == "progress" for record in records),
                "Progress notification remained after completion")
        flags = record_flags(completion)
        require(flags is not None and not flags & 0x2 and not flags & 0x20,
                f"Completion notification is not dismissible: flags={flags}")
        receipt["first_completion"] = {"flags": flags, "raw": completion[:3000]}

        if args.move_before_tap or args.remove_before_tap:
            row, = (row for row in rows if digests[row["_display_name"]] == source_sha)
            name = row["_display_name"]
            home = background(lab)
            if args.move_before_tap:
                moved = f"bkpr-{STAMP}-renamed.png"
                lab.shell("rename the exact saved fixture file", "mv",
                          f"/sdcard/Download/{name}", f"/sdcard/Download/{moved}")
                wait_for(lambda: any(item["_id"] == row["_id"] for item in saved_rows(lab, moved)),
                         "MediaStore kept the same published URI after rename")
                require(saved_file_digest(lab, moved) == source_sha, "Renaming changed the saved bytes")
                receipt["moved_tap"] = view_and_return(
                    lab, filename, "android-download-renamed", home, {moved: source_sha}, 0)
                return
            path = f"/sdcard/Download/{name}"
            lab.shell("delete the exact saved fixture file", "rm", path)
            lab.shell("verify the saved path was removed", "test", "!", "-e", path)
            label = "android-download-deleted"
            open_shade_tap(lab, filename, label)
            wait_for(lambda: not completion_records(lab), "deleted attachment notification retired")
            require_launcher(lab, home)
            no_app_landing(lab, label)
            receipt["deleted_tap"] = {"name": name, "focused": home["focused"]}
            return

        # Second transfer while the first completion notification persists:
        # permission is granted, so progress and independent completion must show.
        foreground_control(lab, SEED_MARKER, timeout=20, text_only=True)
        tap_save(lab, receipt)
        progress = progress_observed(lab, time.monotonic() + 50, 2)
        receipt["second_transfer"] = progress
        require(progress["complete"] >= 2, "Second transfer did not keep two completions")
        observed = [sample for sample in progress["samples"] if sample["progress"]]
        require(observed, "No Android progress notification was observed during the transfer")
        progress_infos = [info for sample in observed for info in sample["progress"]]
        identities = {info["identity"] for info in progress_infos}
        require(len(identities) == 1 and None not in identities,
                f"Expected one stable progress notification identity, got "
                f"{sorted(map(str, identities))}")
        phases = {info["phase"] for info in progress_infos}
        require(phases and phases <= PROGRESS_PHASES,
                f"Unexpected progress phase labels: {sorted(map(str, phases))}")
        percentages = [info["progress"][0] for info in progress_infos
                       if info["progress"] and info["progress"][1] == 100]
        require(any(0 < value < 100 for value in percentages)
                and percentages == sorted(percentages),
                f"Expected advancing Android progress, got {percentages}")
        rows = saved_rows(lab, filename)
        receipt["media_rows_second"] = rows
        require(len(rows) >= 2, "Second save did not allocate a distinct MediaStore row")
        names_now = [row["_display_name"] for row in rows]
        digests_second = {name: saved_file_digest(lab, name) for name in names_now}
        receipt["saved_files_second"] = digests_second
        require(sum(1 for value in digests_second.values() if value == source_sha) >= 2,
                "Second saved file did not match exact source bytes")

        home = background(lab)
        if mime == "image/png":
            exact = {name: sha for name, sha in digests_second.items() if sha == source_sha}
            viewer = view_and_return(lab, filename, "android-download-warm", home, exact, 1)
            receipt["viewer_first"] = viewer
            del exact[viewer["display_name"]]

            def ended() -> bool:
                # A force-stop would remove the notifications and invalidate the test.
                lab.shell("end the cached Bkpr process", "am", "kill", PACKAGE)
                return PACKAGE not in lab.shell("list process names", "ps", "-A", "-o", "NAME").split()

            wait_for(ended, "Android kept the cached Bkpr process")
            require(len(completion_records(lab)) == 1, "The cold tap no longer had a notification")
            receipt["viewer_second"] = view_and_return(
                lab, filename, "android-download-cold", home, exact, 0)
            lab.launch()
            wait_for(lambda: lab.focused_activity() == ACTIVITY, "explicit launcher entry opens Bkpr")
        else:
            label = "android-download-unhandled"
            open_shade_tap(lab, filename, label)
            require_launcher(lab, home)
            no_app_landing(lab, label)
            receipt["unhandled_tap"] = {
                "focused": home["focused"],
                "completions": len(completion_records(lab)),
                "screenshot": lab.save("android-unhandled-tap", lab.screenshot()[0]),
            }
            require(receipt["unhandled_tap"]["completions"] == 2,
                    "Unavailable handler dismissed the completion notification")
    except BaseException as error:
        receipt["failure"] = str(error)
        if lab is not None:
            with contextlib.suppress(RuntimeError, subprocess.SubprocessError):
                receipt["failure_screen"] = lab.save("last-android", lab.screenshot()[0])
        raise
    finally:
        if lab is not None:
            try:
                diagnostics = lab.command("collect Android diagnostics", *lab.adb, "logcat", "-d",
                                          "-v", "threadtime", timeout=20)
                (args.out / "android.log").write_bytes(diagnostics)
            except (OSError, RuntimeError, subprocess.SubprocessError):
                pass
        if host is not None:
            try:
                host.stop()
            except (RuntimeError, OSError, subprocess.SubprocessError):
                pass
        receipt["cleanup"] = owned.close()


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--pair", type=Path, required=True)
    parser.add_argument("--apk", type=Path, required=True)
    parser.add_argument("--seeder", type=Path, help="built channel_file_fixture (default: PAIR/channel_file_fixture)")
    parser.add_argument("--sdk", type=Path, required=True, help="emulator SDK from .#mobile-android-lab")
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--permission", choices=("allow", "deny"), default="allow")
    parser.add_argument("--mime", default="image/png")
    mutations = parser.add_mutually_exclusive_group()
    mutations.add_argument("--remove-before-tap", action="store_true",
                           help="delete the saved file before tapping its completion")
    mutations.add_argument("--move-before-tap", action="store_true",
                           help="rename the saved image before tapping its completion")
    parser.add_argument("--size-mib", type=int, default=24)
    parser.add_argument("--small-screen", action="store_true",
                        help="use 720×1440 pixels at 280 dpi for software graphics")
    parser.add_argument("--ocr", default="tesseract")
    parser.add_argument("--fixture-root", type=Path, help=argparse.SUPPRESS)
    args = parser.parse_args()
    if (args.remove_before_tap or args.move_before_tap) and args.permission != "allow":
        parser.error("file changes before tapping require --permission allow")
    if args.move_before_tap and args.mime != "image/png":
        parser.error("--move-before-tap requires --mime image/png")
    if not args.fixture_root:
        os.umask(0o077)
        args.pair = args.pair.resolve(strict=True)
        args.apk = args.apk.resolve(strict=True)
        require(args.pair.is_dir() and args.apk.is_file(), "expected frozen pair directory and APK")
        require(os.access("/dev/kvm", os.R_OK | os.W_OK), "Owned emulator requires KVM access")
        args.out.mkdir(mode=0o700, parents=True, exist_ok=False)
        with tempfile.TemporaryDirectory(prefix="bd-", dir="/tmp") as root:
            argv = [
                native("unshare"), "--map-current-user", "--keep-caps", "--mount",
                "--propagation", "private", "--net", "--pid", "--fork", "--kill-child=KILL",
                "--mount-proc", "--", sys.executable, "-I", "-B", __file__,
                *sys.argv[1:], "--out", str(args.out), "--fixture-root", root,
            ]
            result = subprocess.run(argv, timeout=900)
        path = args.out / "acceptance.json"
        receipt = json.loads(path.read_text()) if path.is_file() else {"passed": False}
        receipt["private_root_removed"] = not Path(root).exists()
        write_json(path, receipt)
        if result.returncode:
            raise SystemExit(result.returncode)
        print(path)
        return
    args.out.mkdir(mode=0o700, parents=True, exist_ok=True)
    root = args.fixture_root.resolve()
    require(root.is_dir() and not any(root.iterdir()), "Expected an empty owned fixture root")
    args.pair = args.pair.resolve(strict=True)
    args.apk = args.apk.resolve(strict=True)
    args.out = args.out.resolve()
    if args.seeder is not None:
        args.seeder = args.seeder.resolve(strict=True)
    args.sdk = args.sdk.resolve(strict=True)
    receipt: dict = {"passed": False}
    try:
        run_child(args, root, receipt)
    except BaseException:
        write_json(args.out / "acceptance.json", receipt)
        raise
    receipt["passed"] = True
    write_json(args.out / "acceptance.json", receipt)


if __name__ == "__main__":
    main()
