"""Exercise real native role and channel join consent through the shared Slint foreground client."""

import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
import uuid

REPO = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO / "gui/transport-smoke"))
from run import SIZE, freeze, private_env, require, wait_for
from push import private_network
from push_host import Host
from runtime import OwnedProcesses, native
from watch import NativeWindow

ACTOR = r'''
import json
import os
from pathlib import Path
import subprocess
import sys

home = Path.home()
config = json.loads(Path(os.environ["BKPR_INTEGRATION_FILE"]).read_text())
grant = config["grant"]
env = {**os.environ, "BKPR_CAPTURE_LAUNCH_ID": grant["launch_id"],
       "BKPR_CAPTURE_TOKEN": grant["token"], "BKPR_CAPTURE_HARNESS": "omp",
       "BKPR_CAPTURE_PROGRAM": config["program"], "BKPR_SOCKET": config["socket"],
       "BKPR_PANE_ID": grant["pane_id"]}

def capture(*args):
    child = subprocess.run([config["program"], "capture", *args], env=env,
                           capture_output=True, timeout=10)
    if child.returncode:
        raise RuntimeError(child.stderr.decode(errors="replace").replace(grant["token"], "[REDACTED]"))
    return child.stdout

try:
    capture("agent", json.dumps({"method": "set_title", "title": "Omp consent fixture"}))
    capture("bind", "--source", "omp_extension", "--session-id", "mobile-consent-fixture")
    (home / "ready").write_text(grant["launch_id"])
    with os.fdopen(os.open(sys.argv[1], os.O_RDWR), "r") as commands:
        for line in commands:
            request = json.loads(line)
            result = json.loads(capture("agent", json.dumps(request)))
            temporary = home / "receipt.new"
            temporary.write_text(json.dumps(result))
            temporary.replace(home / "receipt.json")
except Exception as error:
    (home / "failed").write_text(str(error))
    raise
'''


def exercise_channel_join(host, launch_id, consent):
    user = host.channel_user()
    workspace_id = host.pane_state()["workspace_id"]

    def channels(method, **fields):
        return user(method, [{"method": method, **fields}])[0]

    roster = channels("user_roster", workspace_id=workspace_id, channel_id=None, after=None, limit=8)
    member, = (entry["participant"]["id"] for entry in roster["participants"]
               if (entry.get("binding") or {}).get("launch_id") == launch_id)
    proof = {}
    for approve, name in ((False, "orchard"), (True, "harbor")):
        channel = channels("create", workspace_id=workspace_id, name=name, membership="explicit", members=[],
                           settings={"user_wake": "none", "agent_wake": "none", "attention_questions": False,
                                     "attention_reports": False})["channel"]

        def members():
            return channels("list_explicit_members", channel_id=channel["id"], after=None, limit=8)["members"]

        def join():
            return host.agent_request({"method": "channel_join", "channel_id": channel["id"],
                                       "reason": "Please share fixture history"})

        before = members()
        pending = join()
        require(pending["state"] == "pending" and pending["channel_id"] == channel["id"],
                "Agent did not receive a pending join receipt for the exact channel")
        require(before == members() == [], "A pending join changed explicit membership")
        dialog = consent(name, approve)

        def settled():
            reply = join()
            if reply["state"] == "pending":
                require(reply == pending, "Join request changed while awaiting its decision")
                return None
            return reply

        decision = wait_for(settled, f"backend channel join decision for #{name}", 30)
        require(decision == ({"state": "member", "channel_id": channel["id"]} if approve
                             else {**pending, "state": "denied"}), "Unexpected join decision receipt")
        after = members()
        require(after == ([member] if approve else []), "Join decision changed the wrong membership")
        proof["approved" if approve else "denied"] = {"channel": channel["id"], "request": pending,
            "dialog": dialog, "decision": decision, "before": before, "after": after}
    return proof


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pair", type=Path, required=True)
    parser.add_argument("--client", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    args.out.mkdir(mode=0o700, parents=True, exist_ok=False)
    private_network()
    proof = {}
    with tempfile.TemporaryDirectory(prefix="bkr.", dir="/tmp") as directory:
        root = Path(directory)
        host_root = root / "h"
        host_root.mkdir(mode=0o700)
        owned = OwnedProcesses(private_env(host_root / "e"), root)
        host = None
        try:
            ca = host_root / "ca.pem"
            owned.command([native("openssl"), "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
                           "-subj", "/CN=Bkpr private consent fixture", "-keyout", host_root / "ca.key", "-out", ca])
            host = Host(args.pair, owned, host_root, ca, proof)
            client_key = root / "client"
            owned.command([native("ssh-keygen"), "-q", "-t", "ed25519", "-N", "", "-f", client_key])
            config, pin = host.prepare_ssh(client_key.with_suffix(".pub").read_bytes().strip())
            host.start_ssh("sshd")
            key = owned.command([native("ssh-keygen"), "-lf", client_key.with_suffix(".pub"), "-E", "sha256"]).stdout.decode().split()[1]
            profile = root / "profile.json"
            profile.write_text(json.dumps({"version": 2, "profiles": [{"id": uuid.uuid4().hex, "revision": 1,
                "profile": {"address": config["address"], "username": config["username"], "binary": str(host.bkpr), "pin_line": pin},
                "preferences": {"credential": key, "enabled": True, "sessions": [host.session["session_id"]]}}]}))
            profile.chmod(0o600)
            home = host_root / "omp-home"
            home.mkdir(mode=0o700)
            fifo = host_root / "omp-commands"
            os.mkfifo(fifo, 0o600)
            actor = host_root / "omp-actor.py"
            actor.write_text(ACTOR)
            runner = freeze(native("sh"), host_root / "omp")
            wrapper = host_root / "bin/omp"
            wrapper.write_text(f'#!{runner}\n"{native(sys.executable)}" -I -S "{actor}" "{fifo}"\n')
            wrapper.chmod(0o500)
            registry = host.request(host.session_endpoint, "inspect")["registry"]
            workspace, = registry["workspaces"]
            opened = host.request(host.session_endpoint, "window_create", workspace_id=workspace["id"],
                expected_revision=workspace["revision"], name="Omp consent fixture", spec={
                    "argv": [str(host.bkpr), "run", "omp"], "cwd": str(home), "home": str(home),
                    "isolated_environment": True, "size": SIZE, "title": "Omp consent fixture"})

            def ready():
                require(not (home / "failed").exists(), (home / "failed").read_text() if (home / "failed").exists() else "")
                return (home / "ready").is_file()

            wait_for(ready, "authenticated fixture Omp binding")
            tools = {name: native(name) for name in ("Xvfb", "xdotool", "xwininfo", "magick", "tesseract")}
            client_env = private_env(root / "c")
            window = NativeWindow(owned, tools, client_env, args.out, SIZE)
            client = freeze(args.client, root / "client-ui")
            with (root / "client.log").open("wb") as log:
                ui = subprocess.Popen([client, "--profile", profile, "--private-key", client_key], env=client_env,
                                      stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
            owned.children.append(("client", ui))
            identifier = window.find(ui, time.monotonic() + 30)
            window.command("xdotool", "windowfocus", "--sync", identifier, deadline=time.monotonic() + 10)

            def agent(method, **fields):
                receipt = home / "receipt.json"
                receipt.unlink(missing_ok=True)
                with fifo.open("w") as stream:
                    stream.write(json.dumps({"method": method, "role": "coordinator", **fields}) + "\n")
                wait_for(lambda: receipt.is_file() or (home / "failed").exists(), "native role receipt")
                ready()
                return json.loads(receipt.read_text())

            window.observe_label(ui, identifier, "Push observatory", "home-ready", time.monotonic() + 30)
            proof["request"] = agent("role_request")
            proof["prompt"] = window.observe_label(ui, identifier, "Assign workspace Coordinator?", "role-prompt",
                time.monotonic() + 30, present=("Omp consent fixture", "Deny", "Assign Coordinator"))
            window.click_label(ui, identifier, "Assign Coordinator", "role-approve", time.monotonic() + 20)

            def granted():
                status = agent("role_status")
                if status.get("grant"):
                    return status
                return None

            proof["approved"] = wait_for(granted, "server-confirmed Coordinator grant")
            grant = proof["approved"]["grant"]
            require(grant["holder"]["launch_id"] == (home / "ready").read_text(), "Coordinator granted to another launch")
            host.emit("coordinator")
            proof["replacement"] = window.observe_label(ui, identifier, "Assign workspace Coordinator?", "replace-prompt",
                time.monotonic() + 20, present=("replaces", "Omp consent fixture."))
            control = window.click_label(ui, identifier, "Assign Coordinator", "held-decision", time.monotonic() + 20,
                                         observe_only=True)
            window.command("xdotool", "mousemove", "--window", identifier, *control["tap"], "mousedown", "1",
                           deadline=time.monotonic() + 10)
            proof["release"] = agent("role_release", grant_id=grant["id"])
            fresh = window.click_label(ui, identifier, "Assign Coordinator", "changed-holder", time.monotonic() + 20,
                                       observe_only=True, absent=("replaces",))
            window.command("xdotool", "mousemove", "--window", identifier, *fresh["tap"], "mouseup", "1",
                           deadline=time.monotonic() + 10)
            host.emit("coordinator-status")
            held = json.loads(host.fifo.with_name(host.fifo.name + ".role.json").read_text())
            require(held["grant"] is None and held["request"]["state"] == "pending",
                    "A held press approved a replacement prompt")
            proof["held_stale_press"] = held
            window.click_label(ui, identifier, "Deny", "role-deny", time.monotonic() + 20)
            host.emit("coordinator-status")
            denied = json.loads(host.fifo.with_name(host.fifo.name + ".role.json").read_text())
            require(denied["grant"] is None and denied["request"]["state"] == "denied", "Backend did not deny the request")
            proof["denied"] = denied

            def consent(name, approve):
                prompt = window.observe_label(ui, identifier, "Join channel?", f"join-{name}-prompt",
                    time.monotonic() + 30, present=(name, "share fixture", "Deny", "Allow join"))
                window.click_label(ui, identifier, "Allow join" if approve else "Deny",
                                   f"join-{name}-decision", time.monotonic() + 20)
                return prompt

            proof["channel_join"] = exercise_channel_join(host, proof["source"]["launch_id"], consent)
            proof["window"] = opened
            proof["authority"] = "real SSH, launch-authenticated capture, registered foreground role and channel join decisions"
            ui.terminate()
            ui.wait(timeout=10)
            host.stop()
            host = None
            proof["passed"] = True
        except BaseException as error:
            proof["failure"] = str(error)
            raise
        finally:
            for name in ("client.log", "daemon.log", "sshd.log"):
                if (root / name).exists():
                    shutil.copyfile(root / name, args.out / name)
            proof["cleanup"] = owned.close()
            (args.out / "report.json").write_text(json.dumps(proof, indent=2) + "\n")
            subprocess.run([native("umount"), "--lazy", host_root / "jail"], check=True, timeout=15)


if __name__ == "__main__":
    main()
