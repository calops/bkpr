#!/usr/bin/env python3
"""Smoke-test foreground SSH clients against a private native Bkpr.

Run from the checkout as a non-root user (Linux, Python 3.11+, OpenSSH,
and util-linux with unprivileged user/mount namespace support):

  python3 -I gui/transport-smoke/run.py --pair target/debug \
      --client gui/transport/target/debug/bkpr-foreground-transport \
      --out target/smoke/foreground-ssh

Pass --watch with a built bkpr-foreground-pane as --client to check live
Slint presentation, Kitty image motion, and window-close detach in Xvfb
(Linux only). Watch mode also needs xdotool, xwininfo, ImageMagick 7 (magick),
and python-xlib.
Supply already-built matching bkpr/bkprd and the selected client. The fixture
freezes them, never installs anything, and records only acceptance metadata
and, in watch mode, screenshots of the private lab window.
On a host where sshd is outside PATH, pass --sshd /absolute/path/to/sshd.
"""

from __future__ import annotations

import argparse
import base64
from collections.abc import Callable
import errno
import fcntl
import hashlib
import json
import os
from pathlib import Path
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

from runtime import OwnedProcesses, digest, native, process_identity, write_json
from watch import ANCHOR_ROWS, CHANGING_ROWS, COLORS, GRAPHIC, NativeWindow

SESSION = "foreground-smoke"
WORKSPACE = "Transport fixture"
TITLE = "Daemon-owned SSH smoke pane"
MARKER = "BKPR FOREGROUND SSH SMOKE READY"
CHANGED_MARKER = "BKPR FOREGROUND SSH SMOKE CHANGED"
SIZE = {"cols": 80, "rows": 24, "cell_width": 8, "cell_height": 16}
COMMAND_TIMEOUT = 10
SSH_TIMEOUT = 35
STOP_SIGNALS = (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)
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
import sys

if not all(os.isatty(fd) for fd in (0, 1, 2)):
    raise SystemExit('fixture pane has no PTY')

def publish_ready():
    ready = Path(sys.argv[1])
    ready.with_suffix('.tmp').write_text(str(os.getpid()))
    ready.with_suffix('.tmp').replace(ready)

if len(sys.argv) > 3:
    fifo, config = sys.argv[3:]
    changing, anchor, colors, changed_marker, graphic = json.loads(config)
    columns = os.get_terminal_size(0).columns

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

    with open(fifo, 'r+b', buffering=0) as advance:
        print('\\x1b[?25l', end='')
        band(anchor, colors['anchor'])
        band(changing, colors['before'], sys.argv[2])
        _, graphic_row = graphic['anchors']['before']
        band(range(graphic_row, graphic_row + cell_rows), graphic['background'])
        pixels = base64.b64encode(bytes(graphic['rgb']) * side ** 2).decode('ascii')
        kitty(f'a=t,f=24,s={side},v={side},i={image_id},q=2;{pixels}')
        place('before')
        sys.stdout.flush()
        publish_ready()
        if advance.read(1) != b'!':
            raise SystemExit('invalid off-band fixture signal')
        band(changing, colors['after'], changed_marker)
        # Lowercase i deletes only the placement, not the retained image pixels.
        kitty(f'a=d,d=i,{placement}')
        place('after')
        sys.stdout.flush()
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
                     identity: dict, marker: str, view_count: int, stage: str) -> dict | None:
    scene = request(owned, bkpr, family, endpoint, "pane", pane_id=pane_id, request={"op": "inspect"})
    frame = scene["frame"]
    if frame is None:
        return None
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
            == (cell_cols * SIZE["cell_width"], cell_rows * SIZE["cell_height"]),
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
    require(frame["size"] == SIZE and scene["revision"] > 0,
            "observer altered the canonical pane geometry or received no scene")
    fd = os.open(f"/proc/{pid}/fd/0", os.O_RDONLY | os.O_NONBLOCK | os.O_NOCTTY)
    try:
        rows, cols, px, py = struct.unpack("4H", fcntl.ioctl(fd, termios.TIOCGWINSZ, bytes(8)))
    finally:
        os.close(fd)
    require((rows, cols) == (SIZE["rows"], SIZE["cols"]), "observer changed kernel PTY rows or columns")
    views = scene["views"]
    require(len(views) == view_count, f"expected {view_count} retained view(s); found {len(views)}")
    for view in views:
        policy = view["spec"]
        require(policy["visible"] is True and not any(policy[name] for name in ("interactive", "input", "clipboard")),
                "foreground observer obtained sizing, input or clipboard authority")
    require(scene["size_owner"] is None and scene["clipboard"] is None and not scene["clipboard_pending"],
            "foreground observer acquired a size owner or clipboard grant")
    writer = scene["writer"]
    require(writer and writer["queued_bytes"] == 0 and writer["active"] == 0 and not writer["receipts"],
            "input was accepted by the fixture PTY")
    return {"pane_id": pane_id, "pane_process": {"pid": pid, "birth": identity["birth"]},
            "size": frame["size"], "pty_geometry": {"rows": rows, "cols": cols, "pixel_width": px, "pixel_height": py},
            "scene_revision": scene["revision"], "marker": marker, "views": views, "size_owner": scene["size_owner"],
            "clipboard_pending": scene["clipboard_pending"], "input_receipts": len(writer["receipts"]),
            "kitty": {"resource": {**image_key, "sha256": hashlib.sha256(pixels).hexdigest()},
                      "placement": placement}}


def stable_inspect(inspect: dict, created: dict, cwd: Path, home: str) -> dict:
    registry = inspect["registry"]
    workspace, = registry["workspaces"]
    window, = workspace["windows"]
    pane, = registry["panes"]
    pane_id = created["pane_id"]
    require(workspace["id"] == created["workspace_id"] and workspace["name"] == WORKSPACE,
            "inspect did not return the fixture workspace")
    require(window["layout"] == {"kind": "leaf", "pane_id": pane_id},
            "inspect did not return the fixture pane as the window's only leaf")
    expected = {"id": pane_id, "workspace_id": workspace["id"], "window_id": window["id"],
                "title": TITLE, "cwd": str(cwd), "home": home, "status": "running",
                "exit_code": None, "isolated_environment": True}
    require({key: pane[key] for key in expected} == expected,
            "inspect did not return the expected live fixture pane metadata")
    return {"workspace": workspace, "pane": expected}


def prepare_ssh(owned: OwnedProcesses, tools: dict[str, Path], root: Path, handoff: Path):
    for path in ("/etc/ssh/sshrc", "/usr/local/etc/sshrc"):
        require(not os.path.lexists(path), f"refusing host-global {path}; use a disposable Linux host without it")
    for name in ("host", "wrong-host", "client"):
        owned.command([tools["ssh-keygen"], "-q", "-t", "ed25519", "-N", "", "-C", name,
                       "-f", root / name], timeout=COMMAND_TIMEOUT, cwd=root, stdin=subprocess.DEVNULL)

    user = f"bkpr-{uuid.uuid4().hex[:12]}"
    audit = root / "helper-entered"
    shell = root / "forced-shell"
    shell.write_text(f"#!{tools['python']} -IS\n" + f"""
from pathlib import Path
import socket
import sys

if sys.argv[1:] != ['-c', 'bkpr-fixture-helper']:
    raise SystemExit('only the fixed Bkpr helper is permitted')
Path({str(audit)!r}).touch(exist_ok=False)
with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as bridge:
    bridge.settimeout({SSH_TIMEOUT})
    bridge.connect({str(handoff)!r})
    socket.send_fds(bridge, [b'run'], [0, 1])
    status = bridge.recv(1)
if not status:
    raise SystemExit('fixed helper supervisor closed without a status')
raise SystemExit(status[0])
""")
    shell.chmod(0o500)
    passwd = root / "passwd"
    passwd.write_text(f"{user}:fixture:{os.getuid()}:{os.getgid()}:Fixture:{owned.env['HOME']}:{shell}\n")
    nss = root / "nsswitch.conf"
    nss.write_text("passwd: files\ngroup: files\nshadow: files\nhosts: files\n")
    empty = root / "empty-nscd"
    empty.mkdir(mode=0o700)
    authorized = root / "authorized_keys"
    authorized.write_text("restrict " + (root / "client.pub").read_text())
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
LogLevel DEBUG1
""")
    command = [tools["unshare"], "--map-current-user", "--mount", "--propagation", "private", "--keep-caps",
               tools["python"], "-IS", "-c", ENTER_NAMESPACE, os.readlink("/proc/self/ns/mnt"), passwd,
               nss, empty, user, shell, tools["setpriv"], tools["sshd"], "-i", "-e", "-f", sshd_config]
    return user, audit, list(map(str, command))


def run_forced_helper(owned: OwnedProcesses, listener: socket.socket, bkpr: Path,
                      client: subprocess.Popen, deadline: float, observe: Observe | None) -> int | None:
    # A one-ID user namespace sees the host's root-owned ancestors as overflow
    # UID. Pass only the SSH stdio descriptors to the fixed helper so its native
    # filesystem and peer-credential checks run under the original UID mapping.
    def accept():
        try:
            return (listener.accept()[0],)
        except BlockingIOError:
            return (None,) if client.poll() is not None else None

    conn, = wait_for(accept, "waiting for fixed SSH command", max(0, deadline - time.monotonic()))
    if conn is None:
        return None
    with conn:
        conn.settimeout(max(0, deadline - time.monotonic()))
        pid, uid, gid = struct.unpack("3i", conn.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
        owned.discover()
        identity = process_identity(pid)
        require(uid == os.getuid() and gid == os.getgid()
                and identity and owned.births.get(pid) == identity["birth"],
                "fixed SSH command was not an owned fixture process")
        message, fds, flags, _ = socket.recv_fds(conn, 3, 2, socket.MSG_CMSG_CLOEXEC)
        try:
            require(message == b"run" and len(fds) == 2 and not flags & (socket.MSG_TRUNC | socket.MSG_CTRUNC),
                    "invalid fixed SSH descriptor handoff")
            for fd in fds:
                mode = os.fstat(fd).st_mode
                require(stat.S_ISFIFO(mode) or stat.S_ISSOCK(mode), "SSH handed off unrelated descriptors")
            with (owned.evidence / "helper.stderr").open("xb") as err:
                helper = subprocess.Popen([bkpr, "__remote-helper", "--stdio"], cwd=owned.env["HOME"],
                                          env=owned.env, start_new_session=True,
                                          stdin=fds[0], stdout=fds[1], stderr=err)
                owned.children.append(("native-helper", helper))
                owned.discover()
        finally:
            for fd in fds:
                os.close(fd)
        if observe is not None:
            observe(client, helper, deadline)
        status = helper.wait(timeout=max(0, deadline - time.monotonic()))
        conn.sendall(bytes([status if status >= 0 else 128 - status]))
        return status


def ssh_attempt(owned: OwnedProcesses, ssh_listener: socket.socket, server: list[str], argv: list,
                client_env: dict[str, str], label: str, *, bridge: tuple[socket.socket, Path] | None = None,
                observe: Observe | None = None
                ) -> tuple[int, str, str, str, int | None]:
    stdout, stderr, ssh_log = (owned.evidence / f"{label}.{ext}" for ext in ("out", "err", "sshd"))
    deadline = time.monotonic() + SSH_TIMEOUT
    with stdout.open("wb") as out, stderr.open("wb") as err:
        client = subprocess.Popen(list(map(str, argv)), cwd=client_env["HOME"], env=client_env,
                                  start_new_session=True, stdin=subprocess.DEVNULL, stdout=out, stderr=err)
        owned.children.append((f"{label}-client", client))
        owned.discover()

    def accept():
        try:
            conn, peer = ssh_listener.accept()
        except BlockingIOError:
            if client.poll() is not None:
                raise RuntimeError(f"{label} client exited before connecting: {read_tail(stderr)}")
            return None
        if peer[0] != "127.0.0.1":
            conn.close()
            raise RuntimeError("unexpected SSH peer outside loopback")
        return conn

    with wait_for(accept, f"{label} client connection") as conn, ssh_log.open("wb") as log:
        conn.setblocking(True)
        # Inetd mode consumes this already-bound connection: no port handoff race
        # and no SSH server accepting unsolicited connections after the attempt.
        sshd = subprocess.Popen(server, cwd=owned.env["HOME"], env=owned.env, start_new_session=True,
                                stdin=conn, stdout=conn, stderr=log)
        owned.children.append((f"{label}-sshd", sshd))
        owned.discover()
    try:
        helper_status = run_forced_helper(owned, *bridge, client, deadline, observe) if bridge else None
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


def run(owned: OwnedProcesses, tools: dict[str, Path], bkpr: Path, bkprd: Path, client: Path,
        root: Path, receipt: dict, watch_output: Path | None) -> None:
    cwd = Path(owned.env["HOME"])
    client_env = private_env(root / "c")
    versions = {exe.name: owned.command([exe, "--version"], timeout=COMMAND_TIMEOUT, cwd=cwd,
                                        stdin=subprocess.DEVNULL).stdout.decode().strip()
                for exe in (bkpr, bkprd)}
    require(versions["bkpr"].split()[-1] == versions["bkprd"].split()[-1], "Bkpr pair version mismatch")
    receipt["binaries"] = {exe.name: {"sha256": digest(exe), "version": versions.get(exe.name)}
                           for exe in (bkpr, bkprd, client, tools["sshd"])}
    ssh_root = root / "ssh"
    ssh_root.mkdir(mode=0o700)
    handoff = ssh_root / "stdio.sock"
    user, entry, sshd = prepare_ssh(owned, tools, ssh_root, handoff)
    daemon, host, family = start_daemon(owned, bkpr, bkprd, cwd)
    daemon_info = request(owned, bkpr, family, host, "daemon_info")["daemon"]
    require(daemon_info["pid"] == daemon.pid, "private host socket did not identify the owned daemon")
    pane_ready = root / "pane-ready"
    defaults = {"argv": [str(tools["python"]), "-IS", "-c", PANE, str(pane_ready), MARKER],
                "cwd": str(cwd), "home": str(cwd), "isolated_environment": True}
    if watch_output is not None:
        advance = root / "pane-advance"
        os.mkfifo(advance, 0o600)
        defaults["argv"].extend((str(advance), json.dumps(
            [list(CHANGING_ROWS), list(ANCHOR_ROWS), COLORS, CHANGED_MARKER, GRAPHIC],
        )))
    opened = request(owned, bkpr, family, host, "session_open", name=SESSION, defaults=defaults, initial=None)
    endpoint = Path(opened["socket"])
    expected_socket = host.parent / hashlib.sha256(SESSION.encode()).hexdigest() / "s"
    require(endpoint == expected_socket and endpoint.is_socket(), "unexpected session endpoint outside the fixture")
    session = opened["session"]
    require(session["daemon_id"] == daemon_info["daemon_id"] and session["name"] == SESSION,
            "native session not owned by the fixture daemon")
    spec = {**defaults, "title": TITLE, "size": SIZE}
    created = request(owned, bkpr, family, endpoint, "workspace_create", name=WORKSPACE, initial=spec)
    wait_for(pane_ready.is_file, "daemon-owned PTY application readiness")
    pid = int(pane_ready.read_text())
    owned.discover()
    pane_birth = process_identity(pid)
    require(pane_birth and owned.births.get(pid) == pane_birth["birth"] and pane_birth["state"] not in ("Z", "X"),
            "PTY application is not a live owned process")
    before = stable_inspect(request(owned, bkpr, family, endpoint, "inspect"), created, cwd, str(cwd))
    observe = None
    if watch_output is not None:
        receipt["watch"] = watch_receipt = {"display": "isolated Xvfb, Linux"}
        window = NativeWindow(owned, tools, client_env, watch_output, SIZE)

        def watch_state(marker: str, view_count: int, stage: str) -> dict | None:
            return pane_watch_state(owned, bkpr, family, endpoint, created["pane_id"],
                                    pane_birth, marker, view_count, stage)

        watch_receipt["before_attach"] = initial = wait_for(
            lambda: watch_state(MARKER, 0, "before"), "initial native scene")

        def observe(client_process, helper, deadline):
            helper_birth = process_identity(helper.pid)
            require(helper_birth and owned.births.get(helper.pid) == helper_birth["birth"],
                    "native helper did not have an owned process birth")
            watch_receipt["helper_process"] = {"pid": helper.pid, "birth": helper_birth["birth"]}
            window_id = window.find(client_process, deadline)
            watch_receipt["initial_render"] = before_frame = window.capture(client_process, window_id, "before", deadline)
            watch_receipt["connected_initial"] = attached = watch_state(MARKER, 1, "before")
            require(attached is not None and attached["pty_geometry"] == initial["pty_geometry"],
                    "initial observer frame did not map to the original PTY")
            require(attached["kitty"] == initial["kitty"], "observer changed the initial native Kitty resource")
            require(helper.poll() is None, "native helper closed before the off-band PTY change")
            fd = os.open(advance, os.O_WRONLY | os.O_NONBLOCK)
            try:
                triggered_at = time.monotonic_ns()
                require(os.write(fd, b"!") == 1, "failed to signal the private pane")
            finally:
                os.close(fd)
            watch_receipt["off_band_change"] = {"method": "private FIFO", "monotonic_ns": triggered_at}
            watch_receipt["updated_render"] = after_frame = window.capture(client_process, window_id, "after", deadline)
            require(before_frame["sampled_monotonic_ns"] < triggered_at < after_frame["sampled_monotonic_ns"],
                    "the native frames were not captured on either side of the private PTY signal")
            watch_receipt["connected_changed"] = changed = watch_state(CHANGED_MARKER, 1, "after")
            require(changed is not None and changed["scene_revision"] > attached["scene_revision"]
                    and changed["views"][0]["id"] == attached["views"][0]["id"]
                    and changed["pty_geometry"] == initial["pty_geometry"],
                    "updated frame did not advance on the original read-only view and PTY")
            require(changed["kitty"]["resource"] == attached["kitty"]["resource"],
                    "the move did not reuse the original Kitty image generation and pixels")
            require(before_frame["size"] == after_frame["size"],
                    "native X11 window geometry changed between marker frames")
            require(helper.poll() is None and client_process.poll() is None,
                    "client or SSH helper exited before the native close request")
            window.close(window_id, client_process.pid)
            watch_receipt["window_close"] = "WM_DELETE_WINDOW"

    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen(2)
        listener.setblocking(False)
        config = root / "client.json"
        write_json(config, {"address": f"127.0.0.1:{listener.getsockname()[1]}", "username": user,
                            "remote_bkpr_bin": str(bkpr)})
        argv = [client, "--config", config, "--private-key", ssh_root / "client", "--session", SESSION,
                "--pane", created["pane_id"], "--pin"]
        code, stdout, stderr, log, _ = ssh_attempt(owned, listener, sshd, [*argv, ssh_root / "wrong-host.pub"],
                                                   client_env, "wrong-pin")
        require(code > 0 and not stdout.strip() and "SSH host key pin mismatch" in stderr,
                f"wrong host pin was not specifically refused (exit {code}): {stderr.strip()}")
        require(not entry.exists() and "userauth-request" not in log and "Accepted publickey" not in log,
                "wrong host pin reached SSH user authentication or the helper")
        receipt["wrong_pin"] = {"refused": True, "authenticated": False, "helper_entered": False}
        with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as bridge:
            bridge.bind(str(handoff))
            bridge.listen(1)
            bridge.setblocking(False)
            code, stdout, stderr, log, helper_status = ssh_attempt(
                owned, listener, sshd, [*argv, ssh_root / "host.pub"],
                client_env, "correct-pin", bridge=(bridge, bkpr), observe=observe)
        if code != 0:
            helper_log = root / "helper.stderr"
            helper_error = read_tail(helper_log) if helper_log.is_file() else "native helper not started"
            raise RuntimeError(f"correct pin client exited {code}: {stderr.strip()}; "
                               f"forced helper stderr: {helper_error}; sshd log: {log[-4000:]}")
        require("Accepted publickey" in log and entry.is_file() and helper_status == 0,
                "correct pin did not reach and cleanly close the fixed native SSH helper")

    success = {"authenticated": True, "session": session, "detached": True,
               "metadata": before, "pane_process": {"pid": pid, "birth": pane_birth["birth"]},
               "helper_exited": True}
    if watch_output is not None:
        window.require_closed(watch_receipt["initial_render"]["window_id"])
        helper_process = watch_receipt["helper_process"]
        ended = process_identity(helper_process["pid"])
        require(not ended or ended["birth"] != helper_process["birth"],
                "native SSH helper still exists after the window closed")
        watch_receipt["after_detach"] = detached = watch_state(CHANGED_MARKER, 0, "after")
        require(detached is not None and detached["pty_geometry"] == initial["pty_geometry"],
                "window close did not leave the original PTY and its updated frame in place")
        require(detached["kitty"] == watch_receipt["connected_changed"]["kitty"],
                "window close disturbed the retained Kitty image or its final placement")
        watch_receipt["helper_reaped_before_daemon_shutdown"] = True
    else:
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
    require(stable_inspect(request(owned, bkpr, family, endpoint, "inspect"), created, cwd, str(cwd)) == before,
            "detach changed native pane metadata or layout")
    require((after := process_identity(pid)) and after["birth"] == pane_birth["birth"]
            and after["state"] not in ("Z", "X") and daemon.poll() is None,
            "detach did not leave the original pane process and daemon alive")
    receipt["correct_pin"] = success
    request(owned, bkpr, family, host, "daemon_shutdown", daemon_id=daemon_info["daemon_id"])
    require(daemon.wait(timeout=COMMAND_TIMEOUT) == 0, "private daemon did not shut down cleanly")
    receipt["daemon_shutdown"] = True


def interrupt(signum, _frame):
    for sig in STOP_SIGNALS:
        signal.signal(sig, signal.SIG_IGN)
    raise InterruptedError(f"caught {signal.Signals(signum).name}")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--pair", type=Path, required=True, help="directory containing matching native bkpr and bkprd")
    parser.add_argument("--client", type=Path, required=True, help="built foreground inspect or Slint lab executable")
    parser.add_argument("--watch", action="store_true", help="exercise the Slint lab in an isolated Xvfb")
    parser.add_argument("--sshd", default="sshd", help="native OpenSSH server executable (default: find sshd on PATH)")
    parser.add_argument("--out", type=Path, required=True, help="new directory for acceptance.json and cleanup.json")
    args = parser.parse_args()
    if (sys.platform != "linux" or not os.getuid() or os.getuid() != os.geteuid()
            or os.getgid() != os.getegid() or "SUDO_UID" in os.environ):
        parser.error("requires the current unprivileged Linux user (no root, sudo or set-ID)")
    if not hasattr(os, "pidfd_open") or not hasattr(signal, "pidfd_send_signal"):
        parser.error("requires Linux pidfd support for owned-process cleanup")
    os.umask(0o077)
    for sig in STOP_SIGNALS:
        signal.signal(sig, interrupt)
    tools = {name: unprivileged_native(name) for name in ("ssh-keygen", "unshare", "setpriv")}
    tools["sshd"] = unprivileged_native(args.sshd)
    tools["python"] = unprivileged_native(sys.executable)
    if args.watch:
        tools.update((name, unprivileged_native(name)) for name in ("Xvfb", "xdotool", "xwininfo", "magick"))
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
            client_name = "bkpr-foreground-pane" if args.watch else "bkpr-foreground-transport"
            client = freeze(args.client, bin_dir / client_name)
            owned = OwnedProcesses(private_env(root / "s"), root)
            try:
                run(owned, tools, bkpr, bkprd, client, root, receipt, out if args.watch else None)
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
