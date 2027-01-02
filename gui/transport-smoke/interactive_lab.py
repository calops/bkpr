"""Provision the streamed test lab, or send an attention event to a running lab."""

import argparse
import contextlib
import json
import os
from pathlib import Path
import shlex
import shutil
import signal
import socket
import socketserver
import stat
import subprocess
import sys
from types import SimpleNamespace

from channels import channel_commands, channel_console, seed_history
from push import (ADB_PORT, SERIAL, SSH_PORT, SESSION, WORKSPACE, AndroidLab, Host, OwnedProcesses,
                  certificate, configure_ntfy, enroll, foreground_control, native, private_env,
                  private_network, require, run_server, start_distributor_settings, wait_for)


def attention_socket(stream_dir):
    return stream_dir.resolve() / ".active/attention.sock"


def discover_stream():
    candidates = []
    for path in sorted(Path("/tmp").glob("bkpr-mobile-lab.*")):
        with contextlib.suppress(FileNotFoundError, PermissionError):
            info = path.lstat()
            if (stat.S_ISDIR(info.st_mode) and stat.S_IMODE(info.st_mode) == 0o700
                    and info.st_uid == os.getuid() and attention_socket(path).is_socket()):
                candidates.append(path)
    if not candidates:
        raise SystemExit("No ready Android test lab found. Start the lab or pass its printed stream directory.")
    if len(candidates) != 1:
        paths = "\n".join(map(str, candidates))
        raise SystemExit(f"Multiple Android test labs found. Pass one of these paths to just android-notify:\n{paths}")
    return candidates[0]


def serve_attention(stream_dir, host):
    class Attention(socketserver.StreamRequestHandler):
        def handle(self):
            with contextlib.suppress(BrokenPipeError, ConnectionResetError):
                self._reply()

        def _reply(self):
            self.connection.settimeout(3)
            if self.rfile.readline(32) != b"attention\n":
                return
            try:
                before = {record["id"] for record in host.records()}
                host.emit("working")
                host.emit("attention")
                record = wait_for(lambda: next((row for row in host.records() if row["id"] not in before), None),
                                  "No new attention record committed")
                result = {"record_id": record["id"], "sequence": record["sequence"]}
            except (OSError, RuntimeError) as error:
                result = {"error": str(error)}
            self.wfile.write(json.dumps(result).encode() + b"\n")

    path = attention_socket(stream_dir)
    with socketserver.UnixStreamServer(str(path), Attention) as server:
        command = shlex.join(["just", "android-notify", str(stream_dir)])
        print(f"Android test lab ready: {SESSION} / {WORKSPACE}; ntfy paired.\nSend test attention: {command}", flush=True)
        server.serve_forever()


def send_attention(stream_dir):
    with socket.socket(socket.AF_UNIX) as connection:
        connection.settimeout(60)
        try:
            connection.connect(str(attention_socket(stream_dir)))
        except (FileNotFoundError, ConnectionRefusedError, NotADirectoryError):
            raise SystemExit(f"No running Android test lab at {stream_dir}. "
                             "Run just android-notify without a path to auto-detect it.") from None
        connection.sendall(b"attention\n")
        with connection.makefile("rb") as response:
            reply = json.load(response)
    require("error" not in reply, reply.get("error"))
    print(json.dumps(reply))


def second_user_client(host):
    """Sign in to the session at `host` again over its SSH server, and return what runs channel requests there."""
    root = host.root
    host.owned.command([native("ssh-keygen"), "-q", "-t", "ed25519", "-N", "", "-f", root / "client"])
    with (root / "authorized_keys").open("ab") as keys:
        keys.write(b"restrict " + (root / "client.pub").read_bytes())
    env = private_env(root / "chat-user")
    console = channel_console(host.bkpr, native("ssh"), root, SSH_PORT, "bkpr-push-fixture", host.session, env)

    def attempt(label, source):
        result = subprocess.run(console, cwd=env["HOME"], env=env, stdin=source, capture_output=True, timeout=60)
        require(result.returncode == 0, f"{label} failed over private SSH: {result.stderr.decode(errors='replace')}")
        return result.stdout.decode()

    def commands(label, requests):
        return channel_commands(attempt, label, host.session, requests)

    return commands


def seed_chat(host):
    seed_history(second_user_client(host), host.pane_state()["workspace_id"])


def run(pair, stream_dir):
    private_network()
    require(os.environ.get("ANDROID_SERIAL") == SERIAL and os.environ.get("ANDROID_ADB_SERVER_PORT") == str(ADB_PORT),
            "Expected the private test lab ADB server")
    sdk = Path(os.environ["BKPR_ANDROID_EMULATOR_SDK"])
    distributor = Path(os.environ["BKPR_ANDROID_NTFY_APK"])
    server = Path(os.environ["BKPR_ANDROID_NTFY_SERVER"])

    def terminate(_signal, _frame):
        raise SystemExit(0)

    signal.signal(signal.SIGTERM, terminate)
    root = Path(os.environ["BKPR_ANDROID_LAB_ROOT"])
    require(root.is_dir() and not any(root.iterdir()), "Expected an empty private lab root")
    receipt = {}
    owned = OwnedProcesses(private_env(root / "e"), root)
    lab = AndroidLab(sdk / "platform-tools/adb", Path(shutil.which("tesseract")), ADB_PORT,
                     os.environ.copy(), root, serial=SERIAL, avd="bkpr-local")
    try:
        lab.verify_emulator()
        require(lab.receipt["sdk"] == "35" and lab.installed(), "Expected the lab's API 35 foreground app")
        ca, cert, key = certificate(root, owned)
        run_server(SimpleNamespace(server=server), root, owned, ca, cert, key)
        start_distributor_settings(lab, owned, ca, distributor)
        configure_ntfy(lab)
        host = Host(pair, owned, root, ca, receipt)
        enroll(lab, host, receipt, enable_session=True)
        seed_chat(host)
        lab.key("BACK")
        session = foreground_control(lab, SESSION, save="sessions-ready")
        lab.tap(session)
        foreground_control(lab, WORKSPACE, save="workspace-ready", text_only=True)
        lab.key("BACK")
        foreground_control(lab, "Manage sessions", edge="bottom")
        serve_attention(stream_dir, host)
    except Exception:
        for log in sorted(root.glob("*.log")):
            lines = log.read_text(errors="replace").splitlines()
            if lines:
                print(f"{log.name}:\n" + "\n".join(lines[-20:]), file=sys.stderr)
        raise
    finally:
        owned.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    subparsers = parser.add_subparsers(dest="action", required=True)
    start = subparsers.add_parser("run")
    start.add_argument("pair", type=Path)
    start.add_argument("stream_dir", type=Path)
    notify = subparsers.add_parser("notify")
    notify.add_argument("stream_dir", type=Path, nargs="?")
    args = parser.parse_args()
    if args.action == "notify":
        send_attention(args.stream_dir or discover_stream())
    else:
        run(args.pair.resolve(), args.stream_dir.resolve())


if __name__ == "__main__":
    main()
