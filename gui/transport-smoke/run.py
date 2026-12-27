#!/usr/bin/env python3
"""Smoke-test foreground SSH clients against a private native Bkpr.

Run from the checkout as a non-root user (Linux, Python 3.11+, OpenSSH,
and util-linux with unprivileged user/mount namespace support):

  python3 -I gui/transport-smoke/run.py --pair target/debug \
      --client gui/transport/target/debug/bkpr-foreground-transport \
      --out target/smoke/foreground-ssh

Pass --watch with a built bkpr-foreground-pane as --client to check live
Slint presentation, retained workspace and chat views, scroll-to-load, Kitty
image motion, window-close detach and independent saved remotes in Xvfb (Linux
only). Watch mode also needs xdotool, xwininfo, ImageMagick 7 (magick),
python-xlib and Pillow. Use --watch --remotes-only to isolate the remote chooser.

Pass --catalog with the built bkpr-foreground-transport CLI and a native
Bkpr v0.12.0 pair to check metadata-only discovery against the same private
OpenSSH fixture:

  python3 -I gui/transport-smoke/run.py --pair /path/to/bkpr-0.12.0/bin \
      --client gui/transport/target/debug/bkpr-foreground-transport \
      --catalog --out target/smoke/foreground-catalog

For the debug NativeActivity, use a private, prebooted bkpr-ci AVD on an
explicit nondefault ANDROID_ADB_SERVER_PORT (adb, aapt2, Pillow and English
Tesseract required):

  python3 -I gui/transport-smoke/run.py --pair target/debug \
      --android-apk PATH --serial emulator-5556 --android-keyboard software \
      --out target/smoke/android-ssh

For local runs, add --local-emulator and select a freshly booted bkpr-ci AVD
served by its own loopback-only ADB on unused ports. Both HOME and
ANDROID_USER_HOME must point to its private mode-0700 console home.
Use --android-keyboard to verify the guest configuration, not override it.
--android-terminal-only retains trust and pane lifecycle checks and omits chat.

The fixture freezes the supplied artifacts. Android generates its own SSH
signing key and only its public key leaves the emulator. Separate CLI
attachments seed and publish chat; the live reader must not mark it read.
The script installs and removes only the owned foreground package. Output
contains acceptance metadata and screenshots, never credentials.
On a host where sshd is outside PATH, pass --sshd /absolute/path/to/sshd.
"""

from __future__ import annotations

import argparse
import base64
from collections.abc import Callable
from contextlib import ExitStack, contextmanager
from dataclasses import dataclass
import errno
import fcntl
from functools import partial
import hashlib
import json
import os
from pathlib import Path
import pty
import pwd
import re
import select
import shutil
import signal
import socket
import stat
import struct
import subprocess
import sys
import tempfile
import termios
import time
import uuid

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scripts/showcase"))
sys.path.insert(0, str(Path(__file__).resolve().parent))

from android import ACTIVITY, SERIAL, AndroidLab
from channels import DIRECT_AGENT, DIRECT_TEXT, LATEST, NEXT, OLDEST, READING_ANCHOR, forward_until_post, history_fixture
from terminal import withhold_input_reply
from runtime import OwnedProcesses, digest, native, process_identity, write_json
from watch import ANCHOR_ROWS, CHANGING_ROWS, COLORS, GRAPHIC, NativeWindow

SESSION = "foreground-smoke"
WORKSPACE = "Transport fixture"
SECOND_SESSION = "alternate"
SECOND_WORKSPACE = "Lemon observatory"
WORKSPACE_ANCHOR = "Copper navigation"
WORKSPACE_BEFORE = "Amber ledger"
WORKSPACE_AFTER = "Silver ledger"
READING_WORKSPACES = "Reading workspaces"
REFRESHING_WORKSPACES = "Refreshing workspaces"
TITLE = "Daemon-owned SSH smoke pane"
MARKER = "BKPR FOREGROUND SSH SMOKE READY"
CHANGED_MARKER = "BKPR FOREGROUND SSH SMOKE CHANGED"
LIVE_FIRST = "Incoming willow note"
LIVE_SECOND = "Incoming spruce note"
LIVE_RETURN = "Welcome rowan note"
LIVE_REFOCUS = "Returning aspen note"
ANDROID_POSTS = ("Android amber quiet", "Android violet quiet")
TERMINAL_COMMANDS = ("echo amber command ran", "echo violet command ran")
TERMINAL_RESULTS = ("amber command ran", "violet command ran")
TERMINAL_EDGE = (201, 49, 225)
LIVE_AFTER_JUMP = "Following linden note"
LIVE_STATUS = "Live"
READ_ONLY_STATUS = "Read-only"
LOADING_OLDER = "Loading older messages…"
LOADING_CHAT = "Loading messages…"
EMPTY_TEAM = "No messages in #team yet"
RESYNCING_CHAT = "Resyncing cached messages…"
QUIET_CHAT = (LIVE_STATUS, LOADING_CHAT, RESYNCING_CHAT, READ_ONLY_STATUS, "Updates paused")
OBSOLETE_CHAT_CONTROLS = ("Older", "Refresh", "Newer messages")
SIZE = {"cols": 80, "rows": 24, "cell_width": 8, "cell_height": 16}
COMMAND_TIMEOUT = 10
SSH_TIMEOUT = 35
STOP_SIGNALS = (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)
FIXED_SSH_ARGV = {b"helper": ("__remote-helper", "--stdio"), b"list": ("list",)}
Observe = Callable[[subprocess.Popen, subprocess.Popen, float], None]

# The real OpenSSH server must not invoke the account's real login shell or NSS
# providers. Keep the UID but substitute fixture account data in a private mount
# namespace, then drop capability grants before launching OpenSSH.
ENTER_NAMESPACE = """
import ctypes
import os
import pwd
import sys

original, passwd, nss, empty, user, shell, setpriv, *command = sys.argv[1:]
if os.readlink('/proc/self/ns/mnt') == original or 0 in (os.getuid(), os.geteuid()):
    raise SystemExit('refusing SSH startup without an unprivileged private mount namespace')
mount = ctypes.CDLL(None, use_errno=True).mount
mounts = [(passwd, '/etc/passwd'), (nss, '/etc/nsswitch.conf')]
# glibc can ask nscd before reading the namespace-local NSS files.
cache_dirs = {os.path.realpath(path) for path in ('/var/run/nscd', '/run/nscd') if os.path.isdir(path)}
mounts.extend((empty, path) for path in cache_dirs)
for src, dst in mounts:
    if mount(os.fsencode(src), os.fsencode(os.path.realpath(dst)), None, 4096, None):  # MS_BIND
        raise OSError(ctypes.get_errno(), 'private SSH account bind mount', dst)
account = pwd.getpwnam(user)
if (account.pw_uid, account.pw_gid, account.pw_shell) != (os.getuid(), os.getgid(), shell):
    raise SystemExit('fixture account did not resolve with the private UID, GID and forced shell')
os.execv(setpriv, [setpriv, '--no-new-privs', '--ambient-caps=-all',
                   '--inh-caps=-all', '--bounding-set=-all', '--', *command])
"""

PANE = """
import base64
import json
import os
from pathlib import Path
import subprocess
import sys
import signal
import termios

if not all(os.isatty(fd) for fd in (0, 1, 2)):
    raise SystemExit('fixture pane has no PTY')

def publish_ready():
    ready = Path(sys.argv[1])
    ready.with_suffix('.tmp').write_text(str(os.getpid()))
    ready.with_suffix('.tmp').replace(ready)

if len(sys.argv) > 3:
    fifo, commands_log, config = sys.argv[3:]
    changing, anchor, colors, changed_marker, graphic, edge, commands, shell = json.loads(config)
    columns = os.get_terminal_size(0).columns
    tty = termios.tcgetattr(0)
    tty[3] &= ~termios.ECHO
    termios.tcsetattr(0, termios.TCSANOW, tty)

    def band(rows, color, marker=''):
        rgb = ';'.join(map(str, color))
        for row in rows:
            text = marker if row == rows[0] else ''
            print(f'\\x1b[{row + 1};1H\\x1b[48;2;{rgb}m{text:<{columns - 1}}\\x1b[0m', end='')

    image_id = graphic['id']
    placement = f"i={image_id},p={graphic['placement_id']},q=2"
    cell_cols, cell_rows = graphic['cells']
    side = graphic['source_side']

    def kitty(command):
        print(f'\\x1b_G{command}\\x1b\\\\', end='')

    def place(stage):
        col, row = graphic['anchors'][stage]
        print(f'\\x1b[{row + 1};{col + 1}H', end='')
        kitty(f'a=p,{placement},C=1,c={cell_cols},r={cell_rows},z=1')

    stage = 'before'
    def redraw(*_):
        global columns
        columns = os.get_terminal_size(0).columns
        print('\\x1b[2J', end='')
        band(anchor, colors['anchor'])
        band(changing, colors[stage], sys.argv[2] if stage == 'before' else changed_marker)
        band([0, os.get_terminal_size(0).lines - 1], edge)
        _, row = graphic['anchors']['before']
        band(range(row, row + cell_rows), graphic['background'])
        pixels = base64.b64encode(bytes(graphic['rgb']) * side ** 2).decode('ascii')
        kitty(f'a=t,f=24,s={side},v={side},i={image_id},q=2;{pixels}')
        place(stage)
        sys.stdout.flush()
    signal.signal(signal.SIGWINCH, redraw)
    with open(fifo, 'r+b', buffering=0) as advance:
        print('\\x1b[?25l', end='')
        band(anchor, colors['anchor'])
        band(changing, colors['before'], sys.argv[2])
        band([0, os.get_terminal_size(0).lines - 1], edge)
        _, graphic_row = graphic['anchors']['before']
        band(range(graphic_row, graphic_row + cell_rows), graphic['background'])
        pixels = base64.b64encode(bytes(graphic['rgb']) * side ** 2).decode('ascii')
        kitty(f'a=t,f=24,s={side},v={side},i={image_id},q=2;{pixels}')
        place('before')
        sys.stdout.flush()
        publish_ready()
        if advance.read(1) != b'!':
            raise SystemExit('invalid off-band fixture signal')
        stage = 'after'
        band(changing, colors['after'], changed_marker)
        # Lowercase i deletes only the placement, not the retained image pixels.
        kitty(f'a=d,d=i,{placement}')
        place('after')
        sys.stdout.flush()
    count = 0
    for line in sys.stdin:
        command = line.rstrip('\\n')
        with open(commands_log, 'a', encoding='utf-8') as ledger:
            print(json.dumps(command), file=ledger)
        if command in commands:
            result = subprocess.check_output([shell, '-c', command], text=True).rstrip('\\n')
            print(f'\\x1b[{14 + count};1H{result}', end='', flush=True)
            count += 1
    raise SystemExit
else:
    print(sys.argv[2], flush=True)
    publish_ready()
for _ in sys.stdin.buffer:
    pass
"""


def require(condition: object, message: str) -> None:
    if not condition:
        raise RuntimeError(message)


def unprivileged_native(command: str | Path) -> Path:
    path = native(command)
    require(os.access(path, os.X_OK), f"not executable: {path}")
    require(not path.stat().st_mode & (stat.S_ISUID | stat.S_ISGID), f"elevated executable: {path}")
    try:
        capabilities = os.getxattr(path, "security.capability")
    except OSError as error:
        if error.errno not in (errno.ENODATA, errno.ENOTSUP):
            raise
    else:
        require(not capabilities, f"file capabilities on executable: {path}")
    return path


def file_identity(value: os.stat_result) -> tuple[int, ...]:
    return value.st_dev, value.st_ino, value.st_size, value.st_mtime_ns, value.st_ctime_ns


def freeze(source: Path, destination: Path) -> Path:
    source = unprivileged_native(source.absolute())
    before = source.stat()
    shutil.copyfile(source, destination)
    after = source.stat()
    require(file_identity(before) == file_identity(after), f"executable changed while copying: {source}")
    destination.chmod(0o500)
    return unprivileged_native(destination)


def private_env(root: Path) -> dict[str, str]:
    root.mkdir(mode=0o700)
    env = {"PATH": str(root), "LANG": "C", "TERM": "xterm-256color"}
    for key, leaf in (("HOME", "h"), ("XDG_CONFIG_HOME", "c"), ("XDG_CACHE_HOME", "k"),
                      ("XDG_DATA_HOME", "d"), ("XDG_STATE_HOME", "s"), ("XDG_RUNTIME_DIR", "r"),
                      ("TMPDIR", "t")):
        directory = root / leaf
        directory.mkdir(mode=0o700)
        env[key] = str(directory)
    env["DBUS_SESSION_BUS_ADDRESS"] = f"unix:path={root}/no-bus"
    return env


def wait_for(predicate, label: str, timeout: float = COMMAND_TIMEOUT):
    deadline = time.monotonic() + timeout
    while True:
        if value := predicate():
            return value
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise TimeoutError(label)
        time.sleep(min(0.025, remaining))


def read_tail(path: Path) -> str:
    with path.open("rb") as stream:
        stream.seek(max(0, path.stat().st_size - 4000))
        return stream.read(4000).decode(errors="replace").strip()


def start_daemon(owned: OwnedProcesses, bkpr: Path, bkprd: Path, cwd: Path):
    endpoint = Path(owned.env["XDG_RUNTIME_DIR"]) / "bkpr/d"
    host_state = Path(owned.env["XDG_STATE_HOME"]) / "bkpr"
    endpoint.parent.mkdir(mode=0o700)
    host_state.mkdir(mode=0o700)
    daemon = owned.start("daemon", [bkprd, "--bkpr", bkpr, "--socket", endpoint,
                                    "--state-root", host_state, "--home", owned.env["HOME"],
                                    "--cwd", cwd], cwd=cwd, stdin=subprocess.DEVNULL)
    log = owned.evidence / "daemon.log"

    def ready():
        if daemon.poll() is not None:
            raise RuntimeError(f"private bkprd exited: {read_tail(log)}")
        for line in log.read_text().splitlines():
            try:
                value = json.loads(line)
            except ValueError:
                continue
            if isinstance(value, dict) and value.get("ready") is True and endpoint.is_socket():
                return value["version"]
        return None

    return daemon, endpoint, wait_for(ready, "private bkprd readiness")


def request(owned: OwnedProcesses, bkpr: Path, family: int, endpoint: Path, op: str, **fields):
    payload = json.dumps({"version": family, "op": op, **fields})
    result = owned.command([bkpr, "request", "--socket", endpoint, payload], timeout=COMMAND_TIMEOUT,
                           cwd=owned.evidence, stdin=subprocess.DEVNULL)
    reply = json.loads(result.stdout)
    require(reply.get("ok") is True, f"native {op} failed: {reply.get('error')}")
    return reply["result"]


def pane_watch_state(owned: OwnedProcesses, bkpr: Path, family: int, endpoint: Path, pane_id: str,
                     identity: dict, marker: str, view_count: int, stage: str, *,
                     input_enabled: bool = False, commands_sent: bool = False, controlled: bool = False,
                     query=None) -> dict | None:
    scene = (query or partial(request, owned, bkpr, family, endpoint))(
        "pane", pane_id=pane_id, request={"op": "inspect"})
    frame = scene["frame"]
    if frame is None:
        return None
    size = frame["size"] if controlled else SIZE
    row = frame["rows"][CHANGING_ROWS[0]]["cells"]
    if not "".join(cell["text"] for cell in row).startswith(marker):
        return None
    if not frame["placements"]:
        return None
    image, = frame["images"]
    placement, = frame["placements"]
    image_key = {key: image[key] for key in ("id", "generation")}
    require(image_key["id"] == GRAPHIC["id"] and scene["image_refs"] == [image_key]
            and (placement["image_id"], placement["generation"], placement["placement_id"])
            == (image_key["id"], image_key["generation"], GRAPHIC["placement_id"]),
            "native Kitty placement did not reference the exact fixture resource and placement ID")
    pixel_side = GRAPHIC["source_side"]
    pixels = base64.b64decode(image["pixels"], validate=True)
    require((image["width"], image["height"], image["format"]) == (pixel_side, pixel_side, "Rgb")
            and pixels == bytes(GRAPHIC["rgb"]) * pixel_side ** 2, "native Kitty resource pixels did not match")
    cell_cols, cell_rows = GRAPHIC["cells"]
    require((placement["col"], placement["row"]) == GRAPHIC["anchors"][stage]
            and (placement["offset_x"], placement["offset_y"]) == (0, 0)
            and (placement["width"], placement["height"])
            == (cell_cols * size["cell_width"], cell_rows * size["cell_height"]),
            "native Kitty placement did not match the fixture rectangle")
    for col, row in GRAPHIC["anchors"].values():
        require(all(cell["style"]["background"] == list(GRAPHIC["background"])
                    for line in frame["rows"][row:row + cell_rows]
                    for cell in line["cells"][col:col + cell_cols]),
                "native Kitty positions lacked the original underlying cell background")
    pid = identity["pid"]
    current = process_identity(pid)
    require(scene["pane_id"] == pane_id and scene["pid"] == pid and scene["lifecycle"] == "running"
            and current and current["birth"] == identity["birth"] and current["state"] not in ("Z", "X"),
            "native scene no longer belongs to the original live PTY process")
    require(frame["size"] == size and scene["revision"] > 0,
            "observer altered the canonical pane geometry or received no scene")
    fd = os.open(f"/proc/{pid}/fd/0", os.O_RDONLY | os.O_NONBLOCK | os.O_NOCTTY)
    try:
        rows, cols, px, py = struct.unpack("4H", fcntl.ioctl(fd, termios.TIOCGWINSZ, bytes(8)))
    finally:
        os.close(fd)
    require((rows, cols, px, py) == (size["rows"], size["cols"], size["cols"] * size["cell_width"], size["rows"] * size["cell_height"]), "kernel PTY does not match canonical geometry")
    views = scene["views"]
    require(len(views) == view_count, f"expected {view_count} retained view(s); found {len(views)}")
    for view in views:
        policy = view["spec"]
        require(policy["visible"] is True and not policy["clipboard"]
                and policy["interactive"] is (controlled and input_enabled), "unexpected foreground view capabilities")
        if input_enabled and not policy["input"]:
            return None
        require(policy["input"] is input_enabled, "foreground view unexpectedly acquired input authority")
    require((scene["size_owner"] is not None) is (controlled and input_enabled)
            and scene["clipboard"] is None and not scene["clipboard_pending"], "unexpected pane authority")
    if controlled and input_enabled:
        owner = scene["size_owner"]
        require(owner["size"] == size and any(view["id"] == owner["view_id"] and view["spec"]["size"] == size for view in views), "controlled grid did not converge to its view")
    writer = scene["writer"]
    require(writer and writer["queued_bytes"] == 0 and writer["active"] == 0
            and (commands_sent or not writer["receipts"]), "fixture PTY writer did not reach the expected idle state")
    return {"pane_id": pane_id, "pane_process": {"pid": pid, "birth": identity["birth"]},
            "size": frame["size"], "controlled": controlled, "pty_geometry": {"rows": rows, "cols": cols, "pixel_width": px, "pixel_height": py},
            "scene_revision": scene["revision"], "marker": marker, "views": views, "size_owner": scene["size_owner"],
            "lease_generation": scene["lease_generation"],
            "frame_sha256": hashlib.sha256(json.dumps(frame, sort_keys=True, separators=(",", ":")).encode()).hexdigest(),
            "clipboard_pending": scene["clipboard_pending"], "input_receipts": len(writer["receipts"]),
            "kitty": {"resource": {**image_key, "sha256": hashlib.sha256(pixels).hexdigest()},
                      "placement": placement}}


def same_image_pixels(before, after):
    return all(before["kitty"]["resource"][key] == after["kitty"]["resource"][key]
               for key in ("id", "sha256"))


def verify_pane_unchanged(before, after, phase):
    require(after is not None, f"canonical terminal content disappeared during {phase}")
    # The pane inspection revision is not a view lease or a frame-content identity.
    ignored = {"scene_revision"}
    if before.get("controlled"):
        ignored.update(("size", "pty_geometry", "size_owner", "lease_generation", "frame_sha256", "kitty", "views"))
        require([v["id"] for v in before["views"]] == [v["id"] for v in after["views"]], "sizing replaced the native view")
        require(same_image_pixels(before, after), "sizing replaced immutable image pixels")
    changed = {key: (value, after[key]) for key, value in before.items()
               if key not in ignored and value != after[key]}
    require(not changed, f"{phase} changed canonical pane fields: {changed}")


def tracked_process(owned: OwnedProcesses, process: subprocess.Popen, label: str) -> dict:
    identity = process_identity(process.pid)
    require(identity and owned.births.get(process.pid) == identity["birth"]
            and identity["state"] not in ("Z", "X"), f"{label} did not have a live owned process birth")
    return {"pid": process.pid, "birth": identity["birth"]}


def require_reaped(identity: dict, label: str) -> None:
    current = process_identity(identity["pid"])
    require(not current or current["birth"] != identity["birth"], f"{label} was not reaped")


def stable_inspect(inspect: dict, created: dict, cwd: Path, home: str, *, fixture_workspaces=(),
                   retired_fixture_panes=(), workspace_name=WORKSPACE) -> dict:
    registry = inspect["registry"]
    require(len(registry["workspaces"]) == len(fixture_workspaces) + 1,
            "unexpected number of native fixture workspaces")
    workspace, = (entry for entry in registry["workspaces"] if entry["id"] not in fixture_workspaces)
    panes = registry["panes"]
    retired = [item for item in panes if item["id"] in retired_fixture_panes]
    require(len(retired) == len(retired_fixture_panes)
            and all(item["status"] == "exited" and item["window_id"] is None for item in retired),
            "a temporary direct fixture pane retained a live window")
    pane, = (item for item in panes if item["id"] not in retired_fixture_panes)
    pane_id = created["pane_id"]
    # The daemon lists the workspace's own chat window beside the fixture pane's.
    window, = (entry for entry in workspace["windows"] if entry["id"] == pane["window_id"])
    require(workspace["id"] == created["workspace_id"] and workspace["name"] == workspace_name,
            "inspect did not return the fixture workspace")
    require(window["layout"] == {"kind": "leaf", "pane_id": pane_id},
            "inspect did not return the fixture pane as the window's only leaf")
    expected = {"id": pane_id, "workspace_id": workspace["id"], "window_id": window["id"],
                "title": TITLE, "cwd": str(cwd), "home": home, "status": "running",
                "exit_code": None, "isolated_environment": True}
    require({key: pane[key] for key in expected} == expected,
            "inspect did not return the expected live fixture pane metadata")
    return {"workspace": workspace, "pane": expected}


def prepare_ssh(owned: OwnedProcesses, tools: dict[str, Path], root: Path, handoff: Path | None,
                bkpr: Path, *, file_key: bool, catalog: bool, container: bool,
                device_public_key: bytes | None = None):
    require(handoff is not None or (container and device_public_key is not None),
            "direct SSH execution requires the private container and a device key")
    for path in ("/etc/ssh/sshrc", "/usr/local/etc/sshrc"):
        require(not os.path.lexists(path), f"refusing host-global {path}; use a disposable Linux host without it")
    key_names = ("host", "wrong-host", "client") if file_key else ("host", "wrong-host")
    for name in key_names:
        if name == "wrong-host" and handoff is None:
            continue
        owned.command([tools["ssh-keygen"], "-q", "-t", "ed25519", "-N", "", "-C", name,
                       "-f", root / name], timeout=COMMAND_TIMEOUT, cwd=root, stdin=subprocess.DEVNULL)

    user = "bkpr-fixture" if container else f"bkpr-{uuid.uuid4().hex[:12]}"
    audit = root / "helper-entered"
    shell = root / "forced-shell"
    executable = "'" + str(bkpr).replace("'", "'\\''") + "'"
    routes = FIXED_SSH_ARGV
    if handoff is None:
        routes = {**routes, b"notifications": ("__remote-notifications", "--stdio")}
    commands = {f"exec {executable} {' '.join(argv)}": route for route, argv in routes.items()
                if route == b"helper" or catalog}
    if file_key and catalog:
        # The released user console uses the same fixed helper without an `exec` prefix.
        commands[f"{executable} __remote-helper --stdio"] = b"helper"
    shell_body = f"""
import os
import sys

if sys.argv[1:] != ['-c', 'bkpr-fixture-helper']:
    raise SystemExit('only the fixed Bkpr fixture entrypoint is permitted')
# Treat the requested command as data, never as shell input.
route = {commands!r}.get(os.environ.get('SSH_ORIGINAL_COMMAND'))
if route is None:
    raise SystemExit('SSH original command is not on the Bkpr fixture allowlist')
"""
    if handoff is None:
        shell_body += f"""
argv = {str(bkpr)!r}, *{routes!r}[route]
os.chdir({owned.env['HOME']!r})
os.execve(argv[0], argv, {owned.env!r})
"""
    else:
        shell_body += f"""
from pathlib import Path
import socket

with Path({str(audit)!r}).open('xb') as entry:
    entry.write(route)
with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as bridge:
    bridge.settimeout({SSH_TIMEOUT})
    bridge.connect({str(handoff)!r})
    socket.send_fds(bridge, [route], [0, 1])
    bridge.settimeout(None)
    status = bridge.recv(1)
if not status:
    raise SystemExit('fixed helper supervisor closed without a status')
raise SystemExit(status[0])
"""
    shell.write_text(f"#!{tools['python']} -IS\n" + shell_body)
    shell.chmod(0o500)
    authorized = root / "authorized_keys"
    with authorized.open("wb") as keys:
        if file_key:
            keys.write(b"restrict " + (root / "client.pub").read_bytes())
        if device_public_key is not None:
            keys.write(b"restrict " + device_public_key + b"\n")
    sshd_config = root / "sshd_config"
    sshd_config.write_text(f"""HostKey {root / 'host'}
HostKeyAlgorithms ssh-ed25519
AuthorizedKeysFile {authorized}
StrictModes no
UsePAM no
AuthenticationMethods publickey
PasswordAuthentication no
KbdInteractiveAuthentication no
PermitRootLogin no
AllowUsers {user}
DisableForwarding yes
PermitTTY no
PermitUserRC no
PermitUserEnvironment no
UseDNS no
PrintMotd no
LoginGraceTime 12
ForceCommand bkpr-fixture-helper
LogLevel {'ERROR' if handoff is None else 'DEBUG1'}
""")
    server = [tools["sshd"], "-i", "-e", "-f", sshd_config]
    if container:
        account = pwd.getpwnam(user)
        home = Path("/tmp/bkpr-fixture-home")
        require(Path("/.dockerenv").is_file() and account.pw_uid == os.getuid() != 0
                and account.pw_gid == os.getgid() and account.pw_dir == str(home)
                and account.pw_shell == str(home / "login"),
                "expected the disposable container's dedicated SSH account")
        home.mkdir(mode=0o700)
        (home / "login").symlink_to(shell)
        command = server
    else:
        passwd = root / "passwd"
        passwd.write_text(f"{user}:fixture:{os.getuid()}:{os.getgid()}:Fixture:{owned.env['HOME']}:{shell}\n")
        nss = root / "nsswitch.conf"
        nss.write_text("passwd: files\ngroup: files\nshadow: files\nhosts: files\n")
        empty = root / "empty-nscd"
        empty.mkdir(mode=0o700)
        command = [tools["unshare"], "--map-current-user", "--mount", "--propagation", "private", "--keep-caps",
                   tools["python"], "-IS", "-c", ENTER_NAMESPACE, os.readlink("/proc/self/ns/mnt"), passwd,
                   nss, empty, user, shell, tools["setpriv"], *server]
    # Check the same account mapping, mounts and server config before connecting
    # a device. Preserve the setup error rather than racing a dead sshd's PID.
    owned.command([*command, "-t"], timeout=COMMAND_TIMEOUT, cwd=root, stdin=subprocess.DEVNULL)
    return user, audit, list(map(str, command))


@contextmanager
def forced_helper(owned: OwnedProcesses, listener: socket.socket, bkpr: Path, label: str,
                  deadline: float, abandoned: Callable[[], bool], *, hold_reply=None):
    # A one-ID namespace sees root-owned ancestors as overflow UID. Run the
    # fixed argv under the original UID mapping, passing only SSH stdio.
    def accept():
        try:
            return (listener.accept()[0],)
        except BlockingIOError:
            return (None,) if abandoned() else None

    conn, = wait_for(accept, "waiting for fixed SSH command", max(0, deadline - time.monotonic()))
    if conn is None:
        yield None
        return None
    with conn, ExitStack() as stack:
        conn.settimeout(max(0, deadline - time.monotonic()))
        pid, uid, gid = struct.unpack("3i", conn.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
        owned.discover()
        identity = process_identity(pid)
        require(uid == os.getuid() and gid == os.getgid()
                and identity and owned.births.get(pid) == identity["birth"],
                "fixed SSH command was not an owned fixture process")
        message, fds, flags, _ = socket.recv_fds(conn, max(map(len, FIXED_SSH_ARGV)), 2, socket.MSG_CMSG_CLOEXEC)
        try:
            argv = FIXED_SSH_ARGV.get(message)
            require(argv is not None and len(fds) == 2 and not flags & (socket.MSG_TRUNC | socket.MSG_CTRUNC),
                    "invalid fixed SSH descriptor handoff")
            for fd in fds:
                mode = os.fstat(fd).st_mode
                require(stat.S_ISFIFO(mode) or stat.S_ISSOCK(mode), "SSH handed off unrelated descriptors")
            if hold_reply is None:
                source, output = fds
            else:
                client, native = socket.socketpair()
                stack.enter_context(client)
                stack.enter_context(native)
                source = output = native
            with (owned.evidence / f"{label}-helper.stderr").open("xb") as err:
                helper = subprocess.Popen([bkpr, *argv], cwd=owned.env["HOME"],
                                          env=owned.env, start_new_session=True,
                                          stdin=source, stdout=output, stderr=err)
                owned.children.append((f"native-{message.decode('ascii')}", helper))
                owned.discover()
            if hold_reply is not None:
                native.close()
                hold_reply(*fds, client, helper, deadline)
                client.shutdown(socket.SHUT_RDWR)
        finally:
            for fd in fds:
                os.close(fd)
        yield conn, helper


def finish_helper(conn, helper, deadline):
    status = helper.wait(timeout=max(0, deadline - time.monotonic()))
    conn.sendall(bytes([status if status >= 0 else 128 - status]))
    return status


def run_forced_helper(owned, listener, bkpr, label, deadline, abandoned, observe):
    with forced_helper(owned, listener, bkpr, label, deadline, abandoned) as active:
        if active is None:
            return None
        conn, helper = active
        if observe is not None:
            observe(helper, deadline)
        return finish_helper(conn, helper, deadline)


def start_sshd(owned: OwnedProcesses, listener: socket.socket, server: list[str], label: str,
               log_path: Path, abandoned: Callable[[], None] | None = None) -> subprocess.Popen:
    def accept():
        try:
            conn, peer = listener.accept()
        except BlockingIOError:
            if abandoned is not None:
                abandoned()
            return None
        if peer[0] != "127.0.0.1":
            conn.close()
            raise RuntimeError("unexpected SSH peer outside loopback")
        return conn

    with wait_for(accept, f"{label} client connection") as conn, log_path.open("wb") as log:
        conn.setblocking(True)
        sshd = spawn_sshd(owned, conn, server, log)
        owned.children.append((f"{label}-sshd", sshd))
        owned.discover()
    return sshd


def spawn_sshd(owned: OwnedProcesses, conn: socket.socket, server: list[str], log) -> subprocess.Popen:
    # Inetd consumes the already-bound connection; only the controller can admit it.
    return subprocess.Popen(server, cwd=owned.env["HOME"], env=owned.env, start_new_session=True,
                            stdin=conn, stdout=conn, stderr=log)


def ssh_attempt(owned: OwnedProcesses, ssh_listener: socket.socket, server: list[str], argv: list,
                client_env: dict[str, str], label: str, *, bridge: tuple[socket.socket, Path] | None = None,
                observe: Observe | None = None, navigate: Callable[[subprocess.Popen, float], None] | None = None,
                source=subprocess.DEVNULL
                ) -> tuple[int, str, str, str, int | None]:
    stdout, stderr, ssh_log = (owned.evidence / f"{label}.{ext}" for ext in ("out", "err", "sshd"))
    deadline = time.monotonic() + SSH_TIMEOUT
    with stdout.open("wb") as out, stderr.open("wb") as err:
        client = subprocess.Popen(list(map(str, argv)), cwd=client_env["HOME"], env=client_env,
                                  start_new_session=True, stdin=source, stdout=out, stderr=err)
        owned.children.append((f"{label}-client", client))
        owned.discover()

    def client_alive():
        if client.poll() is not None:
            raise RuntimeError(f"{label} client exited before connecting: {read_tail(stderr)}")

    if navigate:
        navigate(client, time.monotonic() + 3 * SSH_TIMEOUT)
        deadline = time.monotonic() + SSH_TIMEOUT
    sshd = start_sshd(owned, ssh_listener, server, label, ssh_log, client_alive)
    try:
        helper_status = run_forced_helper(
            owned, *bridge, label, deadline, lambda: client.poll() is not None or sshd.poll() is not None,
            partial(observe, client) if observe else None,
        ) if bridge else None
        code = client.wait(timeout=max(0, deadline - time.monotonic()))
        sshd.wait(timeout=max(0, deadline - time.monotonic()))
    except subprocess.TimeoutExpired as error:
        raise RuntimeError(f"{label} exceeded its SSH deadline: {read_tail(stderr)}; {read_tail(ssh_log)}") from error
    except (OSError, RuntimeError) as error:
        if observe is None:
            raise
        raise RuntimeError(f"{label}: {error}; client: {read_tail(stderr)}; "
                           f"sshd: {read_tail(ssh_log)}") from error
    log = ssh_log.read_text(errors="replace")
    require("Remote protocol version" in log, f"{label}: native sshd did not start: {read_tail(ssh_log)}")
    return code, stdout.read_text(), stderr.read_text(), log, helper_status


def complete_ssh_request(owned, listener, bridge, sshd, bkpr, entry, label, route, deadline, *, key=""):
    entry.unlink(missing_ok=True)
    log_path = owned.evidence / f"{label}.sshd"
    server = start_sshd(owned, listener, sshd, label, log_path)
    status = run_forced_helper(owned, bridge, bkpr, label, deadline, lambda: server.poll() is not None, None)
    server.wait(timeout=max(0, deadline - time.monotonic()))
    require(status == 0 and entry.is_file() and entry.read_bytes() == route and accepted_key(log_path, key),
            f"{label} did not complete the exact authenticated native request")


def accepted_key(log: Path, fingerprint: str = "") -> bool:
    return any("Accepted publickey" in line and fingerprint in line
               for line in log.read_text(errors="replace").splitlines())


def exercise_catalog(owned: OwnedProcesses, listener: socket.socket, bridge: socket.socket, sshd: list[str],
                     bkpr: Path, client: Path, client_env: dict[str, str], ssh_root: Path, user: str,
                     entry: Path, session: dict, metadata: dict, owner_state: Callable[[], dict],
                     receipt: dict) -> None:
    config = ssh_root / "catalog.json"
    settings = {"address": f"127.0.0.1:{listener.getsockname()[1]}", "username": user,
                "remote_bkpr_bin": str(bkpr)}
    write_json(config, settings)
    pin = ssh_root / "host.pub"
    before = owner_state()

    def attempt(label, *args, config_path=config, host_key=pin):
        entry.unlink(missing_ok=True)
        argv = [client, "--config", config_path, "--host-key", host_key, "--identity", ssh_root / "client", *args]
        result = ssh_attempt(owned, listener, sshd, argv, client_env, label, bridge=(bridge, bkpr))
        require(not select.select([listener, bridge], [], [], 0)[0], f"{label} left an extra connection queued")
        return result

    def successful(label, route, *args):
        code, stdout, stderr, log, status = attempt(label, *args)
        require(code == 0 and status == 0 and "Accepted publickey" in log
                and entry.is_file() and entry.read_bytes() == route,
                f"{label} did not complete through the expected fixed command (exit {code}): {stderr.strip()}")
        return json.loads(stdout)

    code, stdout, stderr, log, status = attempt("catalog-wrong-pin", "--list-sessions",
                                                host_key=ssh_root / "wrong-host.pub")
    require(code > 0 and not stdout.strip() and "SSH host key pin mismatch" in stderr
            and status is None and not entry.exists()
            and "userauth-request" not in log and "Accepted publickey" not in log,
            "host discovery did not refuse the wrong host pin before authentication")
    receipt["wrong_pin"] = {"refused": True, "authenticated": False, "helper_entered": False}

    unlisted = ssh_root / "unlisted.json"
    write_json(unlisted, {**settings, "remote_bkpr_bin": str(bkpr.with_name("unlisted"))})
    code, stdout, _, log, status = attempt("catalog-unlisted", "--list-sessions", config_path=unlisted)
    require(code > 0 and not stdout.strip() and "Accepted publickey" in log
            and status is None and not entry.exists(),
            "an authenticated command outside the fixed SSH allowlist reached native execution")

    sessions = successful("catalog-sessions", b"list", "--list-sessions")
    expected = {key: session[key] for key in ("name", "session_id", "daemon_id")}
    require(sessions == [{**expected, "running": True}],
            "SSH host discovery did not return exactly the private session's projected catalog")
    selected, = sessions
    workspace = metadata["workspace"]
    window, = workspace["windows"]
    selection = ("--list-panes", selected["name"], "--expect-daemon-id", selected["daemon_id"])
    panes = successful("catalog-panes", b"helper", *selection, "--expect-session-id", selected["session_id"])
    require(panes == {"session": session, "workspaces": [{
        "workspace_id": workspace["id"], "workspace_name": workspace["name"], "panes": [{
            "window_id": window["id"], "window_name": window["name"],
            "pane_id": metadata["pane"]["id"], "title": metadata["pane"]["title"],
        }]}]}, "SSH workspace catalog did not return exactly the live fixture identities and metadata")

    wrong_session_id = str(uuid.UUID(int=uuid.UUID(selected["session_id"]).int ^ 1))
    code, stdout, stderr, log, status = attempt("catalog-wrong-session", *selection,
                                                "--expect-session-id", wrong_session_id)
    require(code > 0 and not stdout.strip() and "selected session identity changed" in stderr
            and "Accepted publickey" in log and status is not None
            and entry.is_file() and entry.read_bytes() == b"helper",
            f"wrong stable session ID was not specifically refused (exit {code}): {stderr.strip()}")
    require(owner_state() == before, "discovery changed the private owner or admitted a pane view")
    receipt["catalog"] = {"sessions": sessions, "panes": panes, "unlisted_command_refused": True,
                          "wrong_session_id_refused": True, "owner_unchanged": True, "owner": before}


def require_queued_ssh(listener: socket.socket, label: str) -> int:
    require(select.select([listener], [], [], COMMAND_TIMEOUT)[0], f"{label} did not queue an SSH connection")
    return time.monotonic_ns()


def exercise_workspace_return(listener, receipt, enter, back, scroll, observe, receive, rename):
    a_rows = (WORKSPACE, WORKSPACE_ANCHOR, WORKSPACE_BEFORE, WORKSPACE_AFTER)
    states = receipt["workspace_refresh"] = {}

    def open_session(tag, session):
        require(not select.select([listener], [], [], 0)[0], f"unsolicited SSH before {tag}")
        if states:
            home = observe(f"{tag}-home", "Manage sessions", bottom=True)
            scroll(home, session == SECOND_SESSION)
        activated = enter(tag, session)
        states[tag] = {
            "session_name": session, "tap_monotonic_ns": activated,
            "queued_monotonic_ns": require_queued_ssh(listener, tag),
        }

    def release(tag, held):
        state = states[tag]
        released = time.monotonic_ns()
        require(state["tap_monotonic_ns"] < state["queued_monotonic_ns"] < held["sampled_monotonic_ns"] < released,
                f"{tag} was not captured while SSH was held")
        require(select.select([listener], [], [], 0)[0], f"{tag} lost its held SSH connection")
        state.update(held=held, released_monotonic_ns=released)
        receive(tag)
        state["authenticated_request_completed_monotonic_ns"] = time.monotonic_ns()

    def compare(before, after, phase):
        require(before["text_bounds"] == after["text_bounds"],
                f"{phase} moved the workspace anchor: {before['text_bounds']} -> {after['text_bounds']}")

    open_session("workspace-first", SESSION)
    loading = observe("workspace-first-cold", READING_WORKSPACES, absent=(*a_rows, SECOND_WORKSPACE))
    release("workspace-first", loading)
    top = observe("workspace-first-top", WORKSPACE, absent=(WORKSPACE_ANCHOR, SECOND_WORKSPACE))
    scroll(top, True)
    anchor = observe("workspace-before-back", WORKSPACE_ANCHOR,
                     present=(WORKSPACE_BEFORE,), absent=(WORKSPACE, WORKSPACE_AFTER, SECOND_WORKSPACE))
    left = anchor["text_bounds"][0]
    back()

    open_session("workspace-warm", SESSION)
    states["rename"] = rename()
    before_reply = observe("workspace-warm-held", WORKSPACE_ANCHOR, text_left=left,
                           present=(WORKSPACE_BEFORE, REFRESHING_WORKSPACES),
                           absent=(WORKSPACE, WORKSPACE_AFTER, SECOND_WORKSPACE))
    compare(anchor, before_reply, "reopening the first workspace list")
    release("workspace-warm", before_reply)
    after_reply = observe("workspace-warm-updated", WORKSPACE_ANCHOR, text_left=left, present=(WORKSPACE_AFTER,),
                          absent=(WORKSPACE, WORKSPACE_BEFORE, SECOND_WORKSPACE, REFRESHING_WORKSPACES))
    compare(anchor, after_reply, "applying refreshed workspace metadata")
    back()

    open_session("workspace-other", SECOND_SESSION)
    cold = observe("workspace-other-cold", READING_WORKSPACES, absent=(*a_rows, SECOND_WORKSPACE))
    release("workspace-other", cold)
    other = observe("workspace-other-result", SECOND_WORKSPACE, absent=a_rows)
    back()

    open_session("workspace-original", SESSION)
    original = observe("workspace-original-held", WORKSPACE_ANCHOR, text_left=left,
                       present=(WORKSPACE_AFTER, REFRESHING_WORKSPACES),
                       absent=(WORKSPACE, WORKSPACE_BEFORE, SECOND_WORKSPACE))
    compare(after_reply, original, "returning from a different session")
    release("workspace-original", original)
    settled = observe("workspace-original-result", WORKSPACE_ANCHOR, text_left=left, present=(WORKSPACE_AFTER,),
                      absent=(WORKSPACE, WORKSPACE_BEFORE, SECOND_WORKSPACE, REFRESHING_WORKSPACES))
    compare(anchor, settled, "returning from a different session after refresh")
    back()

    open_session("workspace-other-revisit", SECOND_SESSION)
    retained = observe("workspace-other-held", SECOND_WORKSPACE, text_left=other["text_bounds"][0],
                       present=(REFRESHING_WORKSPACES,), absent=a_rows)
    compare(other, retained, "reopening the other workspace list")
    release("workspace-other-revisit", retained)
    back()

    open_session("workspace-for-chat", SESSION)
    final = observe("workspace-for-chat-held", WORKSPACE_ANCHOR, text_left=left,
                    present=(REFRESHING_WORKSPACES,), absent=(SECOND_WORKSPACE,))
    compare(anchor, final, "returning to the first list")
    release("workspace-for-chat", final)
    scroll(final, False)
    observe("workspace-back-at-top", WORKSPACE, absent=(WORKSPACE_ANCHOR, SECOND_WORKSPACE))


def require_quiet(listener: socket.socket | tuple[socket.socket, ...], receipt: dict, stage: str,
                  *, seconds: float = 2) -> None:
    # A connection queued before or during this observation is itself a failure.
    # Do not accept it or start another server just to test for autoreconnect.
    started = time.monotonic_ns()
    listeners = (listener,) if isinstance(listener, socket.socket) else listener
    require(not select.select(listeners, [], [], seconds)[0], f"unsolicited foreground SSH connection {stage}")
    receipt.setdefault("no_unsolicited_ssh", {})[stage] = {
        "started_monotonic_ns": started, "ended_monotonic_ns": time.monotonic_ns(),
    }


@contextmanager
def chat_subscription(owned, listener, bridge, sshd, bkpr, entry, receipt, label, *, key=""):
    entry.unlink(missing_ok=True)
    log = owned.evidence / f"{label}.sshd"
    server = start_sshd(owned, listener, sshd, label, log)
    state = receipt.setdefault("chat_subscriptions", {})[label] = {
        "sshd_process": tracked_process(owned, server, "chat sshd"),
    }
    deadline = time.monotonic() + SSH_TIMEOUT
    with forced_helper(owned, bridge, bkpr, label, deadline, lambda: server.poll() is not None) as active:
        require(active is not None and entry.is_file() and entry.read_bytes() == b"helper" and accepted_key(log, key),
                f"{label} did not authenticate and enter the fixed native SSH helper")
        conn, helper = active
        state["helper_process"] = tracked_process(owned, helper, "chat native helper")

        def require_live():
            require(helper.poll() is None and server.poll() is None, f"{label} stopped before the foreground action")

        require_live()
        yield require_live
        deadline = time.monotonic() + COMMAND_TIMEOUT
        state["helper_exit"] = finish_helper(conn, helper, deadline)
        state["sshd_exit"] = server.wait(timeout=max(0, deadline - time.monotonic()))
        require(state["helper_exit"] == 0, f"{label} did not detach cleanly")
        require_reaped(state["helper_process"], "chat native helper")
        require_reaped(state["sshd_process"], "chat sshd")
        state["reaped_monotonic_ns"] = time.monotonic_ns()


def publish_chat_post(listener, receipt, post, text):
    require(not select.select([listener], [], [], 0)[0], "unexpected SSH connection before fixture post")
    requested = time.monotonic_ns()
    message = post(text)
    published = receipt.setdefault("live_posts", {})[text] = {
        "id": message["id"], "sequence": message["sequence"],
        "requested_monotonic_ns": requested, "committed_monotonic_ns": time.monotonic_ns(),
    }
    return published


def require_chat_anchor(before, after, phase):
    require(before["text_bounds"][1] == after["text_bounds"][1],
            f"{phase} moved the scrolled-away viewport: {before['text_bounds']} -> {after['text_bounds']}")


def verify_loading_spinner(output, observe, loading):
    from PIL import Image

    left, top, _, height = loading["text_bounds"]
    # Crop the spinner beside the caption, excluding both the caption and transcript.
    crop = (max(0, left - 6 * height), max(0, top - height), left, top + 2 * height)

    def pixels(frame):
        with Image.open(output / frame["png"]) as image:
            return image.crop(crop).convert("RGB").tobytes()

    before = pixels(loading)
    for sample in range(1, 4):
        frame = observe(f"loading-older-motion-{sample}", LOADING_OLDER, absent=(OLDEST, "Refresh"))
        if frame["text_bounds"] == loading["text_bounds"] and pixels(frame) != before:
            return {"crop": crop, "before_png": loading["png"], "after_png": frame["png"]}
    raise RuntimeError("The older-history spinner did not visibly animate during the held request")


def exercise_scroll_history(listener, receipt, output, require_live, receive, observe, scroll, to_start, to_end):
    recent = observe("recent-history", LATEST, absent=(OLDEST, *OBSOLETE_CHAT_CONTROLS, *QUIET_CHAT), bottom=True)
    require_quiet(listener, receipt, "before scrolling for older messages")
    gestures = receipt["history_scroll_monotonic_ns"] = []
    for _ in range(16):
        require_live()
        gestures.append(scroll(recent))
        if select.select([listener], [], [], 0.15)[0]:
            break
    else:
        raise RuntimeError("Scrolling to the start did not request older history")

    # Keep the new socket queued so loading and its reading anchor are observable.
    spinner = observe("loading-older", LOADING_OLDER, absent=(OLDEST, "Refresh"))
    receipt["history_loading_spinner"] = verify_loading_spinner(output, observe, spinner)
    anchor = observe("older-anchor", READING_ANCHOR, absent=(OLDEST,))
    require(recent["sampled_monotonic_ns"] < gestures[0] <= gestures[-1] < spinner["sampled_monotonic_ns"],
            "older history did not enter its loading state after scrolling")
    receive("chat-older")
    require_live()
    held = observe("older-anchor-held", READING_ANCHOR, absent=(LOADING_OLDER, *OBSOLETE_CHAT_CONTROLS))
    require_chat_anchor(anchor, held, "prepending older messages")
    to_start()
    observe("older-history", OLDEST, absent=OBSOLETE_CHAT_CONTROLS)
    to_end()


def exercise_live_updates(listener, receipt, require_live, post, observe, to_start, go_latest):
    baseline = observe("live-before-update", LATEST, absent=(LIVE_FIRST,), bottom=True)
    require_live()
    first = publish_chat_post(listener, receipt, post, LIVE_FIRST)
    first_seen = observe("live-at-bottom", LIVE_FIRST, bottom=True)
    require(baseline["sampled_monotonic_ns"] < first["requested_monotonic_ns"]
            <= first["committed_monotonic_ns"] < first_seen["sampled_monotonic_ns"],
            "live post capture did not follow the original history and independent commit")

    to_start()
    anchor = observe("live-scrolled-away", NEXT, absent=(LIVE_SECOND,))
    require_live()
    second = publish_chat_post(listener, receipt, post, LIVE_SECOND)
    require(second["sequence"] == first["sequence"] + 1 and second["id"] != first["id"],
            "fixture did not independently commit two different incoming posts")
    require_quiet(listener, receipt, "after the second live post")
    held = observe("live-held-anchor", NEXT, absent=(LIVE_SECOND,))
    require(anchor["sampled_monotonic_ns"] < second["requested_monotonic_ns"]
            <= second["committed_monotonic_ns"] < held["sampled_monotonic_ns"],
            "held live post capture did not follow the independent commit")
    require_chat_anchor(anchor, held, "incoming post")
    go_latest(held)
    observe("live-after-end", LIVE_SECOND, bottom=True)
    require_live()


@contextmanager
def exercise_chat_tabs(listener, receipt, anchor, switched, tap_tab, observe, subscription):
    states = receipt["chat_tab_cache"] = {}
    desk_only = (READING_ANCHOR, OLDEST, LIVE_SECOND)

    def held(label, triggered, caption, **kwargs):
        queued = require_queued_ssh(listener, label)
        frame = observe(label, caption, **kwargs)
        release = time.monotonic_ns()
        require(triggered < queued < frame["sampled_monotonic_ns"] < release,
                f"{label} was not observed before the SSH watch was admitted")
        require(select.select([listener], [], [], 0)[0], f"{label} lost its held SSH watch")
        states[label] = {"tap_monotonic_ns": triggered, "queued_monotonic_ns": queued,
                         "held": frame, "released_monotonic_ns": release}
        return frame

    held("chat-team-cold", switched, LOADING_CHAT, absent=(*desk_only, EMPTY_TEAM))
    with subscription("chat-team-watch") as team:
        observe("chat-team-empty", EMPTY_TEAM, absent=(*desk_only, *QUIET_CHAT))
        team()
        switched = tap_tab("#desk", "chat-switch-to-desk")

    def desk_cached(label, trigger):
        cached = held(label, trigger, READING_ANCHOR, text_left=anchor["text_bounds"][0],
                      present=(RESYNCING_CHAT,), absent=(EMPTY_TEAM, OLDEST, LIVE_SECOND, *OBSOLETE_CHAT_CONTROLS))
        require_chat_anchor(anchor, cached, label)

    desk_cached("chat-desk-tab-held", switched)
    with subscription("chat-desk-tab-watch") as desk:
        restored = observe("chat-desk-tab-resynced", READING_ANCHOR, absent=(EMPTY_TEAM, *QUIET_CHAT),
                           text_left=anchor["text_bounds"][0])
        require_chat_anchor(anchor, restored, "desk tab resync")
        desk()
        switched = tap_tab("#team", "chat-switch-to-team-again")

    held("chat-team-tab-held", switched, EMPTY_TEAM, present=(RESYNCING_CHAT,), absent=desk_only)
    with subscription("chat-team-tab-watch") as team:
        observe("chat-team-tab-resynced", EMPTY_TEAM, absent=(*desk_only, *QUIET_CHAT))
        team()
        switched = tap_tab("#desk", "chat-switch-to-desk-again")

    desk_cached("chat-desk-second-tab-held", switched)
    with subscription("chat-desk-second-tab-watch") as desk:
        restored = observe("chat-desk-second-tab-resynced", READING_ANCHOR, absent=(EMPTY_TEAM, *QUIET_CHAT),
                           text_left=anchor["text_bounds"][0])
        require_chat_anchor(anchor, restored, "desk tab second resync")
        desk()
        yield desk


@contextmanager
def exercise_chat_return(label, listener, receipt, anchor, post, text, observe, refocus, subscription, to_end):
    require_quiet(listener, receipt, f"before {label}")
    incoming = publish_chat_post(listener, receipt, post, text)
    refocused = refocus()
    require(select.select([listener], [], [], COMMAND_TIMEOUT)[0], f"{label} did not start a new SSH watch")
    excluded = (text, *OBSOLETE_CHAT_CONTROLS)
    opening = observe(f"{label}-cached-opening", READING_ANCHOR, absent=excluded)
    cached = observe(f"{label}-cached-anchor", READING_ANCHOR, absent=excluded, text_left=anchor["text_bounds"][0])
    require(anchor["sampled_monotonic_ns"] < incoming["requested_monotonic_ns"]
            <= incoming["committed_monotonic_ns"] < refocused < cached["sampled_monotonic_ns"],
            f"{label} did not render the cached anchor before readmitting SSH")
    require_chat_anchor(anchor, cached, label)
    observe(f"{label}-resyncing-cache", RESYNCING_CHAT, absent=(text, LIVE_STATUS, *OBSOLETE_CHAT_CONTROLS))
    receipt.setdefault("chat_cache_returns", {})[label] = {
        "refocus_monotonic_ns": refocused, "opening_anchor_y": opening["text_bounds"][1],
    }

    with subscription(f"{label}-watch") as live:
        held = observe(f"{label}-resynced-anchor", READING_ANCHOR, absent=(text, *QUIET_CHAT))
        require_chat_anchor(anchor, held, f"{label} resync")
        to_end()
        observe(f"{label}-resynced-tail", text, bottom=True)
        live()
        yield live


def public_host_line(path: Path) -> str:
    return " ".join(path.read_text().split()[:2])


def exercise_android(owned: OwnedProcesses, android: AndroidLab, apk: Path, ssh_root: Path,
                     listener: socket.socket, bridge: socket.socket, sshd: list[str], bkpr: Path,
                     user: str, entry: Path, watch_state, observe_scenes, detached_state, chat,
                     rename_workspace, commands_log: Path) -> None:
    report = android.receipt

    def reject_wrong_pin(control):
        require_quiet(listener, report, "before enabling the wrong pin")
        tap = android.tap(control)
        log_path = owned.evidence / "android-wrong-pin.sshd"
        server = start_sshd(owned, listener, sshd, "android-wrong-pin", log_path)
        server_identity = tracked_process(owned, server, "Android sshd for wrong pin")
        code = server.wait(timeout=COMMAND_TIMEOUT)
        require_reaped(server_identity, "Android sshd for wrong pin")
        relay = log_path.read_text(errors="replace")
        require("Remote protocol version" in relay and "userauth-request" not in relay
                and "Accepted publickey" not in relay and not entry.exists()
                and not select.select([bridge], [], [], 0)[0],
                "Android's wrong pin did not close the SSH connection before authentication and helper entry")
        receipt = android.capture("android-wrong-pin", "Connection failed", time.monotonic() + COMMAND_TIMEOUT,
                                  row=True, message="ssh host key pin mismatch")
        report["wrong_pin"] = {**receipt, "tap_monotonic_ns": tap, "sshd_process": server_identity,
                               "sshd_exit": code, "refused": True, "authenticated": False, "helper_entered": False}
        require_quiet(listener, report, "after the terminal pin error")

    def find(label, text, *, row=True, **kwargs):
        report[label] = image = android.capture(label, text, time.monotonic() + COMMAND_TIMEOUT, row=row, **kwargs)
        return image

    def receive(label, route=b"helper"):
        complete_ssh_request(owned, listener, bridge, sshd, bkpr, entry, label, route,
                             time.monotonic() + SSH_TIMEOUT, key=device_fingerprint)

    def request_from(control, step, route=b"helper"):
        triggered = android.tap(control)
        receive(step, route)
        report.setdefault("ssh_requests", {})[step] = {"tap_monotonic_ns": triggered, "route": route.decode("ascii")}

    def open_session(label: str) -> None:
        session = find(label + "-attached-session", SESSION, present=("Manage sessions",))
        request_from(session["control"], label + "-workspace")

    def discover(label, control, *, prove_cache=False):
        request_from(control, label + "-list", b"list")
        for name in (SESSION, SECOND_SESSION) if prove_cache else (SESSION,):
            manage = find(f"{label}-host-{name}", name)
            android.tap(manage["control"])
        if android.keyboard_visible():
            android.key("BACK")
            wait_for(lambda: not android.keyboard_visible(), "Android keyboard dismissal")
        android.key("BACK")
        find(label + "-sessions", "Manage sessions", row=False)
        receive(label + "-home-summary")
        if prove_cache:
            receive(label + "-home-secondary-summary")

            def enter(tag, name):
                session = find(f"{tag}-session", name, present=("Manage sessions",))
                return android.tap(session["control"])

            def scroll(frame, toward_end):
                width, height = frame["size"]
                high, low = (width // 2, height // 4), (width // 2, height * 3 // 4)
                start, end = (low, high) if toward_end else (high, low)
                for _ in range(3):
                    android.swipe("scroll workspace catalog", start, end)

            exercise_workspace_return(listener, report, enter, lambda: android.key("BACK"),
                                      scroll, observe_message, receive, rename_workspace)
            return
        open_session(label)

    def read_chat():
        from PIL import Image, ImageChops

        composer_label = "Message #desk"

        def receive_older(label):
            receive(f"android-{label}")

        def scroll_older(frame):
            width, height = frame["size"]
            return android.swipe("scroll chat toward older messages",
                                 (width // 2, height * 2 // 5), (width // 2, height * 4 // 5))

        def to_start():
            android.key("MOVE_HOME")

        def to_end():
            android.key("MOVE_END")

        def tap_tab(tab, label):
            return android.tap(find(f"android-{label}", tab)["control"])

        def jump_to_latest(_held):
            scale = android.display_scale()
            rail = observe_message("top-bleed-before", "#desk", absent=QUIET_CHAT)
            for _ in range(3):
                android.key("DPAD_DOWN")
            moved = observe_message("top-bleed-after", "#desk", absent=QUIET_CHAT)
            require(rail["text_bounds"] == moved["text_bounds"], "scroll moved the floating channel rail")
            _, y, _, height = rail["text_bounds"]
            clip = tuple(round(value) for value in (16 * scale, y - 10 * scale, 88 * scale, y + height + 12 * scale))
            with (Image.open(android.output / rail["png"]) as before,
                  Image.open(android.output / moved["png"]) as after):
                difference = ImageChops.difference(before.crop(clip).convert("RGB"), after.crop(clip).convert("RGB"))
            require(difference.getbbox(), "message pixels did not scroll through the floating chat control band")
            report["chat_full_bleed"] = {"crop": clip, "difference_bounds": difference.getbbox(),
                                         "before_png": rail["png"], "after_png": moved["png"]}
            composer = observe_message("chat-jump-offered", composer_label, bottom=True,
                                       absent=(LIVE_SECOND, *OBSOLETE_CHAT_CONTROLS))
            report["chat_jump"] = android.tap_chat_jump(composer, scale)

        def hold_anchor(label, away_from):
            to_start()
            for _ in range(3):
                android.key("DPAD_DOWN")
            return observe_message(label, READING_ANCHOR, absent=(OLDEST, away_from))

        chat = find("android-open-chat", "Open chat", beside=WORKSPACE)
        request_from(chat["control"], "android-channels")
        with subscription("android-chat-live") as live:
            observe_message("chat-cold-at-latest", LATEST, bottom=True, absent=(OLDEST, READING_ANCHOR, *QUIET_CHAT),
                            present=(composer_label,))
            exercise_scroll_history(listener, report, android.output, live, receive_older, observe_message,
                                    scroll_older, to_start, to_end)
            exercise_live_updates(listener, report, live, post, observe_message, to_start, jump_to_latest)
            incoming = publish_chat_post(listener, report, post, LIVE_AFTER_JUMP)
            followed = observe_message("chat-follow-after-jump", LIVE_AFTER_JUMP, bottom=True,
                                       present=(composer_label,), absent=QUIET_CHAT)
            require(report["chat_jump"]["tap_monotonic_ns"] < report["android-live-after-end"]["sampled_monotonic_ns"]
                    < incoming["requested_monotonic_ns"] <= incoming["committed_monotonic_ns"]
                    < followed["sampled_monotonic_ns"], "the chat did not jump to latest and follow a new live post")
            anchor = hold_anchor("chat-before-back", LIVE_AFTER_JUMP)
            live()
            switched = tap_tab("#team", "chat-switch-to-team")

        with exercise_chat_tabs(listener, report, anchor, switched, tap_tab, observe_message, subscription) as live:
            live()
            android.key("BACK")

        reopen = find("android-reopen-chat", "Open chat", beside=WORKSPACE)
        with exercise_chat_return("chat-reopen", listener, report, anchor, post, LIVE_RETURN,
                                  observe_message, lambda: android.tap(reopen["control"]), subscription, to_end) as live:
            shaded_anchor = hold_anchor("chat-before-shade", LIVE_RETURN)
            live()
            open_shade("chat_shade_focus")

        with exercise_chat_return("chat-refocus", listener, report, shaded_anchor, post, LIVE_REFOCUS,
                                  observe_message, close_shade, subscription, to_end) as live:
            background_anchor = hold_anchor("chat-before-app-switch", LIVE_REFOCUS)
            live()
            background("chat_home_focus")
        report["chat_background"] = android.save("android-chat-background", android.screenshot()[0])
        require_quiet(listener, report, "after chat was backgrounded")
        android.launch()
        require_queued_ssh(listener, "chat-resume-after-app-switch")
        cached = observe_message("chat-resume-cached", READING_ANCHOR, present=(RESYNCING_CHAT,))
        require_chat_anchor(background_anchor, cached, "switching back to the app")
        with subscription("chat-resume-after-app-switch") as live:
            restored = observe_message("chat-resume-synced", READING_ANCHOR, absent=QUIET_CHAT)
            require_chat_anchor(background_anchor, restored, "resync after switching apps")
            to_end()
            observe_message("chat-resume-tail", LIVE_REFOCUS, bottom=True)
            live()
            android.key("BACK")
        report["after_history"] = after_history = watch_state(MARKER, 0, "before")
        verify_pane_unchanged(report["before_attach"], after_history, "chat history")
        report["chat_reader"] = verify_chat()

    def write_chat():
        accepted_text, interrupted_text = ANDROID_POSTS
        desk_draft, _, composing_word = accepted_text.rpartition(" ")
        interrupted_draft = interrupted_text.rpartition(" ")[0]
        team_draft = "Unsent team draft"
        desk_hint, team_hint = "Message #desk", "Message #team"
        proof = report["chat_writer"] = {}
        scale = android.display_scale()

        def capture(label, text, **kwargs):
            return observe_message(f"post-{label}", text, **kwargs)

        def raised_composer(label, idle, text, latest):
            x, y, width, height = idle["text_bounds"]
            android.tap({**idle["control"], "tap": (x + width + round(14 * scale), y + height // 2)})
            wait_for(android.keyboard_visible, f"{label} visible IME")
            return capture(f"{label}-ime", text, present=(latest,),
                           text_above=idle["text_bounds"][1] - round(60 * scale))

        def type_draft(label, hint, text, latest):
            idle = capture(f"{label}-before-ime", hint, bottom=True)
            raised = raised_composer(label, idle, hint, latest)
            android.type_ime(raised, text + " ", scale)
            draft = capture(f"{label}-typed", text, present=(latest,), text_above=idle["text_bounds"][1])
            require(android.keyboard_visible(), "the IME closed while typing into the composer")
            proof[f"{label}_ime"] = {"closed": idle, "open": raised, "typed": draft}
            return draft

        def compose_final_word(label, draft, full_text, latest):
            base, _, word = full_text.rpartition(" ")
            require(word == composing_word, "expected the same composing word in both fixture posts")
            android.type_ime(draft, word, scale)
            # LatinIME uses reverse-video for the preedit; OCR reads its same word in the suggestion bar.
            return capture(f"{label}-composing", base, present=(word, latest),
                           text_above=draft["text_bounds"][1] + round(8 * scale))

        def hide_keyboard(label, marker, tab, *, absent=()):
            android.key("BACK")
            wait_for(lambda: not android.keyboard_visible(), f"{label} Back hides the IME")
            capture(label, marker.rpartition(" ")[0], present=(marker, tab), absent=(*absent, *QUIET_CHAT))

        def tap_tab(tab, label):
            return android.tap(capture(label, tab)["control"])

        android.tap(find("android-write-chat", "Open chat", beside=WORKSPACE)["control"])
        with subscription("android-post-desk-initial"):
            type_draft("desk", desk_hint, desk_draft, LIVE_REFOCUS)
            hide_keyboard("desk-first-back", desk_draft, "#desk", absent=(team_draft,))
            android.key("BACK")

        find("android-post-desk-second-back", "Open chat", beside=WORKSPACE)
        require_quiet(listener, report, "after both Android Back actions")
        android.tap(find("android-post-reopen", "Open chat", beside=WORKSPACE)["control"])
        with subscription("android-post-desk-reopened"):
            capture("desk-draft-reopened", desk_draft, absent=QUIET_CHAT, bottom=True)
            tap_tab("#team", "choose-team")
        with subscription("android-post-team-initial"):
            capture("team-empty", EMPTY_TEAM, absent=(desk_draft, *QUIET_CHAT))
            type_draft("team", team_hint, team_draft, EMPTY_TEAM)
            hide_keyboard("team-first-back", team_draft, "#team", absent=(desk_draft,))
            tap_tab("#desk", "choose-desk")
        with subscription("android-post-desk-tab"):
            capture("desk-draft-restored", desk_draft, absent=(team_draft, *QUIET_CHAT), bottom=True)
            tap_tab("#team", "choose-team-again")
        with subscription("android-post-team-return"):
            capture("team-draft-restored", "Unsent team", absent=(desk_draft, *QUIET_CHAT), present=(team_draft,))
            tap_tab("#desk", "choose-desk-again")
        with subscription("android-post-desk-send") as live:
            idle = capture("desk-ready-to-send", desk_draft, absent=QUIET_CHAT, bottom=True)
            draft = raised_composer("desk-send", idle, desk_draft, LIVE_REFOCUS)
            draft = compose_final_word("desk-send", draft, accepted_text, LIVE_REFOCUS)
            proof["accepted_tap_monotonic_ns"] = android.tap_composer_action(draft, scale, label="Send message")
            receive("android-submit-post")
            capture("accepted-status", "Message sent")
            rendered = capture("accepted-timeline", accepted_text, present=(desk_hint,), absent=QUIET_CHAT)
            android.require_single_line(rendered, accepted_text)
            proof["accepted"] = observe_post(accepted_text)
            require(proof["accepted"], "successful Android send did not durably commit")

            if android.keyboard_visible():
                android.key("BACK")
                wait_for(lambda: not android.keyboard_visible(), "hide IME before composing another post")
            draft = type_draft("interrupted", desk_hint, interrupted_draft, accepted_text)
            draft = compose_final_word("interrupted", draft, interrupted_text, accepted_text)
            label = "android-interrupt-post-after-commit"
            proof["interrupted_tap_monotonic_ns"] = android.tap_composer_action(draft, scale, label="Send message")
            entry.unlink(missing_ok=True)
            log = owned.evidence / f"{label}.sshd"
            server = start_sshd(owned, listener, sshd, label, log)
            server_identity = tracked_process(owned, server, "Android post sshd")

            def hold(source, output, client, helper, deadline):
                proof["interrupted_helper"] = tracked_process(owned, helper, "Android post native helper")
                require(entry.is_file() and entry.read_bytes() == b"helper" and accepted_key(log, device_fingerprint),
                        "the interrupted post did not enter the authenticated native helper")
                proof["interrupted_request_monotonic_ns"] = forward_until_post(
                    source, output, client, interrupted_text, deadline)
                proof["interrupted"] = wait_for(lambda: observe_post(interrupted_text), "durable interrupted post")
                require(select.select([client], [], [], COMMAND_TIMEOUT)[0], "no native reply to interrupt")
                withheld = client.recv(64 * 1024)
                require(withheld, "the native helper did not produce an unforwarded reply")
                proof["unforwarded_reply_bytes"] = len(withheld)
                proof["post_stream_interrupted_monotonic_ns"] = time.monotonic_ns()

            deadline = time.monotonic() + SSH_TIMEOUT
            with forced_helper(owned, bridge, bkpr, label, deadline, lambda: server.poll() is not None,
                               hold_reply=hold) as active:
                require(active is not None, "interrupted post did not open a native helper")
                conn, helper = active
                proof["interrupted_helper_exit"] = finish_helper(conn, helper, deadline)
            server.wait(timeout=max(0, deadline - time.monotonic()))
            require_reaped(proof["interrupted_helper"], "interrupted native helper")
            require_reaped(server_identity, "interrupted sshd")
            live()
            capture("delivery-unknown", "Delivery unconfirmed", present=("Not retried", "Discard draft"))
            require_quiet(listener, report, "after the Android post receipt was interrupted")
            discard = capture("discard-unknown-draft", "Discard draft")["control"]
            android.tap(discard)
            rendered = capture("interrupted-timeline", interrupted_text,
                               present=(desk_hint,), absent=("Delivery unconfirmed", *QUIET_CHAT))
            android.require_single_line(rendered, accepted_text)
            android.require_single_line(rendered, interrupted_text)
            if android.keyboard_visible():
                android.key("BACK")
                wait_for(lambda: not android.keyboard_visible(), "hide IME before leaving posted thread")
            tap_tab("DM:", "choose-direct")

        with subscription("android-post-direct") as live:
            capture("direct-live", READ_ONLY_STATUS, present=(DIRECT_TEXT,), absent=(LIVE_STATUS,))
            disabled = capture("direct-disabled-composer", "Message", bottom=True,
                               present=(DIRECT_TEXT, READ_ONLY_STATUS), absent=ANDROID_POSTS)
            proof["direct"] = {**direct, "composer": disabled,
                               "input_tap_monotonic_ns": android.tap(disabled["control"])}
            android.tap_composer_action(disabled, scale, label="Send message")
            require_quiet(listener, report, "after tapping disabled direct input and Send")
            require(not android.keyboard_visible(), "a direct thread exposed editable input")
            capture("direct-after-disabled-controls", DIRECT_TEXT, present=(READ_ONLY_STATUS,))
            live()
            android.key("BACK")

        find("android-post-final-back", "Open chat", beside=WORKSPACE)
        require_quiet(listener, report, "after leaving the interrupted Android thread")
        require(observe_post(accepted_text) == proof["accepted"]
                and observe_post(interrupted_text) == proof["interrupted"],
                "Android posting or interruption changed the durable message identities")
        proof["unread_unchanged"] = verify_chat()

    def subscription(label):
        return chat_subscription(owned, listener, bridge, sshd, bkpr, entry, report, label, key=device_fingerprint)

    def observe_message(label, text, *, absent=(), present=(), bottom=False, beside=None, text_left=None,
                        text_above=None):
        image = find(f"android-{label}", text, absent=absent, present=present, bottom=bottom,
                     beside=beside, text_left=text_left, text_above=text_above)
        image["text_bounds"] = image["control"]["text_bounds"]
        return image

    def choose_pane(label):
        workspace = find(label + "-workspace-card", WORKSPACE)
        android.tap(workspace["control"])
        return find(label + "-pane", TITLE)["control"]

    def connect(label, control, stop, observe):
        require_quiet(listener, report, f"before {label}")
        entry.unlink(missing_ok=True)
        attachment = report[label] = {"tap_monotonic_ns": time.monotonic_ns()}
        if callable(control):
            control()
        else:
            android.tap(control)
        log_path = owned.evidence / f"{label}.sshd"
        deadline = time.monotonic() + SSH_TIMEOUT
        server = start_sshd(owned, listener, sshd, label, log_path)
        attachment["sshd_process"] = tracked_process(owned, server, "Android sshd")

        def watch(helper, limit):
            attachment["helper_process"] = tracked_process(owned, helper, "Android native helper")
            require(entry.is_file() and entry.read_bytes() == b"helper"
                    and accepted_key(log_path, device_fingerprint),
                    f"{label} did not authenticate the device key and enter the fixed native SSH helper")
            attachment["authenticated"] = True
            observe(helper, limit)
            require(server.poll() is None and helper.poll() is None, f"{label} ended before the stop action")
            attachment["stop_monotonic_ns"] = time.monotonic_ns()
            stop()

        status = run_forced_helper(owned, bridge, bkpr, label, deadline, lambda: server.poll() is not None, watch)
        attachment["helper_exit"] = status
        attachment["sshd_exit"] = server.wait(timeout=max(0, deadline - time.monotonic()))
        require(status == 0, f"{label} did not cleanly close the fixed native SSH helper")
        require_reaped(attachment["helper_process"], "Android native helper")
        require_reaped(attachment["sshd_process"], "Android sshd")
        attachment["reaped_monotonic_ns"] = time.monotonic_ns()
        attachment["after_detach"] = detached_state()
        return attachment

    config = {"address": f"10.0.2.2:{listener.getsockname()[1]}", "username": user, "remote_bkpr_bin": str(bkpr)}

    def selected_workspace(label, *, message=None):
        return find(label, TITLE, message=message, present=(SESSION, WORKSPACE, "10.0.2.2"),
                    absent=("Type into pane",))

    def prove_input(control):
        from PIL import Image

        proof = report["terminal_input"] = {}
        label = "android-terminal-input"
        marker, stage = CHANGED_MARKER, "after"
        hardware = android.hardware_keyboard
        scale = android.display_scale()

        def capture(tag, field=None, *, result=None, keyboard=False):
            absent = ("Enable input", "Disable input") + (("Type into pane",) if hardware else ())
            frame = android.capture(f"{label}-{tag}", field, time.monotonic() + COMMAND_TIMEOUT,
                                    stage, row=True, bottom=not keyboard,
                                    message=result, absent=absent, ime_composer=keyboard)
            cell_height = android.grid["cell_height"]
            edges = (round(frame["grid_origin_y"] + cell_height / 2),
                     round(frame["grid_bottom_y"] - cell_height / 2))
            if field:
                _, y, _, _ = frame["control"]["text_bounds"]
                require(y >= frame["grid_bottom_y"], f"{tag}: composer overlapped the terminal")
            with Image.open(android.output / frame["png"]) as screenshot:
                rgb = screenshot.convert("RGB")
                for y in edges:
                    strip = rgb.crop((round(rgb.width * 0.02), y, rgb.width * 3 // 4, y + 1))
                    require(strip.getcolors(maxcolors=2) == [(strip.width, TERMINAL_EDGE)],
                            f"{tag}: keyboard or chrome covered a terminal edge row")
                header_text = android.screen_text(rgb.crop((0, 0, rgb.width, round(frame["grid_origin_y"]))))
            require(all(text in header_text for text in ("foregro", "transpor", "daemon")),
                    f"{tag}: incomplete terminal breadcrumb: {header_text!r}")
            require(android.keyboard_visible() is keyboard, f"{tag}: unexpected Android IME visibility")
            proof[tag] = {**frame, "header_text": header_text, "edge_rows_y": edges, "keyboard": keyboard}
            return proof[tag]

        def state(enabled, *, sent=False, views=1):
            current = wait_for(lambda: watch_state(marker, views, stage, input_enabled=enabled, commands_sent=sent),
                               "exact native terminal view policy")
            for key in ("pane_id", "pane_process"):
                require(current[key] == report["before_attach"][key], f"terminal input changed {key}")
            return current

        def ledger():
            return tuple(map(json.loads, commands_log.read_text().splitlines())) if commands_log.is_file() else ()

        def open_ime(frame, label):
            android.tap(frame["control"])
            wait_for(android.keyboard_visible, "terminal composer IME")
            return capture(label, "into pane", keyboard=True)

        def enter_command(index, composer, arm=None):
            previous = TERMINAL_COMMANDS[:index]
            command = TERMINAL_COMMANDS[index]
            if hardware:
                android.type_hardware(command + ("x" if index == 0 else ""))
                if index == 0:
                    android.key("DEL")
                require(ledger() == previous, "hardware typing submitted before Enter")
                if arm is not None:
                    arm()
                android.type_hardware("\n")
            else:
                before = state(True, sent=index != 0)
                android.type_ime(composer, command, scale, hold_ms=80)
                # The final word may still be marked as composing by Android.
                editor = capture(f"typed-{index + 1}", command.rpartition(" ")[0], keyboard=True)
                native = proof[f"before_enter_{index + 1}"] = state(True, sent=index != 0)
                require(native["input_receipts"] == before["input_receipts"] and ledger() == previous,
                        "the IME draft wrote to the native terminal without Enter")
                if arm is not None:
                    arm()
                android.tap_composer_action(editor, scale, label="Enter")

            def observed_command():
                proof["commands"] = observed = ledger()
                expected = TERMINAL_COMMANDS[:index + 1]
                require(observed in (previous, expected), f"native PTY accepted unexpected commands {observed!r}")
                return observed == expected

            wait_for(observed_command, f"command {index + 1} delivered once")

        def interrupt_receipt(tag, pane_control, body, observe):
            attempt = proof[tag] = {}
            attachment = f"{label}-{tag}"
            deadline = time.monotonic() + 90
            log_path = owned.evidence / f"{attachment}.sshd"
            entry.unlink(missing_ok=True)
            android.tap(pane_control)
            server = start_sshd(owned, listener, sshd, attachment, log_path)
            server_identity = tracked_process(owned, server, attachment + " sshd")

            def connection(source, output, client, helper, _deadline):
                attempt["helper"] = tracked_process(owned, helper, attachment + " helper")
                require(entry.is_file() and entry.read_bytes() == b"helper" and accepted_key(log_path, device_fingerprint),
                        "terminal input did not use the authenticated device key and fixed helper")
                with withhold_input_reply(source, output, client, body) as (arm, relay_state):
                    observe(arm, relay_state, helper)
                    attempt["unknown"] = android.capture(
                        attachment + "-unconfirmed", TITLE, time.monotonic() + 2 * COMMAND_TIMEOUT,
                        message="Nothing was retried", present=(SESSION, WORKSPACE, "10.0.2.2"),
                        absent=("Type into pane",), row=True)
                    attempt["receipt"] = relay_state()
                    require(attempt["receipt"].get("withheld_reply_bytes"), "no authentic native input reply was withheld")

            with forced_helper(owned, bridge, bkpr, attachment, deadline, lambda: server.poll() is not None,
                               hold_reply=connection) as active:
                require(active is not None, "no authenticated terminal input helper")
                conn, helper = active
                attempt["helper_exit"] = finish_helper(conn, helper, deadline)
            attempt["sshd_exit"] = server.wait(timeout=max(0, deadline - time.monotonic()))
            require_reaped(attempt["helper"], "terminal input helper after interrupted receipt")
            require_reaped(server_identity, "terminal input sshd after interrupted receipt")
            attempt["after_detach"] = state(False, sent=True, views=0)
            wait_for(lambda: not android.keyboard_visible(), "retiring the pane dismisses its IME")
            require_quiet(listener, report, f"after losing the terminal {tag} receipt")
            require(ledger() == TERMINAL_COMMANDS, f"unexpected native commands after losing the {tag} receipt")
            return attempt

        def enter_with_unknown_reply(arm, relay_state, helper):
            initial = capture("opened", None if hardware else "Type into pane")
            proof["initial_state"] = active = state(True)
            require(ledger() == (), "opening the pane wrote to the fixture")
            if hardware:
                composer = None
            else:
                raised = open_ime(initial, "with-keyboard")
                android.key("BACK")
                wait_for(lambda: not android.keyboard_visible(), "first Back dismisses terminal IME")
                hidden = capture("back-hides-keyboard", "Type into pane")
                verify_pane_unchanged(active, state(True), "first Android Back")
                require(helper.poll() is None, "closing the IME left the pane")
                composer = open_ime(hidden, "reopened-composer")
                require(composer["grid_origin_y"] == raised["grid_origin_y"],
                        "reopening the IME shifted the terminal grid")
            enter_command(0, composer)
            wait_for(lambda: not android.keyboard_visible(), "explicit Enter leaves no IME over the pane")
            rendered = capture("first-result", None if hardware else "Type into pane", result=TERMINAL_RESULTS[0])
            sent = state(True, sent=True)
            require(sent["views"] == active["views"], "terminal input changed its original native view")
            if not hardware:
                composer = open_ime(rendered, "second-keyboard")
            enter_command(1, composer, arm)
            wait_for(lambda: (reply := relay_state()).get("withheld_reply_bytes") and reply,
                     "native Enter reply withheld after delivery")
            wait_for(lambda: not android.keyboard_visible(), "explicit Enter dismisses the terminal IME")
            capture("second-result", result=TERMINAL_RESULTS[1])
            state(True, sent=True)

        enter = interrupt_receipt("enter", control, b"Enter\x00", enter_with_unknown_reply)
        require(enter["receipt"]["enter_requests"] == 1, "an ambiguous Enter was replayed")
        if not hardware:
            unconfirmed = "echo unconfirmed text"

            def text_with_unknown_reply(arm, relay_state, _helper):
                initial = capture("text-reopened", "Type into pane", result=TERMINAL_RESULTS[1])
                active = state(True, sent=True)
                require(active["views"][0]["id"] != proof["initial_state"]["views"][0]["id"],
                        "reentering after an unknown receipt reused the original grant")
                composer = open_ime(initial, "text-keyboard")
                android.type_ime(composer, unconfirmed, scale, hold_ms=80)
                editor = capture("text-draft", unconfirmed.rpartition(" ")[0], keyboard=True)
                require(state(True, sent=True)["input_receipts"] == active["input_receipts"],
                        "the unconfirmed draft wrote to the native terminal before Enter")
                arm()
                android.tap_composer_action(editor, scale, label="Enter")
                wait_for(lambda: (reply := relay_state()).get("withheld_reply_bytes") and reply,
                         "native text receipt withheld after sending the draft")

            text = interrupt_receipt("text", enter["unknown"]["control"], unconfirmed.encode(), text_with_unknown_reply)
            require(text["receipt"]["enter_requests"] == 0, "an unknown text result synthesized an Enter")
        proof["commands"] = ledger()

    report["loopback_via"] = "10.0.2.2"
    with android.installed_fixture(apk):
        android.launch()
        manage = find("android-sessions", "Manage sessions", row=False)
        require_quiet(listener, report, "before opening Manage sessions")
        android.tap(manage["control"])
        setup = find("android-key-setup", "Create device key")
        report["android_pid"] = app_pid = android.process()
        require(android.device_key() is None, "fresh package generated a key without an explicit request")
        report["after_startup"] = after_startup = watch_state(MARKER, 0, "before")
        verify_pane_unchanged(report["before_attach"], after_startup, "app startup")
        require_quiet(listener, report, "before key creation")
        key_created_at = android.tap(setup["control"])
        public = wait_for(android.device_key, "AndroidKeyStore public key export")
        fingerprint = hashlib.sha256(base64.b64decode(public.split()[1], validate=True)).digest()
        device_fingerprint = "SHA256:" + base64.b64encode(fingerprint).decode().rstrip("=")
        with (ssh_root / "authorized_keys").open("ab") as authorized:
            authorized.write(b"restrict " + public + b"\n")
        report["device_key"] = {"algorithm": public.split(b" ", 1)[0].decode(),
                                "public_sha256": hashlib.sha256(public).hexdigest(),
                                "create_tap_monotonic_ns": key_created_at, "private_key_file_absent": True}
        android.edit_host(config, public_host_line(ssh_root / "wrong-host.pub"), replace=False)
        ready = find("android-ready", "Off")

        def verify_device_identity():
            require(android.process() == app_pid and android.device_key() == public,
                    "the same Android app process did not retain the original device key")

        reject_wrong_pin(ready["control"])
        verify_device_identity()
        report["after_wrong_pin"] = after_wrong_pin = watch_state(MARKER, 0, "before")
        verify_pane_unchanged(report["before_attach"], after_wrong_pin, "wrong-pin enable")
        android.edit_host(config, public_host_line(ssh_root / "host.pub"), replace=True)
        connect_control = find("android-trust-replaced", "Off")["control"]

        def background(focus_key):
            android.key("HOME")

            def focus_left_app():
                focus = android.focused_activity()
                resumed = android.top_resumed_activity()
                return {"focused": focus, "top_resumed": resumed} if (
                    focus and focus != ACTIVITY and resumed and resumed != ACTIVITY
                ) else None

            report[focus_key] = wait_for(focus_left_app, "Home did not background the foreground activity")

        def resumed_catalog(label, *, absent=()):
            queued = require_queued_ssh(listener, label)
            waiting = find(label + "-unverified", "Manage sessions", row=False, bottom=False,
                           absent=(SESSION.replace("-", " "), *absent))
            receive(label + "-list", b"list")
            restored = find(label + "-restored", SESSION, present=("Manage sessions",), absent=absent)
            require(queued < waiting["sampled_monotonic_ns"] < restored["sampled_monotonic_ns"],
                    f"{label} did not hide the saved session until rediscovery")
            receive(label + "-home-summary")
            if chat is not None:
                receive(label + "-home-secondary-summary")
            if android.keyboard_visible():
                android.key("BACK")
                wait_for(lambda: not android.keyboard_visible(), "Android keyboard dismissal on resumed Home")

        def open_shade(focus_key):
            require(android.focused_activity() == ACTIVITY, "NotificationShade must open from the foreground activity")
            android.shell("expand the fixture notification shade", "cmd", "statusbar", "expand-notifications")
            focus = wait_for(lambda: (focus := android.focused_activity()) and "NotificationShade" in focus and focus,
                             "fixture NotificationShade focus")
            resumed = android.top_resumed_activity()
            require(resumed == ACTIVITY, "opening the notification shade did not leave the original activity resumed")
            report[focus_key] = {"focused": focus, "top_resumed": resumed}

        def close_shade():
            require((focus := android.focused_activity()) and "NotificationShade" in focus,
                    "refusing to dismiss anything but the fixture NotificationShade")
            triggered = time.monotonic_ns()
            android.shell("collapse the fixture notification shade", "cmd", "statusbar", "collapse")
            wait_for(lambda: android.focused_activity() == ACTIVITY, "same foreground activity after NotificationShade")
            verify_device_identity()
            return triggered

        def first_watch(helper, deadline):
            def capture(stage, limit):
                return android.capture(f"android-{stage}", None, limit, stage)

            def verify_drag(frame, attached):
                width, _ = frame["size"]
                row_height = android.grid["cell_height"]
                origin = frame["grid_origin_y"]
                high, low = ((width // 2, round(origin + row * row_height)) for row in (6, 19))
                drags = report["pane_drags"] = {}
                for label, start, end in (("pane-drag-up", low, high), ("pane-drag-down", high, low)):
                    triggered = android.swipe(label, start, end)
                    rendered = android.capture(f"android-{label}", None, deadline, "before")
                    unchanged = watch_state(MARKER, 1, "before", input_enabled=True)
                    verify_pane_unchanged(attached, unchanged, label)
                    require(helper.poll() is None and rendered["sampled_monotonic_ns"] > triggered,
                            f"{label} closed the original native helper")
                    drags[label] = {"from": start, "to": end, "gesture_monotonic_ns": triggered,
                                    "render": rendered, "state": unchanged}
                require_quiet(listener, report, "after interior pane drags")

            observe_scenes(helper, deadline, capture, probe=verify_drag)

        if chat is not None:
            post, verify_chat, observe_post, direct = chat
            discover("chat-catalog", connect_control, prove_cache=True)
            read_chat()
            verify_device_identity()
        else:
            discover("catalog", connect_control)
        if chat is not None:
            write_chat()
        first = connect("android-connect", choose_pane("catalog"), lambda: background("pane_home_focus"), first_watch)
        require_quiet(listener, report, "while the pane is backgrounded")

        def renewed_watch(label, previous):
            def watch(_helper, deadline):
                report[label + "_render"] = android.capture(f"android-{label}", None, deadline, "after")
                report[label + "_state"] = renewed = wait_for(
                    lambda: watch_state(CHANGED_MARKER, 1, "after", input_enabled=True), "fresh pane input authority")
                require(renewed and renewed["views"][0]["id"] != previous["views"][0]["id"]
                        and renewed["pane_process"] == previous["pane_process"]
                        and renewed["size_owner"] is not None
                        and same_image_pixels(renewed, previous),
                        f"{label} did not obtain a fresh view of the same pane")
            return watch

        resumed_pane = connect("android-resume-watching", android.launch, lambda: background("home_focus"),
                               renewed_watch("resumed_pane", report["connected_changed"]))
        report["background"] = android.save("android-background", android.screenshot()[0])
        require_quiet(listener, report, "while backgrounded")
        auto_return = connect("android-auto-return", android.launch, lambda: android.key("BACK"),
                              renewed_watch("auto_return", report["resumed_pane_state"]))
        verify_device_identity()

        require_quiet(listener, report, "before stopping the app with its remote On")
        android.restart()
        previous_pid, app_pid = app_pid, android.process()
        require(app_pid != previous_pid, "force-stop did not start a new Android process")
        resumed_catalog("android-on-after-restart")
        verify_device_identity()
        report["enabled_restart"] = {"previous_pid": previous_pid, "new_pid": app_pid,
                                     "original_device_key": True}
        open_session("fresh-catalog")
        second = connect("android-reconnect", choose_pane("fresh-catalog"), lambda: android.key("BACK"),
                         renewed_watch("reconnected", report["resumed_pane_state"]))
        for field in ("sshd_process", "helper_process"):
            require(len({(watch[field]["pid"], watch[field]["birth"]) for watch in (first, resumed_pane, second)}) == 3,
                    f"pane watches reused {field}")
        workspace = selected_workspace("android-pane-back")
        require(not android.keyboard_visible(), "opening a pane unexpectedly raised the IME")
        require_quiet(listener, report, "after terminal Back preserved the selected workspace")
        report["after_pane_back"] = after_back = detached_state()
        verify_pane_unchanged(second["after_detach"], after_back, "terminal Back")
        verify_device_identity()
        prove_input(workspace["control"])
        android.key("BACK")
        managed = find("android-after-input", "Manage sessions", row=False)
        android.tap(managed["control"])
        receive("android-delete-refresh", b"list")
        android.tap(find("android-remote-delete", "Delete", present=(SESSION, "Running", "Connected"))["control"])
        confirm = find("android-confirm-remote-delete", "Delete remote", row=False, bottom=False, message="Your device key")
        android.tap(confirm["control"])
        find("android-remote-deleted", "Add remote", row=False, message="No saved remotes", absent=(config["address"],))
        require_quiet(listener, report, "after deleting the saved remote")
        verify_device_identity()
        android.restart()
        managed = find("android-deletion-restart", "Manage sessions", row=False)
        android.tap(managed["control"])
        find("android-delete-persisted", "Add remote", row=False, message="No saved remotes", absent=(config["address"],))
        require(android.device_key() == public, "Deleting a remote did not preserve the AndroidKeyStore identity")
        require_quiet(listener, report, "after restarting with no saved remote")
        android.edit_host(config, public_host_line(ssh_root / "host.pub"), replace=False, label="android-readd")
        restored = find("android-remote-readded", "Off")
        require_quiet(listener, report, "after re-adding the remote while Off")
        request_from(restored["control"], "android-list-with-original-key", b"list")
        find("android-original-key-authenticated", SESSION, present=("Connected", "Running"))
        report["remote_delete"] = {"persisted": True, "device_key_preserved": True,
                                   "authenticated_with_original_key": True}


def verify_native_tui(owned, bkpr, output, texts, *, chat):
    """Observe the actual native frontend's private PTY."""
    master, slave = pty.openpty()
    transcript = bytearray()
    # Strip only framing/control sequences when looking for emitted cell text.
    controls = re.compile(rb"\x1b(?:\[[0-?]*[ -/]*[@-~]|[P_][^\x1b]*\x1b\\|\][^\x07\x1b]*(?:\x07|\x1b\\))")

    def claim_tty():
        fcntl.ioctl(0, termios.TIOCSCTTY, 0)

    def capture_until(required, *, start=0, plain=True):
        deadline = time.monotonic() + COMMAND_TIMEOUT
        while (remaining := deadline - time.monotonic()) > 0:
            if not select.select([master], [], [], remaining)[0]:
                break
            try:
                chunk = os.read(master, 64 * 1024)
            except OSError as error:
                if error.errno != errno.EIO:
                    raise
                break
            transcript.extend(chunk)
            emitted = controls.sub(b"", transcript[start:]) if plain else transcript[start:]
            if all(text.encode() in emitted for text in required):
                return
        raise RuntimeError(f"The native TUI did not display {', '.join(required)}")

    def send(keys):
        require(os.write(master, keys) == len(keys), "short write to owned native TUI")

    try:
        try:
            fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 36, 140, 0, 0))
            tui = subprocess.Popen(
                [bkpr, "tui", "--session", SESSION, "--read-only"], stdin=slave, stdout=slave, stderr=slave,
                cwd=owned.env["HOME"], env={**owned.env, "TERM": "xterm-256color"},
                start_new_session=True, preexec_fn=claim_tty,
            )
            owned.children.append(("native-chat-tui" if chat else "native-pane-tui", tui))
            owned.discover()
            identity = tracked_process(owned, tui, "native chat TUI")
        finally:
            os.close(slave)
        capture_until((WORKSPACE,) if chat else texts)
        if chat:
            opening = len(transcript)
            send(b"\x00S\x1b[B\r")  # Sidebar, exact session root, first workspace, open chat.
            capture_until(("#desk", *texts), start=opening)
        send(b"\x02d")  # Detach the frontend, never close the fixture session.
        capture_until(("\x1b[?1049l",), start=len(transcript), plain=False)
        require(tui.wait(timeout=COMMAND_TIMEOUT) == 0, "native chat TUI did not detach normally")
        require_reaped(identity, "native chat TUI")
    finally:
        os.close(master)
        path = output / ("native-chat.tty" if chat else "native-pane.tty")
        path.write_bytes(transcript)
    return {"process": identity, "rows": 36, "cols": 140,
            "capture": path.name, "sha256": digest(path), "visible_text": texts}



def pair_versions(owned: OwnedProcesses, bkpr: Path, bkprd: Path, cwd: Path) -> dict[str, str]:
    versions = {exe.name: owned.command([exe, "--version"], timeout=COMMAND_TIMEOUT, cwd=cwd,
                                        stdin=subprocess.DEVNULL).stdout.decode().strip()
                for exe in (bkpr, bkprd)}
    require(versions["bkpr"].split()[-1] == versions["bkprd"].split()[-1], "Bkpr pair version mismatch")
    return versions


def create_fixture_workspace(owned: OwnedProcesses, bkpr: Path, family: int, host: Path,
                             daemon: subprocess.Popen, defaults: dict, pane_ready: Path, *,
                             workspace_name=WORKSPACE):
    daemon_info = request(owned, bkpr, family, host, "daemon_info")["daemon"]
    require(daemon_info["pid"] == daemon.pid, "private host socket did not identify the owned daemon")
    opened = request(owned, bkpr, family, host, "session_open", name=SESSION, defaults=defaults, initial=None)
    endpoint = Path(opened["socket"])
    expected_socket = host.parent / hashlib.sha256(SESSION.encode()).hexdigest() / "s"
    require(endpoint == expected_socket and endpoint.is_socket(), "unexpected session endpoint outside the fixture")
    session = opened["session"]
    require(session["daemon_id"] == daemon_info["daemon_id"] and session["name"] == SESSION,
            "native session not owned by the fixture daemon")
    spec = {**defaults, "title": TITLE, "size": SIZE}
    created = request(owned, bkpr, family, endpoint, "workspace_create", name=workspace_name, initial=spec)
    wait_for(pane_ready.is_file, "daemon-owned PTY application readiness")
    pid = int(pane_ready.read_text())
    owned.discover()
    pane_birth = process_identity(pid)
    require(pane_birth and owned.births.get(pid) == pane_birth["birth"] and pane_birth["state"] not in ("Z", "X"),
            "PTY application is not a live owned process")
    inspect = request(owned, bkpr, family, endpoint, "inspect")
    return daemon_info, session, endpoint, created, pane_birth, stable_inspect(
        inspect, created, Path(defaults["cwd"]), defaults["home"], workspace_name=workspace_name,
    )


def seed_direct_thread(owned, tools, bkpr, family, endpoint, workspace, defaults, root):
    root.mkdir(mode=0o700)
    runner = freeze(tools["sh"], root / "omp")
    setup = root / "agent.py"
    setup.write_text(DIRECT_AGENT)
    wrapper = Path(owned.env["PATH"]) / "omp"
    wrapper.write_text(f'#!{runner}\n"{tools["python"]}" -I -S "{setup}" "{DIRECT_TEXT}"\n')
    wrapper.chmod(0o500)
    homes = [root / label for label in ("Violet", "Amber")]
    windows = []
    for home in homes:
        home.mkdir(mode=0o700)
        registry = request(owned, bkpr, family, endpoint, "inspect")["registry"]
        current, = (item for item in registry["workspaces"] if item["id"] == workspace)
        opened = request(owned, bkpr, family, endpoint, "window_create", workspace_id=workspace,
                expected_revision=current["revision"], name=home.name, spec={
                    **defaults, "argv": [str(bkpr), "run", "omp"], "home": str(home), "cwd": str(home),
                    "title": home.name, "size": SIZE,
                })
        windows.append((opened["window_id"], opened["pane_id"]))

    def posted():
        for home in homes:
            if (failed := home / "failed").is_file():
                raise RuntimeError(f"Native direct fixture agent {home.name} failed: {failed.read_text()}")
        result = homes[1] / "post"
        return json.loads(result.read_text()) if result.is_file() else None

    receipt = wait_for(posted, "authenticated Omp fixture direct post")
    for window, _ in windows:
        snapshot = request(owned, bkpr, family, endpoint, "inspect")
        current, = (item for item in snapshot["registry"]["workspaces"] if item["id"] == workspace)
        exact, = (item for item in current["windows"] if item["id"] == window)
        request(owned, bkpr, family, endpoint, "window_close", workspace_id=workspace,
                window_id=window, expected_revision=exact["revision"])
    return receipt, request(owned, bkpr, family, endpoint, "inspect"), tuple(pane for _, pane in windows)


def prepare_workspace_views(owned, bkpr, family, host, endpoint, defaults, receipt):
    def create(socket, name):
        return request(owned, bkpr, family, socket, "workspace_create", name=name, initial=None)["workspace_id"]

    opened = request(owned, bkpr, family, host, "session_open", name=SECOND_SESSION, defaults=defaults, initial=None)
    other_endpoint = host.parent / hashlib.sha256(SECOND_SESSION.encode()).hexdigest() / "s"
    require(Path(opened["socket"]) == other_endpoint and other_endpoint.is_socket(),
            "unexpected alternate session endpoint outside the fixture")
    other = create(other_endpoint, SECOND_WORKSPACE)
    names = [*(f"Fixture workspace {number}" for number in range(1, 13)), WORKSPACE_BEFORE, WORKSPACE_ANCHOR]
    workspace_ids = {name: create(endpoint, name) for name in names}
    receipt["workspace_fixture"] = {
        "additional_workspaces": workspace_ids, "other_session": opened["session"], "other_workspace_id": other,
    }

    def rename():
        workspace_id = workspace_ids[WORKSPACE_BEFORE]
        before = request(owned, bkpr, family, endpoint, "inspect")
        previous, = (w for w in before["registry"]["workspaces"] if w["id"] == workspace_id)
        changed = request(owned, bkpr, family, endpoint, "workspace_rename",
                          workspace_id=workspace_id, expected_revision=previous["revision"], name=WORKSPACE_AFTER)
        updated, = (w for w in changed["registry"]["workspaces"] if w["id"] == workspace_id)
        require(previous["name"] == WORKSPACE_BEFORE and updated["name"] == WORKSPACE_AFTER,
                "fixture did not independently commit the workspace rename")
        return {"workspace_id": workspace_id, "before": previous["name"], "after": updated["name"],
                "committed_monotonic_ns": time.monotonic_ns()}

    return frozenset(workspace_ids.values()), rename


def run(owned: OwnedProcesses, tools: dict[str, Path], bkpr: Path, bkprd: Path, client: Path,
        root: Path, receipt: dict, watch_output: Path | None, android: AndroidLab | None, *, catalog: bool,
        container: bool) -> None:
    cwd = Path(owned.env["HOME"])
    watching = watch_output is not None or android is not None
    versions = pair_versions(owned, bkpr, bkprd, cwd)
    version = versions["bkpr"].split()[-1]
    if catalog:
        require(version == "0.12.0", "--catalog requires the native Bkpr v0.12.0 pair")
    receipt["binaries"] = {exe.name: {"sha256": digest(exe), "version": versions.get(exe.name)}
                           for exe in (bkpr, bkprd, client, tools["sshd"])}
    ssh_root = root / "ssh"
    ssh_root.mkdir(mode=0o700)
    handoff = ssh_root / "stdio.sock"
    user, entry, sshd = prepare_ssh(owned, tools, ssh_root, handoff, bkpr, file_key=True,
                                    catalog=catalog or watching, container=container)
    daemon, host, family = start_daemon(owned, bkpr, bkprd, cwd)
    pane_ready = root / "pane-ready"
    commands_log = root / "terminal-commands"
    defaults = {"argv": [str(tools["python"]), "-IS", "-c", PANE, str(pane_ready), MARKER],
                "cwd": str(cwd), "home": str(cwd), "isolated_environment": True}
    if watching:
        advance = root / "pane-advance"
        os.mkfifo(advance, 0o600)
        defaults["argv"].extend((str(advance), str(commands_log), json.dumps(
            [list(CHANGING_ROWS), list(ANCHOR_ROWS), COLORS, CHANGED_MARKER, GRAPHIC,
             TERMINAL_EDGE, TERMINAL_COMMANDS, str(tools["sh"])],
        )))
    daemon_info, session, endpoint, created, pane_birth, before = create_fixture_workspace(
        owned, bkpr, family, host, daemon, defaults, pane_ready,
    )
    direct_receipt = None
    retired_direct_panes = ()
    if android is not None and not android.terminal_only:
        direct_receipt, snapshot, retired_direct_panes = seed_direct_thread(
            owned, tools, bkpr, family, endpoint, created["workspace_id"], defaults, root / "direct")
        before = stable_inspect(snapshot, created, cwd, owned.env["HOME"], retired_fixture_panes=retired_direct_panes)
    pid = pane_birth["pid"]
    observe = None
    fixture_workspaces = ()
    if watching:
        watch_receipt = android.receipt if android else {"display": "isolated Xvfb, Linux"}
        fixture_workspaces, rename_workspace = prepare_workspace_views(
            owned, bkpr, family, host, endpoint, defaults, watch_receipt)

        def watch_state(marker: str, view_count: int, stage: str, **policy) -> dict | None:
            return pane_watch_state(owned, bkpr, family, endpoint, created["pane_id"],
                                    pane_birth, marker, view_count, stage, controlled=android is not None, **policy)
        if android is not None:
            android.geometry = lambda: request(owned, bkpr, family, endpoint, "pane",
                pane_id=created["pane_id"], request={"op": "inspect"})["frame"]["size"]

        watch_receipt["before_attach"] = initial = wait_for(
            lambda: watch_state(MARKER, 0, "before"), "initial native scene")

        def observe_scenes(helper, deadline, capture, *, probe=None):
            watch_receipt["initial_render"] = before_frame = capture("before", deadline)
            watch_receipt["connected_initial"] = attached = wait_for(
                lambda: watch_state(MARKER, 1, "before", input_enabled=True), "selected pane input authority")
            require(attached is not None and (android is not None or attached["pty_geometry"] == initial["pty_geometry"]),
                    "initial observer frame did not map to the original PTY")
            require(same_image_pixels(attached, initial), "observer replaced initial image pixels")
            require(helper.poll() is None, "native helper closed before the off-band PTY change")
            if probe is not None:
                probe(before_frame, attached)
            fd = os.open(advance, os.O_WRONLY | os.O_NONBLOCK)
            try:
                triggered_at = time.monotonic_ns()
                require(os.write(fd, b"!") == 1, "failed to signal the private pane")
            finally:
                os.close(fd)
            watch_receipt["off_band_change"] = {"method": "private FIFO", "monotonic_ns": triggered_at}
            watch_receipt["updated_render"] = after_frame = capture("after", deadline)
            require(before_frame["sampled_monotonic_ns"] < triggered_at < after_frame["sampled_monotonic_ns"],
                    "the native frames were not captured on either side of the private PTY signal")
            watch_receipt["connected_changed"] = changed = watch_state(
                CHANGED_MARKER, 1, "after", input_enabled=True)
            require(changed is not None and changed["scene_revision"] > attached["scene_revision"]
                    and changed["views"][0]["id"] == attached["views"][0]["id"]
                    and (android is not None or changed["pty_geometry"] == initial["pty_geometry"]),
                    "updated frame did not advance on the original view and PTY")
            require(changed["kitty"]["resource"] == attached["kitty"]["resource"],
                    "the move did not reuse the original Kitty image generation and pixels")
            require(before_frame["size"] == after_frame["size"],
                    "foreground window geometry changed between marker frames")

        def detached_state() -> dict:
            detached = watch_state(CHANGED_MARKER, 0, "after")
            require(detached is not None and (android is not None or detached["pty_geometry"] == initial["pty_geometry"]),
                    "detach did not leave the original PTY and its updated frame in place")
            require(detached["kitty"] == watch_receipt["connected_changed"]["kitty"],
                    "detach disturbed the retained Kitty image or its final placement")
            return detached

    if android is None:
        client_env = private_env(root / "c")
    if watch_output is not None:
        receipt["watch"] = watch_receipt
        window = NativeWindow(owned, tools, client_env, watch_output, SIZE)

        def observe(client_process, helper, deadline):
            watch_receipt["helper_process"] = tracked_process(owned, helper, "native helper")
            window_id = window.find(client_process, deadline)
            observe_scenes(helper, deadline, partial(window.capture, client_process, window_id))
            require(helper.poll() is None and client_process.poll() is None,
                    "client or SSH helper exited before the native close request")
            window.close(window_id, client_process.pid)
            watch_receipt["window_close"] = "WM_DELETE_WINDOW"

    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen(2)
        listener.setblocking(False)
        with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as bridge:
            bridge.bind(str(handoff))
            bridge.listen(1)
            bridge.setblocking(False)
            chat = None
            if watching and not (android and android.terminal_only):
                def console(label, argv, env, source):
                    entry.unlink(missing_ok=True)
                    code, output, error, _, status = ssh_attempt(owned, listener, sshd, argv, env, label,
                                                                source=source, bridge=(bridge, bkpr))
                    diagnostic = owned.evidence / f"{label}-helper.stderr"
                    # The released console closes SSH after its last reply rather than sending a mux FIN.
                    console_eof = status == 1 and diagnostic.is_file() and diagnostic.read_text().strip() in {
                        "Error: remote multiplexed connection reached EOF", "Error: remote transport closed"}
                    require(code == 0 and (status == 0 or console_eof) and entry.is_file()
                            and entry.read_bytes() == b"helper",
                            f"{label}: console exit {code}, helper exit {status}: {error}; "
                            f"{read_tail(diagnostic) if diagnostic.is_file() else 'no helper'}; "
                            f"last reply: {output[-512:]}")
                    entry.unlink()
                    return output

                post, verify_chat, observe_post, direct = chat = history_fixture(
                    bkpr, tools["ssh"], ssh_root, listener.getsockname()[1], user, session,
                    created["workspace_id"], private_env(root / "chat-user"), console, direct_receipt=direct_receipt)

            if android:
                exercise_android(owned, android, client, ssh_root, listener, bridge, sshd, bkpr, user, entry,
                                 watch_state, observe_scenes, detached_state, chat, rename_workspace, commands_log)
                if chat is not None:
                    android.receipt["native_chat"] = verify_native_tui(owned, bkpr, android.output, ANDROID_POSTS, chat=True)
                android.receipt["native_pane"] = verify_native_tui(owned, bkpr, android.output, TERMINAL_RESULTS, chat=False)
            elif catalog:
                def owner_state() -> dict:
                    inventory = json.loads(owned.command([bkpr, "list"], timeout=COMMAND_TIMEOUT,
                                                          cwd=cwd, stdin=subprocess.DEVNULL).stdout)
                    local, = inventory
                    require(local["name"] == SESSION and local["session_id"] == session["session_id"]
                            and local["daemon_id"] == session["daemon_id"] and local["running"] is True
                            and local["socket"] == str(endpoint), "native host inventory changed")
                    require(request(owned, bkpr, family, host, "daemon_info")["daemon"] == daemon_info
                            and request(owned, bkpr, family, endpoint, "session_info")["session"] == session,
                            "discovery changed the native daemon or session instance")
                    require(stable_inspect(request(owned, bkpr, family, endpoint, "inspect"), created, cwd,
                                           str(cwd)) == before, "discovery changed native pane metadata or layout")
                    require((current := process_identity(pid)) and current["birth"] == pane_birth["birth"]
                            and current["state"] not in ("Z", "X"), "discovery changed the native pane birth")
                    pane_id = created["pane_id"]
                    snapshot = request(owned, bkpr, family, endpoint, "pane", pane_id=pane_id,
                                       request={"op": "inspect"})
                    require(snapshot["pane_id"] == pane_id and snapshot["pid"] == pid
                            and snapshot["views"] == [] and snapshot["size_owner"] is None,
                            "discovery left a pane view or sizing owner")
                    # The generation catches a transient view even after detach.
                    return {"daemon_process": tracked_process(owned, daemon, "native daemon"),
                            "pane_process": {"pid": pid, "birth": pane_birth["birth"]},
                            "lease_generation": snapshot["lease_generation"], "views": snapshot["views"]}

                exercise_catalog(owned, listener, bridge, sshd, bkpr, client, client_env, ssh_root,
                                 user, entry, session, before, owner_state, receipt)
            else:
                details = {"address": f"127.0.0.1:{listener.getsockname()[1]}", "username": user,
                           "remote_bkpr_bin": str(bkpr)}
                navigate = None
                if watch_output is not None:
                    def navigate(process, deadline):
                        window_id = window.find(process, deadline)
                        controls = watch_receipt["catalog_controls"] = []
                        controls.append(window.click_label(process, window_id, "Manage sessions",
                                                           "open-manage-sessions", deadline, bottom=True))
                        window.edit_host(process, window_id, details, public_host_line(ssh_root / "wrong-host.pub"), deadline)
                        require(not select.select([listener], [], [], 0)[0], "saving a host opened SSH")
                        window.click_label(process, window_id, "Off", "connect-wrong-host", deadline)
                        log_path = root / "enrolled-wrong-host.sshd"
                        rejected = start_sshd(owned, listener, sshd, "wrong host", log_path)
                        rejected.wait(timeout=max(0, deadline - time.monotonic()))
                        require("Remote protocol version" in log_path.read_text() and "userauth-request" not in log_path.read_text()
                                and not entry.exists(), "saved wrong host reached SSH authentication")
                        receipt["wrong_pin"] = {"refused": True, "authenticated": False, "helper_entered": False}
                        window.observe_label(process, window_id, "Connection failed", "wrong-pin-error", deadline)
                        require_quiet(listener, watch_receipt, "after the wrong host pin was rejected")
                        window.edit_host(process, window_id, details, public_host_line(ssh_root / "host.pub"), deadline, replace=True)
                        require(not select.select([listener], [], [], 0)[0], "replacing a host opened SSH")
                        def pick(caption, label, *, observe_only=False, bottom=False, beside=None, present=()):
                            control = window.click_label(process, window_id, caption, label, deadline,
                                                         observe_only=observe_only, bottom=bottom,
                                                         beside=beside, present=present)
                            if not observe_only:
                                controls.append(control)
                            return control

                        def receive(label, route=b"helper"):
                            complete_ssh_request(owned, listener, bridge, sshd, bkpr, entry, label, route, deadline)

                        def key(name):
                            window.command("xdotool", "key", name, deadline=deadline)

                        pick("Off", "discover-host")
                        receive("list-sessions", b"list")
                        for name in (SESSION, SECOND_SESSION):
                            pick(name, f"enable-{name}")
                        key("Escape")
                        pick("Manage sessions", "back-to-sessions", observe_only=True, bottom=True)

                        def subscription(label):
                            return chat_subscription(owned, listener, bridge, sshd, bkpr, entry, watch_receipt, label)

                        def observe_message(label, text, *, absent=(), present=(), bottom=False,
                                            beside=None, text_left=None):
                            watch_receipt[label] = observed = window.observe_label(
                                process, window_id, text, label, deadline, absent=absent, present=present,
                                bottom=bottom, beside=beside, text_left=text_left)
                            return observed

                        width, height = window.geometry(window_id, deadline)["size"]

                        def scroll(direction, count):
                            triggered = time.monotonic_ns()
                            window.command("xdotool", "mousemove", "--window", window_id, width // 2, height // 2,
                                           "click", "--repeat", count, direction, deadline=deadline)
                            return triggered

                        exercise_workspace_return(
                            listener, watch_receipt,
                            lambda tag, name: pick(name, tag, present=("Manage sessions",))["tap_monotonic_ns"],
                            partial(key, "Escape"), lambda _frame, toward_end: scroll(5 if toward_end else 4, 30),
                            observe_message, receive, rename_workspace)
                        pick("Open chat", "open-chat", beside=WORKSPACE)
                        receive("chat-channels")

                        def scroll_older(_frame):
                            return scroll(4, 12)

                        to_start, to_end = partial(key, "Home"), partial(key, "End")
                        with subscription("chat-live") as live:
                            exercise_scroll_history(listener, watch_receipt, watch_output, live, receive,
                                                    observe_message, scroll_older, to_start, to_end)
                            exercise_live_updates(listener, watch_receipt, live, post, observe_message, to_start,
                                                  lambda _frame: to_end())
                            to_start()
                            for _ in range(3):
                                key("Down")
                            anchor = observe_message("chat-before-back", READING_ANCHOR, absent=(OLDEST, LIVE_SECOND))
                            live()
                            switched = pick("#team", "chat-switch-to-team")["tap_monotonic_ns"]

                        with exercise_chat_tabs(
                            listener, watch_receipt, anchor, switched,
                            lambda tab, label: pick(tab, label)["tap_monotonic_ns"], observe_message, subscription,
                        ) as live:
                            live()
                            key("Escape")

                        reopen = pick("Open chat", "back-to-workspace", observe_only=True, beside=WORKSPACE)
                        with exercise_chat_return("chat-reopen", listener, watch_receipt, anchor, post, LIVE_RETURN,
                                                  observe_message, lambda: window.tap(reopen, window_id, deadline),
                                                  subscription, to_end) as live:
                            watch_receipt["after_history"] = after_history = watch_state(MARKER, 0, "before")
                            verify_pane_unchanged(watch_receipt["before_attach"], after_history, "chat history")
                            live()
                            key("Escape")
                        require_quiet(listener, watch_receipt, "after leaving chat")
                        pick("Open chat", "back-to-workspace", observe_only=True, beside=WORKSPACE)
                        pick(WORKSPACE, "expand-workspace")
                        controls.append(window.click_label(process, window_id, TITLE, "choose-pane", deadline))
                        entry.unlink(missing_ok=True)
                    argv = [client, "--profile", root / "profile.json", "--private-key", ssh_root / "client"]
                else:
                    config = root / "client.json"
                    write_json(config, details)
                    base = [client, "--config", config, "--private-key", ssh_root / "client", "--session", SESSION,
                            "--pane", created["pane_id"], "--pin"]
                    code, stdout, stderr, log, _ = ssh_attempt(owned, listener, sshd, [*base, ssh_root / "wrong-host.pub"],
                                                               client_env, "wrong-pin")
                    require(code > 0 and not stdout.strip() and "SSH host key pin mismatch" in stderr,
                            f"wrong host pin was not specifically refused (exit {code}): {stderr.strip()}")
                    require(not entry.exists() and "userauth-request" not in log and "Accepted publickey" not in log,
                            "wrong host pin reached SSH user authentication or the helper")
                    receipt["wrong_pin"] = {"refused": True, "authenticated": False, "helper_entered": False}
                    argv = [*base, ssh_root / "host.pub"]
                code, stdout, stderr, log, helper_status = ssh_attempt(
                    owned, listener, sshd, argv,
                    client_env, "correct-pin", bridge=(bridge, bkpr), observe=observe, navigate=navigate)
                if code != 0:
                    helper_log = root / "correct-pin-helper.stderr"
                    helper_error = read_tail(helper_log) if helper_log.is_file() else "native helper not started"
                    raise RuntimeError(f"correct pin client exited {code}: {stderr.strip()}; "
                                       f"forced helper stderr: {helper_error}; sshd log: {log[-4000:]}")
                require("Accepted publickey" in log and entry.is_file() and helper_status == 0,
                        "correct pin did not reach and cleanly close the fixed native SSH helper")
                if watch_output is not None:
                    receipt["chat_reader"] = verify_chat()

    success = {"authenticated": True, "session": session, "detached": True,
               "metadata": before, "pane_process": {"pid": pid, "birth": pane_birth["birth"]},
               "helper_exited": True}
    if watch_output is not None:
        window.require_closed(watch_receipt["initial_render"]["window_id"])
        require_reaped(watch_receipt["helper_process"], "SSH helper after window close")
        watch_receipt["after_detach"] = detached_state()
        watch_receipt["helper_reaped_before_daemon_shutdown"] = True
    elif android is None and not catalog:
        remote = json.loads(stdout)
        require(remote["session"] == session, "SSH session identity did not match the live native session")
        require(stable_inspect(remote["inspect"], created, cwd, str(cwd)) == before,
                "remote inspect did not match the native metadata")
        require(remote["detached"] is True, "foreground transport did not report normal detach")
        scene = remote["pane"]
        require(scene["pane_id"] == created["pane_id"] and scene["size"] == SIZE and scene["scene_revision"] > 0,
                "remote scene did not identify the original pane, geometry and revision")
        sample = scene["sample"]
        require(1 <= len(sample) <= 4 and all(isinstance(row, str) and len(row) <= 32 for row in sample)
                and sample[0].rstrip() == MARKER, "remote scene did not contain the fixture PTY's printed marker")
        success["scene"] = scene
    if not catalog:
        require(stable_inspect(request(owned, bkpr, family, endpoint, "inspect"), created, cwd, str(cwd),
                               fixture_workspaces=fixture_workspaces,
                               retired_fixture_panes=retired_direct_panes) == before,
                "detach changed native pane metadata or layout")
        require((after := process_identity(pid)) and after["birth"] == pane_birth["birth"]
                and after["state"] not in ("Z", "X") and daemon.poll() is None,
                "detach did not leave the original pane process and daemon alive")
        receipt["correct_pin"] = success
    request(owned, bkpr, family, host, "daemon_shutdown", daemon_id=daemon_info["daemon_id"])
    require(daemon.wait(timeout=COMMAND_TIMEOUT) == 0, "private daemon did not shut down cleanly")
    receipt["daemon_shutdown"] = True


@dataclass(frozen=True)
class RemoteFixture:
    listener: socket.socket
    config: dict
    pin: str
    workspace: str
    session: dict
    receive: Callable[[str, bytes], None]
    snapshot: Callable[[], dict]
    shutdown: Callable[[], None]

    @property
    def address(self) -> str:
        return self.config["address"]


def start_remote_fixture(stack, tools, root, bkpr, bkprd, workspace):
    root.mkdir(mode=0o700)
    owner = OwnedProcesses(private_env(root / "s"), root)
    cwd = Path(owner.env["HOME"])
    ssh = root / "ssh"
    ssh.mkdir(mode=0o700)
    handoff = ssh / "stdio.sock"
    user, entry, sshd = prepare_ssh(owner, tools, ssh, handoff, bkpr,
                                    file_key=True, catalog=True, container=False)
    listener = stack.enter_context(socket.socket(socket.AF_INET, socket.SOCK_STREAM))
    listener.bind(("127.0.0.1", 0))
    listener.listen(2)
    listener.setblocking(False)
    bridge = stack.enter_context(socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET))
    bridge.bind(str(handoff))
    bridge.listen(1)
    bridge.setblocking(False)
    daemon, host, family = start_daemon(owner, bkpr, bkprd, cwd)
    ready = root / "pane-ready"
    defaults = {"argv": [str(tools["python"]), "-IS", "-c", PANE, str(ready), workspace],
                "cwd": str(cwd), "home": str(cwd), "isolated_environment": True}
    info, session, endpoint, created, pane_birth, _ = create_fixture_workspace(
        owner, bkpr, family, host, daemon, defaults, ready, workspace_name=workspace)
    config = {"address": f"127.0.0.1:{listener.getsockname()[1]}", "username": user, "remote_bkpr_bin": str(bkpr)}

    def receive(label, route):
        complete_ssh_request(owner, listener, bridge, sshd, bkpr, entry, label, route,
                             time.monotonic() + SSH_TIMEOUT)

    def snapshot():
        pane = request(owner, bkpr, family, endpoint, "pane", pane_id=created["pane_id"],
                       request={"op": "inspect"})
        identity = process_identity(pane_birth["pid"])
        require(identity and identity["birth"] == pane_birth["birth"] and pane["pid"] == identity["pid"]
                and pane["lifecycle"] == "running" and not pane["views"] and pane["size_owner"] is None,
                f"remote chooser changed the native owner or admitted a view for {workspace}")
        return {"session": request(owner, bkpr, family, endpoint, "session_info")["session"],
                "pane": {key: pane[key] for key in ("pane_id", "pid", "lease_generation")},
                "birth": identity["birth"]}

    def shutdown():
        request(owner, bkpr, family, host, "daemon_shutdown", daemon_id=info["daemon_id"])
        require(daemon.wait(timeout=COMMAND_TIMEOUT) == 0, f"remote fixture {workspace} did not stop gracefully")

    return RemoteFixture(listener, config, public_host_line(ssh / "host.pub"), workspace, session,
                         receive, snapshot, shutdown)


def exercise_remotes(tools, bkpr, bkprd, client, root, out, receipt):
    root.mkdir(mode=0o700)
    output = out / "remotes"
    output.mkdir(mode=0o700)
    proof = receipt["remotes"] = {"controls": {}, "requests": {}}
    client_owner = OwnedProcesses(private_env(root / "c"), root)
    window = NativeWindow(client_owner, tools, client_owner.env, output, SIZE)
    profile = root / "profile.json"

    with ExitStack() as stack:
        a = start_remote_fixture(stack, tools, root / "a", bkpr, bkprd, "Atlas workshop")
        b = start_remote_fixture(stack, tools, root / "b", bkpr, bkprd, "Birch observatory")
        require(a.address != b.address and a.pin != b.pin and a.session["name"] == b.session["name"]
                and all(a.session[key] != b.session[key] for key in ("daemon_id", "session_id", "session_instance_id")),
                "remote fixture did not create independently pinned live endpoints with equal session labels")
        proof["hosts"] = {name: {"address": remote.address, "session": remote.session,
                                "host_pin_sha256": hashlib.sha256(remote.pin.encode()).hexdigest()}
                          for name, remote in (("a", a), ("b", b))}
        initial = [remote.snapshot() for remote in (a, b)]
        # Open the previous single-profile format at the same path used throughout.
        write_json(profile, {"address": a.address, "username": a.config["username"],
                             "binary": str(bkpr), "pin_line": a.pin})
        proof["legacy_profile"] = {"mode": oct(stat.S_IMODE(profile.stat().st_mode)), "address": a.address}
        argv = [client, "--profile", profile, "--private-key", root / "a/ssh/client"]
        (root / "b/ssh/authorized_keys").write_bytes((root / "a/ssh/authorized_keys").read_bytes())

        def launch(label):
            process = client_owner.start(label, argv, stdin=subprocess.DEVNULL, cwd=client_owner.env["HOME"])
            return process, window.find(process, time.monotonic() + COMMAND_TIMEOUT)

        process, window_id = launch("remote-chooser")

        def choose(text, label, **options):
            result = window.click_label(process, window_id, text, label, time.monotonic() + COMMAND_TIMEOUT, **options)
            screenshot = output / f"{label}.png"
            proof["controls"][label] = {**result, "png": f"remotes/{screenshot.name}", "sha256": digest(screenshot)}
            return result

        def observe(text, label, **options):
            return choose(text, label, observe_only=True, **options)

        def receive(remote, label, route=b"helper"):
            other = b if remote is a else a
            require_queued_ssh(remote.listener, label)
            require(not select.select([other.listener], [], [], 0)[0], f"{label} also contacted the other endpoint")
            remote.receive(label, route)
            proof["requests"][label] = {"endpoint": remote.address, "route": route.decode("ascii")}

        def unavailable(remote, label):
            other = b if remote is a else a
            ready, _, _ = select.select([remote.listener, other.listener], [], [], SSH_TIMEOUT)
            require(ready == [remote.listener], f"{label} did not reach only the intended endpoint")
            conn, peer = remote.listener.accept()
            with conn:
                require(peer[0] == "127.0.0.1", "unexpected SSH peer outside loopback")
                dropped = time.monotonic_ns()
                conn.shutdown(socket.SHUT_RDWR)
            proof.setdefault("failed_connections", {})[label] = dropped
            return dropped

        def manage(label, *connected):
            choose("Manage sessions", label, bottom=True)
            for remote in connected:
                remote.receive(f"{label}-{remote.address.rpartition(':')[2]}", b"list")

        def back():
            window.command("xdotool", "key", "Escape", deadline=time.monotonic() + COMMAND_TIMEOUT)

        def back_from_manage(label):
            control = observe("Add remote", label, bottom=True)
            deadline = time.monotonic() + COMMAND_TIMEOUT
            # The pinned control stays inset from the centered catalog's left edge.
            width, _ = window.geometry(window_id, deadline)["size"]
            control["tap"] = [max(0, (width - 574) // 2) + 36, 36]
            proof["controls"][label].update(tap=control["tap"], tap_monotonic_ns=window.tap(control, window_id, deadline))

        def switch_off(remote, label, status):
            control = observe(status, label, below=(remote.address, 48))
            deadline = time.monotonic() + COMMAND_TIMEOUT
            width, _ = window.geometry(window_id, deadline)["size"]
            # OCR merges the short On caption with the track; anchor to this card's status instead.
            _, status_top, _, _ = control["text_bounds"]
            control["tap"] = [width - max(0, (width - 574) // 2) - 51, status_top - 8]
            proof["controls"][label].update(tap=control["tap"], tap_monotonic_ns=window.tap(control, window_id, deadline))

        def connect(remote, label, **options):
            choose("Off", label, below=(remote.address, 55), **options)
            receive(remote, label, b"list")
            observe("Connected", f"{label}-connected", below=(remote.address, 55))

        def attach(remote, label):
            choose(SESSION, label, below=(remote.address, 140))

        def open_session(remote, label, *, cached=False, absent=()):
            other = b if remote is a else a
            choose(SESSION, f"{label}-home", below=(remote.address, 33), absent=absent, present=("Manage sessions",))
            if cached:
                require_queued_ssh(remote.listener, label)
                observe(remote.workspace, f"{label}-retained", present=(REFRESHING_WORKSPACES,), absent=(other.workspace,))
            receive(remote, label)
            observe(remote.workspace, f"{label}-workspace", absent=(other.workspace,))
            back()

        def focus():
            deadline = time.monotonic() + COMMAND_TIMEOUT
            window.command("xdotool", "windowfocus", "--sync", window_id, deadline=deadline)
            current = window.command("xdotool", "getwindowfocus", deadline=deadline)
            require(int(current.stdout) == window_id, "fixture chooser did not acquire X11 focus")

        def close():
            window.close(window_id, process.pid)
            require(process.wait(timeout=COMMAND_TIMEOUT) == 0, "remote chooser did not close normally")
            window.require_closed(window_id)

        listeners = (a.listener, b.listener)
        legacy_hash = digest(profile)
        manage("show-legacy-profile")
        observe("Add remote", "legacy-add-visible", present=(a.address,), bottom=True)
        require_quiet(listeners, proof, "opening a legacy profile while Off")
        require(digest(profile) == legacy_hash, "reading the legacy profile changed its persisted snapshot")
        connect(a, "connect-a")
        attach(a, "enable-a")
        observe("Add remote", "add-while-a-connected", present=(a.address, "Connected"), bottom=True)
        window.edit_host(process, window_id, b.config, b.pin, time.monotonic() + 2 * COMMAND_TIMEOUT)
        observe("Off", "saved-b-off", below=(b.address, 55), present=(a.address, "Connected"))
        require_quiet(listeners, proof, "after saving B while A remains connected")
        connect(b, "connect-b")
        attach(b, "enable-b")
        back_from_manage("leave-two-live-remotes")
        open_session(a, "same-label-a")
        open_session(b, "same-label-b")

        manage("show-two-live-remotes", a, b)
        observe("Connected", "both-connected-b", below=(b.address, 55))
        switch_off(a, "switch-a-off", "Connected")
        observe("Off", "a-disconnected", below=(a.address, 55), present=(b.address, "Connected"))
        require_quiet(listeners, proof, "switching A Off without touching B")
        back_from_manage("leave-after-disconnect")
        open_session(b, "b-survives-disconnect", cached=True, absent=(a.address,))

        manage("show-a-for-reenable", b)
        connect(a, "switch-a-on")
        back_from_manage("leave-after-reenable")
        open_session(a, "a-pick-survives-off-on")

        manage("show-a-for-removal", b, a)
        choose("Delete", "review-delete-a", below=(a.address, 90), present=(b.address, "Connected"))
        choose("Delete remote", "confirm-delete-a", present=("Your device key",))
        observe("Connected", "b-survives-active-delete", below=(b.address, 55), absent=(a.address,))
        require_quiet(listeners, proof, "deleting active A without touching B")
        back()
        open_session(b, "b-survives-delete", cached=True, absent=(a.address,))
        close()

        process, window_id = launch("remote-chooser-relaunched")
        # Without a window manager, Xvfb does not give a new window foreground focus.
        require_quiet(listeners, proof, "while the relaunched window is unfocused")
        focus()
        require_queued_ssh(b.listener, "startup discovery of enabled B")
        observe("Manage sessions", "startup-hidden-before-rediscovery", bottom=True, absent=(a.address, b.address))
        receive(b, "rediscover-enabled-b", b"list")
        open_session(b, "route-survivor-b", absent=(a.address,))

        manage("open-for-recoverable-loss")
        unavailable(b, "first-loss")
        observe("Retrying…", "recovery-pending", below=(b.address, 55))
        back_from_manage("leave-during-recovery")
        observe("Manage sessions", "home-hidden-while-retrying", bottom=True, absent=(SESSION, b.address))
        receive(b, "recovery-after-endpoint-returned", b"list")
        open_session(b, "pick-restored-after-retry")
        require_quiet(listeners, proof, "after successful retry")

        manage("open-for-exhaustion")
        previous = unavailable(b, "exhaustion-initial")
        backoff_seconds = (1, 2, 4, 8, 16)
        delays = proof["retry_delays_seconds"] = []
        for index, backoff in enumerate(backoff_seconds, 1):
            dropped = unavailable(b, f"exhaustion-retry-{index}")
            elapsed = (dropped - previous) / 1e9
            delays.append(elapsed)
            require(elapsed >= backoff * 0.9, f"retry {index} did not wait for its exponential backoff")
            previous = dropped
        observe("Connection failed", "exhausted", below=(b.address, 55), present=("Retry",))
        require_quiet(listeners, proof, "after exhaustion", seconds=backoff_seconds[-1] + 1)
        back_from_manage("leave-after-exhaustion")
        observe("Manage sessions", "exhausted-home-hidden", bottom=True, absent=(SESSION, b.address))
        manage("open-for-manual-retry")
        choose("Retry", "manual-retry", present=("Connection failed", b.address, "Add remote"))
        receive(b, "manual-retry-b", b"list")
        observe("Connected", "manual-retry-connected", below=(b.address, 55))
        back_from_manage("leave-after-manual-retry")
        open_session(b, "pick-restored-after-manual-retry")

        manage("open-for-retry-cancel")
        unavailable(b, "cancel-initial")
        for index in range(1, 3):
            unavailable(b, f"cancel-retry-{index}")
        switch_off(b, "cancel-during-backoff", "Retrying…")
        observe("Off", "retry-cancelled", below=(b.address, 55), absent=("Retrying…", "Retry", "Connection failed"))
        require_quiet(listeners, proof, "after switching Off during retry", seconds=backoff_seconds[2] + 1)
        back_from_manage("leave-after-cancel")
        observe("Manage sessions", "cancelled-home-hidden", bottom=True, absent=(SESSION, b.address))
        close()

        process, window_id = launch("remote-chooser-cancelled-relaunched")
        focus()
        observe("Manage sessions", "startup-after-cancel", bottom=True, absent=(SESSION, b.address))
        manage("show-persisted-off")
        observe("Off", "only-b-off-after-relaunch", below=(b.address, 55), absent=(a.address, "Connected", SESSION))
        require_quiet(listeners, proof, "after relaunch with remote Off")
        connect(b, "reenable-after-cancel")
        back_from_manage("leave-after-cancel-relaunch")
        open_session(b, "pick-survives-cancel-and-relaunch", absent=(a.address,))
        close()

        final = [remote.snapshot() for remote in (a, b)]
        require(initial == final, "remote chooser changed the live daemon, session, pane or view lease")
        proof["native_owners_unchanged"] = final
        a.shutdown()
        b.shutdown()


def interrupt(signum, _frame):
    for sig in STOP_SIGNALS:
        signal.signal(sig, signal.SIG_IGN)
    raise InterruptedError(f"caught {signal.Signals(signum).name}")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--pair", type=Path, required=True, help="directory containing matching native bkpr and bkprd")
    client_source = parser.add_mutually_exclusive_group(required=True)
    client_source.add_argument("--client", type=Path, help="built foreground inspect/catalog CLI or Slint lab executable")
    client_source.add_argument("--android-apk", type=Path, help="built foreground debug APK for the private emulator")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--watch", action="store_true", help="exercise the Slint lab in an isolated Xvfb")
    parser.add_argument("--remotes-only", action="store_true", help="with --watch, run only the independent remote chooser")
    mode.add_argument("--catalog", action="store_true", help="exercise CLI-only SSH session and pane discovery")
    parser.add_argument("--serial", help=f"explicit Android fixture serial ({SERIAL})")
    parser.add_argument("--local-emulator", action="store_true", help="admit a pristine locally owned bkpr-ci AVD")
    parser.add_argument("--android-keyboard", choices=("hardware", "software"), help="require this real AVD keyboard")
    parser.add_argument("--android-terminal-only", action="store_true", help="run only changed Android pane scenarios")
    parser.add_argument("--sshd", default="sshd", help="native OpenSSH server executable (default: find sshd on PATH)")
    parser.add_argument("--container-fixture", action="store_true", help="use the disposable image's dedicated SSH account")
    parser.add_argument("--out", type=Path, required=True, help="new directory for acceptance.json and cleanup.json")
    args = parser.parse_args()
    if args.remotes_only and (not args.watch or args.container_fixture):
        parser.error("--remotes-only requires the native Linux --watch fixture")
    adb_port = None
    if args.android_apk is not None:
        if args.watch or args.catalog:
            parser.error("--android-apk is incompatible with --watch and --catalog")
        if args.local_emulator:
            serial = re.fullmatch(r"emulator-([1-9][0-9]{3,4})", args.serial or "")
            if not serial or int(serial[1]) not in range(5554, 5683, 2):
                parser.error("--local-emulator requires an explicit even emulator console serial")
        elif args.serial != SERIAL:
            parser.error(f"--android-apk on CI requires --serial {SERIAL}")
        raw_port = os.environ.get("ANDROID_ADB_SERVER_PORT", "")
        if not raw_port.isascii() or not raw_port.isdecimal() or len(raw_port) > 5:
            parser.error("set ANDROID_ADB_SERVER_PORT to the private ADB server port")
        adb_port = int(raw_port)
        if not 1024 <= adb_port <= 65535 or adb_port == 5037:
            parser.error("set ANDROID_ADB_SERVER_PORT to a nondefault, unprivileged private port")
        if args.local_emulator:
            console_port = int(serial[1])
            if adb_port in (console_port, console_port + 1):
                parser.error("ADB and emulator console ports must be different")
    elif args.serial is not None or args.local_emulator or args.android_keyboard or args.android_terminal_only:
        parser.error("Android fixture options require --android-apk")
    if (sys.platform != "linux" or not os.getuid() or os.getuid() != os.geteuid()
            or os.getgid() != os.getegid() or "SUDO_UID" in os.environ):
        parser.error("requires the current unprivileged Linux user (no root, sudo or set-ID)")
    if not hasattr(os, "pidfd_open") or not hasattr(signal, "pidfd_send_signal"):
        parser.error("requires Linux pidfd support for owned-process cleanup")
    os.umask(0o077)
    for sig in STOP_SIGNALS:
        signal.signal(sig, interrupt)
    tools = {"ssh-keygen": unprivileged_native("ssh-keygen")}
    if not args.container_fixture:
        tools.update((name, unprivileged_native(name)) for name in ("unshare", "setpriv"))
    tools["sshd"] = unprivileged_native(args.sshd)
    tools["python"] = unprivileged_native(sys.executable)
    if args.watch:
        tools.update((name, unprivileged_native(name)) for name in ("Xvfb", "xdotool", "xwininfo", "magick", "tesseract"))
    if args.watch or adb_port is not None:
        tools["ssh"] = unprivileged_native("ssh")
    if args.watch or adb_port is not None:
        tools["sh"] = unprivileged_native("sh")
    args.out.mkdir(mode=0o700, parents=True, exist_ok=False)
    out = args.out.resolve()
    receipt: dict = {"accepted": False}
    try:
        # Keep the named session socket (which contains a SHA-256 directory) short.
        with tempfile.TemporaryDirectory(prefix="bks.", dir="/tmp") as directory:
            root = Path(directory)
            bin_dir = root / "bin"
            bin_dir.mkdir(mode=0o700)
            bkpr = freeze(args.pair / "bkpr", bin_dir / "bkpr")
            bkprd = freeze(args.pair / "bkprd", bin_dir / "bkprd")
            android = None
            if adb_port is not None:
                apk = args.android_apk.resolve(strict=True)
                require(apk.is_file(), "Android APK is not a regular file")
                client = bin_dir / "foreground.apk"
                before = apk.stat()
                shutil.copyfile(apk, client)
                require(file_identity(before) == file_identity(apk.stat()), "Android APK changed while copying")
                sdk = os.environ.get("ANDROID_HOME") or os.environ.get("ANDROID_SDK_ROOT")
                aapt2 = shutil.which("aapt2") or (Path(sdk) / "build-tools/35.0.0/aapt2" if sdk else "aapt2")
                android_home = Path(os.environ["ANDROID_USER_HOME"]).resolve(strict=True)
                if args.local_emulator:
                    token = (android_home / ".emulator_console_auth_token").lstat()
                    home = android_home.stat()
                    require(Path.home().resolve() == android_home
                            and android_home != Path(pwd.getpwuid(os.getuid()).pw_dir).resolve()
                            and stat.S_ISDIR(home.st_mode) and home.st_uid == os.getuid() and not home.st_mode & 0o077
                            and stat.S_ISREG(token.st_mode) and token.st_uid == os.getuid()
                            and not token.st_mode & 0o077 and token.st_size > 0,
                            "local smoke requires its own private console home and emulator auth token")
                    # Connecting by explicit port must not start a replacement ADB server.
                    with socket.create_connection(("127.0.0.1", adb_port), timeout=1):
                        pass
                else:
                    run_root = Path(os.environ["RUNNER_TEMP"]).resolve(strict=True)
                    require(os.environ.get("RUNNER_ENVIRONMENT") == "github-hosted"
                            and android_home.parent.parent == run_root
                            and android_home.parent.name.startswith("bkpr-emulator.")
                            and android_home.name == "android" and Path.home().resolve() == android_home,
                            "connected smoke requires the hosted emulator's private console home")
                adb_env = {name: os.environ[name] for name in (
                    "ANDROID_USER_HOME", "ANDROID_EMULATOR_HOME", "ANDROID_AVD_HOME",
                    "LD_LIBRARY_PATH", "TESSDATA_PREFIX",
                ) if name in os.environ}
                adb_env.update(HOME=str(android_home), LANG="C")
                android = AndroidLab(unprivileged_native("adb"), unprivileged_native(aapt2),
                                     unprivileged_native("tesseract"), adb_port, adb_env, out, SIZE,
                                     receipt.setdefault("android", {}), serial=args.serial, local=args.local_emulator,
                                     keyboard=args.android_keyboard, terminal_only=args.android_terminal_only)
            else:
                client_name = "bkpr-foreground-pane" if args.watch else "bkpr-foreground-transport"
                client = freeze(args.client, bin_dir / client_name)
            owned = OwnedProcesses(private_env(root / "s"), root)
            try:
                if not args.remotes_only:
                    run(owned, tools, bkpr, bkprd, client, root, receipt, out if args.watch else None, android,
                        catalog=args.catalog, container=args.container_fixture)
                else:
                    versions = pair_versions(owned, bkpr, bkprd, Path(owned.env["HOME"]))
                    receipt["binaries"] = {exe.name: {"sha256": digest(exe), "version": versions.get(exe.name)}
                                           for exe in (bkpr, bkprd, client, tools["sshd"])}
                if args.watch and not args.container_fixture:
                    exercise_remotes(tools, bkpr, bkprd, client, root / "m", out, receipt)
            finally:
                previous = signal.pthread_sigmask(signal.SIG_BLOCK, STOP_SIGNALS)
                try:
                    try:
                        owned.close()
                    finally:
                        if (cleanup := root / "cleanup.json").is_file():
                            shutil.copyfile(cleanup, out / "cleanup.json")
                finally:
                    signal.pthread_sigmask(signal.SIG_SETMASK, previous)
        receipt["accepted"] = True
    except (OSError, RuntimeError, ValueError, KeyError, subprocess.SubprocessError) as error:
        receipt["error"] = str(error)
        raise SystemExit(f"foreground SSH smoke failed: {error}") from error
    finally:
        write_json(out / "acceptance.json", receipt)
    print(out / "acceptance.json")


if __name__ == "__main__":
    main()
