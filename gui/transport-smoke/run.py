#!/usr/bin/env python3
"""Smoke-test the foreground SSH client against a private native Bkpr.

The other scripts here and gui/rune/smoke/live.py share its fixture.

Run from the checkout as a non-root user (Linux, Python 3.11+, OpenSSH,
and util-linux with unprivileged user/mount namespace support):

  python3 -I gui/transport-smoke/run.py --pair target/debug \
      --client gui/transport/target/debug/bkpr-foreground-transport \
      --out target/smoke/foreground-ssh

Pass --catalog to check metadata-only discovery against the same private
OpenSSH fixture:

  python3 -I gui/transport-smoke/run.py --pair target/debug \
      --client gui/transport/target/debug/bkpr-foreground-transport \
      --catalog --out target/smoke/foreground-catalog

The fixture freezes the supplied artifacts. Output contains acceptance metadata,
never credentials.
On a host where sshd is outside PATH, pass --sshd /absolute/path/to/sshd.
"""

from __future__ import annotations

import argparse
from collections.abc import Callable
from contextlib import contextmanager
import errno
import hashlib
from itertools import islice
import json
import os
from pathlib import Path
import pwd
import select
import shutil
import signal
import socket
import stat
import struct
import subprocess
import sys
import tempfile
import time
import uuid

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scripts/showcase"))
sys.path.insert(0, str(Path(__file__).resolve().parent))

from runtime import OwnedProcesses, digest, native, process_identity, write_json

SESSION = "foreground-smoke"
WORKSPACE = "Transport fixture"
TITLE = "Daemon-owned SSH smoke pane"
MARKER = "BKPR FOREGROUND SSH SMOKE READY"
SIZE = {"cols": 80, "rows": 24, "cell_width": 8, "cell_height": 16}
COMMAND_TIMEOUT = 10
SSH_TIMEOUT = 35
STOP_SIGNALS = (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)
FIXED_SSH_ARGV = {b"helper": ("__remote-helper", "--stdio"), b"list": ("list",)}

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
import os
from pathlib import Path
import sys

if not all(os.isatty(fd) for fd in (0, 1, 2)):
    raise SystemExit('fixture pane has no PTY')
print(sys.argv[2], flush=True)
ready = Path(sys.argv[1])
ready.with_suffix('.tmp').write_text(str(os.getpid()))
ready.with_suffix('.tmp').replace(ready)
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


def tracked_process(owned: OwnedProcesses, process: subprocess.Popen, label: str) -> dict:
    identity = process_identity(process.pid)
    require(identity and owned.births.get(process.pid) == identity["birth"]
            and identity["state"] not in ("Z", "X"), f"{label} did not have a live owned process birth")
    return {"pid": process.pid, "birth": identity["birth"]}


def stable_inspect(inspect: dict, created: dict, cwd: Path, home: str) -> dict:
    registry = inspect["registry"]
    require(len(registry["workspaces"]) == 1, "unexpected number of native fixture workspaces")
    workspace, = registry["workspaces"]
    pane, = registry["panes"]
    pane_id = created["pane_id"]
    # The daemon lists the workspace's own chat window beside the fixture pane's.
    window, = (entry for entry in workspace["windows"] if entry["id"] == pane["window_id"])
    require(workspace["id"] == created["workspace_id"] and workspace["name"] == WORKSPACE,
            "inspect did not return the fixture workspace")
    require(window["layout"] == {"kind": "leaf", "pane_id": pane_id},
            "inspect did not return the fixture pane as the window's only leaf")
    expected = {"id": pane_id, "workspace_id": workspace["id"], "window_id": window["id"],
                "title": TITLE, "cwd": str(cwd), "home": home, "status": "running",
                "exit_code": None, "isolated_environment": True}
    require({key: pane[key] for key in expected} == expected,
            "inspect did not return the expected live fixture pane metadata")
    return {"workspace": workspace, "pane": expected, "chat_panes": registry.get("chat_panes", [])}


def without_chat(native: dict) -> dict:
    """What `stable_inspect` returns for a client without chat panes: the daemon hides the workspace's own chat."""
    workspace, (chat,) = native["workspace"], native["chat_panes"]
    require(chat["workspace_id"] == workspace["id"], "the native chat pane belongs to another workspace")
    chat_window, = (window for window in workspace["windows"] if window["id"] == chat["window_id"])
    require(chat_window["layout"] == {"kind": "chat", "pane_id": chat["id"]},
            "the native chat pane is not alone in its window")
    windows = [window for window in workspace["windows"] if window is not chat_window]
    return {**native, "workspace": {**workspace, "windows": windows}, "chat_panes": []}


def differences(seen: object, expected: object, path: str = "inspect"):
    """Name each field in which two inspections differ, with a short excerpt of both values."""
    if isinstance(seen, dict) and isinstance(expected, dict):
        for key in sorted(seen.keys() | expected.keys()):
            yield from differences(seen.get(key, "(missing)"), expected.get(key, "(missing)"), f"{path}.{key}")
    elif isinstance(seen, list) and isinstance(expected, list) and len(seen) == len(expected):
        for index, pair in enumerate(zip(seen, expected)):
            yield from differences(*pair, f"{path}[{index}]")
    elif seen != expected:
        if isinstance(seen, list) and isinstance(expected, list):
            path = f"{path} ({len(seen)} entries instead of {len(expected)})"
        yield f"{path}: {seen!r:.120} instead of {expected!r:.120}"


def require_inspect(seen: dict, expected: dict, message: str) -> None:
    if seen != expected:
        raise RuntimeError(f"{message}: {'; '.join(islice(differences(seen, expected), 4))}")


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
                  deadline: float, abandoned: Callable[[], bool]):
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
    with conn:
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
            source, output = fds
            with (owned.evidence / f"{label}-helper.stderr").open("xb") as err:
                helper = subprocess.Popen([bkpr, *argv], cwd=owned.env["HOME"],
                                          env=owned.env, start_new_session=True,
                                          stdin=source, stdout=output, stderr=err)
                owned.children.append((f"native-{message.decode('ascii')}", helper))
                owned.discover()
        finally:
            for fd in fds:
                os.close(fd)
        yield conn, helper


def finish_helper(conn, helper, deadline):
    status = helper.wait(timeout=max(0, deadline - time.monotonic()))
    conn.sendall(bytes([status if status >= 0 else 128 - status]))
    return status


def run_forced_helper(owned, listener, bkpr, label, deadline, abandoned):
    with forced_helper(owned, listener, bkpr, label, deadline, abandoned) as active:
        if active is None:
            return None
        conn, helper = active
        return finish_helper(conn, helper, deadline)


def start_sshd(owned: OwnedProcesses, listener: socket.socket, server: list[str], label: str,
               log_path: Path, abandoned: Callable[[], None]) -> subprocess.Popen:
    def accept():
        try:
            conn, peer = listener.accept()
        except BlockingIOError:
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
                client_env: dict[str, str], label: str, *, bridge: tuple[socket.socket, Path] | None = None
                ) -> tuple[int, str, str, str, int | None]:
    stdout, stderr, ssh_log = (owned.evidence / f"{label}.{ext}" for ext in ("out", "err", "sshd"))
    deadline = time.monotonic() + SSH_TIMEOUT
    with stdout.open("wb") as out, stderr.open("wb") as err:
        client = subprocess.Popen(list(map(str, argv)), cwd=client_env["HOME"], env=client_env,
                                  start_new_session=True, stdin=subprocess.DEVNULL, stdout=out, stderr=err)
        owned.children.append((f"{label}-client", client))
        owned.discover()

    def client_alive():
        if client.poll() is not None:
            raise RuntimeError(f"{label} client exited before connecting: {read_tail(stderr)}")

    sshd = start_sshd(owned, ssh_listener, server, label, ssh_log, client_alive)
    try:
        helper_status = run_forced_helper(
            owned, *bridge, label, deadline, lambda: client.poll() is not None or sshd.poll() is not None,
        ) if bridge else None
        code = client.wait(timeout=max(0, deadline - time.monotonic()))
        sshd.wait(timeout=max(0, deadline - time.monotonic()))
    except subprocess.TimeoutExpired as error:
        raise RuntimeError(f"{label} exceeded its SSH deadline: {read_tail(stderr)}; {read_tail(ssh_log)}") from error
    log = ssh_log.read_text(errors="replace")
    require("Remote protocol version" in log, f"{label}: native sshd did not start: {read_tail(ssh_log)}")
    return code, stdout.read_text(), stderr.read_text(), log, helper_status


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
    window, = (entry for entry in workspace["windows"] if entry["id"] == metadata["pane"]["window_id"])
    selection = ("--list-panes", selected["name"], "--expect-daemon-id", selected["daemon_id"])
    panes = successful("catalog-panes", b"helper", *selection, "--expect-session-id", selected["session_id"])
    require(panes == {"session": session, "workspaces": [{
        "workspace_id": workspace["id"], "workspace_name": workspace["name"], "panes": [{
            "window_id": window["id"], "window_name": window["name"],
            "pane_id": metadata["pane"]["id"], "title": metadata["pane"]["title"],
            "harness": None, "program_state": None, "repository": None,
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


def public_host_line(path: Path) -> str:
    return " ".join(path.read_text().split()[:2])


def pair_versions(owned: OwnedProcesses, bkpr: Path, bkprd: Path, cwd: Path) -> dict[str, str]:
    versions = {exe.name: owned.command([exe, "--version"], timeout=COMMAND_TIMEOUT, cwd=cwd,
                                        stdin=subprocess.DEVNULL).stdout.decode().strip()
                for exe in (bkpr, bkprd)}
    require(versions["bkpr"].split()[-1] == versions["bkprd"].split()[-1], "Bkpr pair version mismatch")
    return versions


def create_fixture_workspace(owned: OwnedProcesses, bkpr: Path, family: int, host: Path,
                             daemon: subprocess.Popen, defaults: dict, pane_ready: Path):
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
    created = request(owned, bkpr, family, endpoint, "workspace_create", name=WORKSPACE, initial=spec)
    wait_for(pane_ready.is_file, "daemon-owned PTY application readiness")
    pid = int(pane_ready.read_text())
    owned.discover()
    pane_birth = process_identity(pid)
    require(pane_birth and owned.births.get(pid) == pane_birth["birth"] and pane_birth["state"] not in ("Z", "X"),
            "PTY application is not a live owned process")
    inspect = request(owned, bkpr, family, endpoint, "inspect")
    return daemon_info, session, endpoint, created, pane_birth, stable_inspect(
        inspect, created, Path(defaults["cwd"]), defaults["home"])


def run(owned: OwnedProcesses, tools: dict[str, Path], bkpr: Path, bkprd: Path, client: Path,
        root: Path, receipt: dict, *, catalog: bool) -> None:
    cwd = Path(owned.env["HOME"])
    versions = pair_versions(owned, bkpr, bkprd, cwd)
    receipt["binaries"] = {exe.name: {"sha256": digest(exe), "version": versions.get(exe.name)}
                           for exe in (bkpr, bkprd, client, tools["sshd"])}
    ssh_root = root / "ssh"
    ssh_root.mkdir(mode=0o700)
    handoff = ssh_root / "stdio.sock"
    user, entry, sshd = prepare_ssh(owned, tools, ssh_root, handoff, bkpr, file_key=True,
                                    catalog=catalog, container=False)
    daemon, host, family = start_daemon(owned, bkpr, bkprd, cwd)
    pane_ready = root / "pane-ready"
    defaults = {"argv": [str(tools["python"]), "-IS", "-c", PANE, str(pane_ready), MARKER],
                "cwd": str(cwd), "home": str(cwd), "isolated_environment": True}
    daemon_info, session, endpoint, created, pane_birth, before = create_fixture_workspace(
        owned, bkpr, family, host, daemon, defaults, pane_ready,
    )
    pid = pane_birth["pid"]
    client_env = private_env(root / "c")

    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen(2)
        listener.setblocking(False)
        with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as bridge:
            bridge.bind(str(handoff))
            bridge.listen(1)
            bridge.setblocking(False)
            if catalog:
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
                    current = stable_inspect(request(owned, bkpr, family, endpoint, "inspect"), created, cwd, str(cwd))
                    require_inspect(current, before, "discovery changed native pane metadata or layout")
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
                    client_env, "correct-pin", bridge=(bridge, bkpr))
                if code != 0:
                    helper_log = root / "correct-pin-helper.stderr"
                    helper_error = read_tail(helper_log) if helper_log.is_file() else "native helper not started"
                    raise RuntimeError(f"correct pin client exited {code}: {stderr.strip()}; "
                                       f"forced helper stderr: {helper_error}; sshd log: {log[-4000:]}")
                require("Accepted publickey" in log and entry.is_file() and helper_status == 0,
                        "correct pin did not reach and cleanly close the fixed native SSH helper")

    success = {"authenticated": True, "session": session, "detached": True,
               "metadata": before, "pane_process": {"pid": pid, "birth": pane_birth["birth"]},
               "helper_exited": True}
    if not catalog:
        remote = json.loads(stdout)
        require(remote["session"] == session, "SSH session identity did not match the live native session")
        require_inspect(stable_inspect(remote["inspect"], created, cwd, str(cwd)), without_chat(before),
                        "remote inspect did not match the native metadata")
        require(remote["detached"] is True, "foreground transport did not report normal detach")
        scene = remote["pane"]
        require(scene["pane_id"] == created["pane_id"] and scene["size"] == SIZE and scene["scene_revision"] > 0,
                "remote scene did not identify the original pane, geometry and revision")
        sample = scene["sample"]
        require(1 <= len(sample) <= 4 and all(isinstance(row, str) and len(row) <= 32 for row in sample)
                and sample[0].rstrip() == MARKER, "remote scene did not contain the fixture PTY's printed marker")
        success["scene"] = scene
        require_inspect(stable_inspect(request(owned, bkpr, family, endpoint, "inspect"), created, cwd, str(cwd)),
                        before, "detach changed native pane metadata or layout")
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
    parser.add_argument("--client", type=Path, required=True, help="built bkpr-foreground-transport CLI")
    parser.add_argument("--catalog", action="store_true", help="check SSH session and pane discovery instead")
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
            client = freeze(args.client, bin_dir / "bkpr-foreground-transport")
            owned = OwnedProcesses(private_env(root / "s"), root)
            try:
                run(owned, tools, bkpr, bkprd, client, root, receipt,
                    catalog=args.catalog)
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
