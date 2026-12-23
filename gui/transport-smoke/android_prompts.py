"""Verify role and channel join consent and exact clipboard bytes on a fresh isolated Android device.

Run inside private user/mount/network/PID namespaces with the mobile-android-lab
shell. Uses real OpenSSH, AndroidKeyStore, ClipboardManager and the native daemon;
no real harness or model/provider service is invoked.
"""

import argparse
import base64
import contextlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parent))

from run import private_env, require, wait_for
from android import PACKAGE
from prompts import exercise_channel_join
from push import boot_device, foreground_control, install, private_network, tap_foreground
from push_host import Host, SESSION, SSH_PORT, WORKSPACE
from runtime import OwnedProcesses, digest, native, write_json

EXPECTED = "first paragraph\n\nπ 🐝 e\u0301\0last line\n".encode()


def trigger(host, command):
    with host.fifo.open("w") as stream:
        stream.write(command + "\n")


def processed(host, command):
    return wait_for(lambda: host.pane_state().get("title") == f"processed-{command}",
                    f"native actor completion for {command}", 30)


def clipboard_reply(raw):
    if not raw:
        return None
    require(raw.startswith(b"\x1b]52;"), f"Unexpected device response framing: {raw.hex()}")
    _, separator, encoded = raw[5:].partition(b";")
    require(separator, "Clipboard response omitted its selection separator")
    if encoded.endswith(b"\x07"):
        encoded = encoded[:-1]
    elif encoded.endswith(b"\x1b\\"):
        encoded = encoded[:-2]
    else:
        raise RuntimeError("Clipboard response was not completely framed")
    return base64.b64decode(encoded, validate=True)


def exercise(args, root, owned, proof):
    host_root = root / "h"
    host_root.mkdir(mode=0o700, exist_ok=True)
    ca = host_root / "ca.pem"
    owned.command([native("openssl"), "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
                   "-subj", "/CN=Bkpr private consent fixture", "-keyout", host_root / "ca.key", "-out", ca])
    host = Host(args.pair, owned, host_root, ca, proof)
    lab = boot_device(args, root, owned, args.out)
    proof["emulator"] = lab.receipt
    try:
        install(lab, args.apk, PACKAGE)
        proof["apk_sha256"] = digest(args.apk)
        lab.launch()
        lab.tap(foreground_control(lab, "Manage sessions", edge="bottom", save="before-manage"), hold_ms=120)
        foreground_control(lab, "Device SSH key", text_only=True, save="manage-ready")
        tap_foreground(lab, "Create device key", below=("Device SSH key", 500), save="before-create-key")
        public = wait_for(lab.device_key, "real Android public device key")
        config, pin = host.prepare_ssh(public)
        host.start_ssh("sshd")
        lab.command("forward owned SSH endpoint", *lab.adb, "reverse", f"tcp:{SSH_PORT}", f"tcp:{SSH_PORT}")
        config["address"] = f"localhost:{SSH_PORT}"
        lab.edit_host(config, pin, replace=False, label="consent-host")
        tap_foreground(lab, "Off")
        foreground_control(lab, SESSION, save="connected-session")
        tap_foreground(lab, SESSION)
        lab.key("BACK")
        foreground_control(lab, "Sessions", edge="top")

        host.emit("coordinator")
        proof["role_request"] = json.loads(host.fifo.with_name(host.fifo.name + ".role.json").read_text())
        foreground_control(lab, "Assign workspace Coordinator?", text_only=True, save="android-role-consent")
        tap_foreground(lab, "Assign Coordinator")
        host.emit("coordinator-status")
        role = json.loads(host.fifo.with_name(host.fifo.name + ".role.json").read_text())
        require(role["grant"]["origin"] == "approval" and role["grant"]["holder"]["launch_id"] == proof["source"]["launch_id"],
                "Android consent did not grant the exact authenticated requester")
        proof["role"] = role

        def consent(name, approve):
            heading = foreground_control(lab, "Join channel?", text_only=True, save=f"join-{name}-prompt")
            foreground_control(lab, name, text_only=True)
            tap_foreground(lab, "Allow join" if approve else "Deny", beside="Deny" if approve else None,
                           save=f"join-{name}-decision")
            return heading

        proof["channel_join"] = exercise_channel_join(host, proof["source"]["launch_id"], consent)

        host.emit("clip-ready")
        tap_foreground(lab, SESSION)
        tap_foreground(lab, WORKSPACE)
        tap_foreground(lab, "processed-clip-ready")
        foreground_control(lab, "Clipboard fixture ready", text_only=True, save="android-terminal-ready")
        before = host.request(host.session_endpoint, "pane", pane_id=host.pane, request={"op": "inspect"})

        trigger(host, "clip-write")
        foreground_control(lab, "Replace system clipboard?", text_only=True, save="android-clipboard-write-consent")
        tap_foreground(lab, "Copy to clipboard")
        processed(host, "clip-write")
        foreground_control(lab, "Clipboard write completed", text_only=True, save="android-clipboard-written")

        for approve in (False, True):
            host.emit("clip-ready")
            receipt = host.fifo.with_name(host.fifo.name + ".clipboard.bin")
            receipt.unlink(missing_ok=True)
            trigger(host, "clip-query")
            label = "allow" if approve else "deny"
            foreground_control(lab, "Share clipboard with this terminal?", text_only=True,
                               save=f"android-clipboard-read-{label}")
            tap_foreground(lab, "Share clipboard" if approve else "Deny", beside="Deny" if approve else None)
            processed(host, "clip-query")
            raw = receipt.read_bytes()
            contents = clipboard_reply(raw)
            if approve:
                require(contents == EXPECTED, f"Clipboard round trip changed exact UTF-8 bytes: {contents!r}")
            else:
                require(contents is None or contents == b"", "Denied clipboard request disclosed contents")
            proof[f"clipboard_{label}"] = {"device_response_hex": raw.hex(), "contents_hex": None if contents is None else contents.hex()}

        host.emit("clip-ready")
        receipt.unlink(missing_ok=True)
        trigger(host, "clip-query")
        foreground_control(lab, "Share clipboard with this terminal?", text_only=True,
                           save="android-clipboard-background-consent")
        lab.key("HOME")
        processed(host, "clip-query")
        raw = receipt.read_bytes()
        contents = clipboard_reply(raw)
        require(contents is None or contents == b"", "Backgrounded clipboard request disclosed contents")
        proof["clipboard_background"] = {"device_response_hex": raw.hex()}
        lab.launch()

        after = host.request(host.session_endpoint, "pane", pane_id=host.pane, request={"op": "inspect"})
        require(before["frame"]["size"] == after["frame"]["size"] and before["size_owner"] == after["size_owner"],
                "Clipboard consent changed terminal sizing ownership")
        proof["sizing_unchanged"] = {"size": after["frame"]["size"], "size_owner": after["size_owner"]}
        proof["final_frame"] = lab.save("android-consent-complete", lab.screenshot()[0])
        proof["passed"] = True
        lab.shell("stop owned foreground app", "am", "force-stop", PACKAGE)
        host.stop()
    finally:
        with contextlib.suppress(RuntimeError, subprocess.SubprocessError):
            proof["last_frame"] = lab.save("last-android", lab.screenshot()[0])
        diagnostics = lab.command("collect owned Android diagnostics", *lab.adb, "logcat", "-d", "-v", "threadtime", timeout=20)
        (args.out / "android.log").write_bytes(diagnostics)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("sdk", "pair", "apk", "out"):
        parser.add_argument(f"--{name}", type=lambda path: Path(path).absolute(), required=True)
    parser.add_argument("--ocr", default="tesseract")
    args = parser.parse_args()
    os.umask(0o077)
    args.out.mkdir(mode=0o700, parents=True, exist_ok=False)
    proof = {"passed": False, "network": private_network(), "authority": "real SSH, native role and channel join approval and OS clipboard; no model services"}
    with tempfile.TemporaryDirectory(prefix="bkc.", dir="/tmp") as directory:
        root = Path(directory)
        (root / "h").mkdir(mode=0o700)
        owned = OwnedProcesses(private_env(root / "h/e"), args.out)
        try:
            exercise(args, root, owned, proof)
        except BaseException as error:
            proof["failure"] = str(error)
            raise
        finally:
            proof["cleanup"] = owned.close()
            jail = root / "h/jail"
            if jail.exists():
                subprocess.run([native("umount"), "--lazy", jail], check=True, timeout=15)
            write_json(args.out / "acceptance.json", proof)


if __name__ == "__main__":
    main()
