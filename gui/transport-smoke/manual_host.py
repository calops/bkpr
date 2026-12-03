#!/usr/bin/env python3
"""Serve the selected private Android emulator until stopped; never drive its UI."""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import pwd
import re
import selectors
import signal
import socket
import stat
import subprocess
import sys
import tempfile
import time
import uuid

sys.dont_write_bytecode = True
SCRIPT = Path(__file__).resolve()
sys.path.insert(0, str(SCRIPT.parent))

from run import (
    COMMAND_TIMEOUT,
    MARKER,
    SESSION,
    STOP_SIGNALS,
    TITLE,
    WORKSPACE,
    OwnedProcesses,
    create_fixture_workspace,
    freeze,
    pair_versions,
    prepare_ssh,
    private_env,
    public_host_line,
    request,
    require,
    spawn_sshd,
    start_daemon,
    unprivileged_native,
)
from android import device_public_line, read_device_public_key, select_emulator

MAX_CONNECTIONS = 16
PANE = """
import os
from pathlib import Path
import sys
import time

if not all(os.isatty(fd) for fd in (0, 1, 2)):
    raise SystemExit('fixture pane has no PTY')
print(sys.argv[2])
print('Read-only lab. Device input does not reach this PTY.')
ready = Path(sys.argv[1])
ready.with_suffix('.tmp').write_text(str(os.getpid()))
ready.with_suffix('.tmp').replace(ready)
while True:
    print(time.strftime('\\rLive daemon pane  %H:%M:%S UTC', time.gmtime()), end='', flush=True)
    time.sleep(1)
"""


def wait_for_device_key(adb_path: str, port: int, serial: str, avd: str) -> bytes:
    require(re.fullmatch(r"emulator-[0-9]+", serial), "specify an emulator serial, not a physical device")
    require(1024 <= port <= 65535 and port != 5037, "select the private, nondefault ADB port")
    android_home = Path(os.environ["ANDROID_USER_HOME"]).resolve(strict=True)
    home = android_home.stat()
    account_home = Path(pwd.getpwuid(os.getuid()).pw_dir).resolve()
    require(stat.S_ISDIR(home.st_mode) and home.st_uid == os.getuid() and not home.st_mode & 0o077
            and android_home != account_home, "ANDROID_USER_HOME must be the owned private emulator directory")
    adb_env = {"HOME": str(android_home), "ANDROID_USER_HOME": str(android_home), "LANG": "C",
               "ADB_USB": "0", "ADB_MDNS": "0"}
    server = (unprivileged_native(adb_path), "-H", "127.0.0.1", "-P", str(port))

    def command(label: str, *argv) -> bytes:
        result = subprocess.run(argv, env=adb_env, stdin=subprocess.DEVNULL,
                                capture_output=True, timeout=COMMAND_TIMEOUT)
        require(result.returncode == 0, f"Android {label} failed (exit {result.returncode})")
        return result.stdout

    with socket.create_connection(("127.0.0.1", port), timeout=COMMAND_TIMEOUT):
        pass
    adb, identity = select_emulator(command, server, serial, avd)

    def shell(label: str, *argv: str) -> str:
        return command(label, *adb, "shell", "-T", *argv).decode().strip()

    print(f"On {serial} ({avd}), open the foreground app and tap Create device key.\n"
          "Waiting for the app's public export; no private key is copied.", flush=True)
    while True:
        if public := read_device_public_key(shell):
            require(select_emulator(command, server, serial, avd)[1] == identity,
                    "Selected emulator changed during public key export")
            return public
        time.sleep(0.5)


def serve_connections(owned: OwnedProcesses, listener: socket.socket, server: list[str],
                      daemon_pid: int, pane_pid: int) -> None:
    with selectors.DefaultSelector() as events:
        events.register(listener, selectors.EVENT_READ)

        def watch(pid: int, label: str, child: subprocess.Popen | None = None):
            fd = os.pidfd_open(pid)
            try:
                events.register(fd, selectors.EVENT_READ, (label, child))
            except BaseException:
                os.close(fd)
                raise

        try:
            watch(daemon_pid, "private daemon")
            watch(pane_pid, "private pane")
            while True:
                for key, _ in events.select():
                    if key.data is None:
                        try:
                            conn, _ = listener.accept()
                        except BlockingIOError:
                            continue
                        with conn:
                            if len(events.get_map()) < MAX_CONNECTIONS + 3:
                                conn.setblocking(True)
                                child = spawn_sshd(owned, conn, server, sys.stderr)
                                owned.children.append(("sshd", child))
                                watch(child.pid, "sshd", child)
                        continue
                    label, child = key.data
                    if child is None:
                        raise RuntimeError(f"{label} exited while serving Android")
                    child.wait()
                    events.unregister(key.fd)
                    os.close(key.fd)
                    owned.children.remove((label, child))
        finally:
            for key in events.get_map().values():
                if key.data is not None:
                    os.close(key.fd)


def serve(pair: Path) -> None:
    status = dict(line.split(":", 1) for line in Path("/proc/self/status").read_text().splitlines())
    require(Path("/.dockerenv").is_file() and int(status["CapEff"], 16) == 0
            and status["NoNewPrivs"].strip() == "1", "use the restricted private host container")
    public = device_public_line(sys.stdin.buffer.readline(513))
    tools = {name: unprivileged_native(path) for name, path in {
        "python": sys.executable, "ssh-keygen": "/usr/bin/ssh-keygen", "sshd": "/usr/sbin/sshd",
    }.items()}

    def stop(_signal, _frame):
        # selectors retries InterruptedError; use a distinct shutdown signal.
        raise KeyboardInterrupt

    for sig in STOP_SIGNALS:
        signal.signal(sig, stop)
    cleanup = None
    clean_shutdown = False
    try:
        with tempfile.TemporaryDirectory(prefix="bkm.", dir="/tmp") as directory:
            root = Path(directory)
            bkpr = freeze(pair / "bkpr", root / "bkpr")
            bkprd = freeze(pair / "bkprd", root / "bkprd")
            owned = OwnedProcesses(private_env(root / "s"), root)
            try:
                cwd = Path(owned.env["HOME"])
                versions = pair_versions(owned, bkpr, bkprd, cwd)
                ssh_root = root / "ssh"
                ssh_root.mkdir(mode=0o700)
                (ssh_root / "authorized_keys").write_bytes(b"restrict " + public + b"\n")
                user, _, server = prepare_ssh(owned, tools, ssh_root, None, bkpr, file_key=False,
                                              catalog=True, container=True)
                daemon, host, family = start_daemon(owned, bkpr, bkprd, cwd)
                pane_ready = root / "pane-ready"
                defaults = {"argv": [str(tools["python"]), "-IS", "-c", PANE, str(pane_ready), MARKER],
                            "cwd": str(cwd), "home": str(cwd), "isolated_environment": True}
                daemon_info, _, _, _, pane_birth, _ = create_fixture_workspace(
                    owned, bkpr, family, host, daemon, defaults, pane_ready,
                )
                with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as listener:
                    listener.bind(("127.0.0.1", 0))
                    listener.setblocking(False)
                    listener.listen(MAX_CONNECTIONS)
                    profile = {"address": f"10.0.2.2:{listener.getsockname()[1]}", "username": user,
                               "remote_bkpr_bin": str(bkpr), "public_host_key": public_host_line(ssh_root / "host.pub")}
                    details = json.dumps(profile, indent=2)
                    (Path(pwd.getpwnam(user).pw_dir) / "profile.json").write_text(details + "\n")
                    print(f"\nPrivate Android SSH host ready ({versions['bkpr']}).\n{details}\n\n"
                          "Enter these in Set up host (or Edit host if replacing a prior run), save,\n"
                          "then tap Connect yourself. Choose:\n"
                          f"  {SESSION} > {WORKSPACE} > {TITLE}\n"
                          "Ctrl+C stops only this private host.\n", flush=True)
                    try:
                        serve_connections(owned, listener, server, daemon.pid, pane_birth["pid"])
                    except KeyboardInterrupt:
                        pass
                request(owned, bkpr, family, host, "daemon_shutdown", daemon_id=daemon_info["daemon_id"])
                require(daemon.wait(timeout=COMMAND_TIMEOUT) == 0, "private daemon shutdown failed")
                clean_shutdown = True
            finally:
                signal.pthread_sigmask(signal.SIG_BLOCK, STOP_SIGNALS)
                try:
                    cleanup = owned.close()
                except RuntimeError:
                    cleanup = json.loads((root / "cleanup.json").read_text())
                    raise
    finally:
        if cleanup is not None:
            print("Private SSH host cleanup: " + json.dumps({"daemon_shutdown": clean_shutdown,
                  "survivors": cleanup["survivors"]}), flush=True)


def launch(pair: Path, image: str, adb: str, port: int, serial: str, avd: str) -> None:
    docker = unprivileged_native("docker")
    require(stat.S_ISSOCK(Path("/var/run/docker.sock").stat().st_mode), "local Docker socket is required")
    pair = pair.resolve(strict=True)
    for exe in ("bkpr", "bkprd"):
        unprivileged_native(pair / exe)
    token = uuid.uuid4().hex
    name = f"bkpr-android-{token[:12]}"
    docker_env = {"LANG": "C", "PATH": os.defpath}
    command = [str(docker), "--config", f"/tmp/bkpr-docker-{token}", "--host", "unix:///var/run/docker.sock"]
    subprocess.run([*command, "image", "inspect", image], env=docker_env, stdin=subprocess.DEVNULL,
                   stdout=subprocess.DEVNULL, check=True, timeout=COMMAND_TIMEOUT)
    public = wait_for_device_key(adb, port, serial, avd)
    repo = SCRIPT.parents[2]
    for source in (SCRIPT.parent, repo / "scripts/showcase", pair):
        require("," not in str(source), "fixture bind mount paths cannot contain commas")
    print(f"Starting disposable container {name}. If the runner is interrupted uncleanly,\n"
          f"stop this exact fixture with: docker stop -t 25 {name}", flush=True)
    argv = [*command, "run", "--pull=never", "--rm", "--init", "--interactive", "--name", name,
            "--stop-timeout=25", "--sig-proxy=true", "--read-only", "--cap-drop=ALL",
            "--security-opt=no-new-privileges", "--network=host", "--pids-limit=96", "--log-driver=none",
            "--tmpfs", "/tmp:rw,exec,nosuid,nodev,size=1024m",
            "--mount", "type=bind,src=/nix/store,dst=/nix/store,readonly",
            "--mount", f"type=bind,src={SCRIPT.parent},dst=/src/gui/transport-smoke,readonly",
            "--mount", f"type=bind,src={repo / 'scripts/showcase'},dst=/src/scripts/showcase,readonly",
            "--mount", f"type=bind,src={pair},dst=/lab/pair,readonly",
            "--entrypoint", "/usr/bin/python3", image, "-I", f"/src/gui/transport-smoke/{SCRIPT.name}",
            "--serve", "--pair", "/lab/pair"]
    reader, writer = os.pipe()
    with os.fdopen(writer, "wb") as stream:
        stream.write(public + b"\n")
    os.dup2(reader, 0)
    os.close(reader)
    os.execve(docker, argv, docker_env)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pair", required=True, type=Path, help="directory containing matching native bkpr and bkprd")
    parser.add_argument("--image", default="bkpr-ssh-fixture:manual", help="existing local SSH fixture image")
    parser.add_argument("--adb", default="adb", help="native adb executable (default: find on PATH)")
    parser.add_argument("--adb-port", type=int, help="explicit private ADB server port")
    parser.add_argument("--serial", help="explicit private emulator serial")
    parser.add_argument("--avd", help="expected private AVD name")
    parser.add_argument("--serve", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
    if (sys.platform != "linux" or not os.getuid() or os.getuid() != os.geteuid()
            or os.getgid() != os.getegid() or "SUDO_UID" in os.environ):
        parser.error("requires the current unprivileged Linux user (no root, sudo or set-ID)")
    if not hasattr(os, "pidfd_open") or not hasattr(signal, "pidfd_send_signal"):
        parser.error("requires Linux pidfd support for owned-process cleanup")
    os.umask(0o077)
    try:
        if args.serve:
            serve(args.pair)
        else:
            if args.adb_port is None or not args.serial or not args.avd:
                parser.error("pass --adb-port, --serial and --avd for the owned emulator")
            launch(args.pair, args.image, args.adb, args.adb_port, args.serial, args.avd)
    except (InterruptedError, KeyboardInterrupt):
        raise SystemExit(130) from None
    except (OSError, RuntimeError, ValueError, KeyError, subprocess.SubprocessError) as error:
        raise SystemExit(f"Private Android SSH host failed: {error}") from error


if __name__ == "__main__":
    main()
