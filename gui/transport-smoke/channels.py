"""Seed and independently inspect a history in the private SSH fixture, using the released user CLI."""

import json
import os
from pathlib import Path
import select
import tempfile
import time
import uuid


OLDEST = "Archived maple note"
NEXT = "Earlier birch note"
LATEST = "Recent cedar note"
READING_ANCHOR = "Midstream alder note"
DIRECT_TEXT = "Private violet handoff"

DIRECT_AGENT = """
import json
import os
from pathlib import Path
import subprocess
import signal
import sys
import time

home = Path.home()
config = json.loads(Path(os.environ["BKPR_INTEGRATION_FILE"]).read_text())
grant = config["grant"]
env = {
    **os.environ,
    "BKPR_CAPTURE_LAUNCH_ID": grant["launch_id"],
    "BKPR_CAPTURE_TOKEN": grant["token"],
    "BKPR_CAPTURE_HARNESS": "omp",
    "BKPR_CAPTURE_PROGRAM": config["program"],
    "BKPR_SOCKET": config["socket"],
    "BKPR_PANE_ID": grant["pane_id"],
}

def capture(*args):
    child = subprocess.run([config["program"], "capture", *args], env=env,
                           capture_output=True, timeout=5)
    if child.returncode:
        raise RuntimeError(child.stderr.decode(errors="replace").replace(grant["token"], "[REDACTED]"))
    return child.stdout

try:
    capture("agent", json.dumps({"method": "set_title", "title": home.name}))
    capture("bind", "--source", "omp_extension", "--session-id", f"fixture-chat-{home.name}")
    (home / "launch.new").write_text(grant["launch_id"])
    (home / "launch.new").rename(home / "launch")
    if home.name == "Amber":
        peer = home.parent / "Violet" / "launch"
        while not peer.is_file():
            time.sleep(0.025)
        request = {
            "method": "channel_post", "recipient": {"launch_id": peer.read_text()},
            "idempotency_key": "fixture-direct", "text": sys.argv[1],
        }
        (home / "post.new").write_bytes(capture("agent", json.dumps(request)))
        (home / "post.new").rename(home / "post")
    signal.pause()
except Exception as error:
    (home / "failed").write_text(str(error))
    raise
"""


def channel_console(bkpr, ssh, root, port, user, session, env):
    # The released bkpr resolves ssh from PATH. Supply only the verified binary in the private path.
    (Path(env["PATH"]) / "ssh").symlink_to(ssh)
    alias = "bkpr-channel-fixture"
    known = root / "known_hosts"
    known.write_text(f"{alias} " + (root / "host.pub").read_text())
    config = root / "seed-ssh.conf"
    config.write_text(f"""Host {alias}
  HostName 127.0.0.1
  User {user}
  Port {port}
  HostKeyAlias {alias}
  IdentityFile {root}/client
  IdentitiesOnly yes
  IdentityAgent none
  BatchMode yes
  StrictHostKeyChecking yes
  UserKnownHostsFile {known}
  GlobalKnownHostsFile /dev/null
  ClearAllForwardings yes
""")
    return [str(bkpr), "remote", "--remote", alias, "--session", session["name"],
            "--ssh-config", str(config), "--remote-bkpr-bin", str(bkpr), "connect"]


def channel_commands(attempt, label, session, requests, *, denial=None):
    with tempfile.TemporaryFile() as source:
        for request in requests:
            source.write((json.dumps({"op": "channels", "request": request}) + "\n").encode())
        source.seek(0)
        output = attempt(label, source)
    connected, *replies = (json.loads(row) for row in output.splitlines())
    if (connected.get("event") != "connected" or connected["session"] != session
            or len(replies) != len(requests)):
        raise RuntimeError(f"Registered fixture user did not complete {label}: {replies[-1:]}")
    if denial is not None:
        reply, = replies
        if reply.get("ok") is not False or denial not in reply.get("error", ""):
            raise RuntimeError(f"The native user operation was not refused: {reply}")
        return reply["error"]
    if not all(r.get("ok") is True for r in replies):
        raise RuntimeError(f"Registered fixture user did not complete {label}: {replies[-1:]}")
    return [r["result"] for r in replies]


def post_request(channel, key, text):
    return {"method": "post", "channel_id": channel, "post": {"idempotency_key": key, "text": text}}


def append_post(commands, channel, text):
    key = f"fixture-live-{uuid.uuid4().hex}"
    reply, = commands(key, [post_request(channel, key, text)])
    message = reply["message"]
    if (reply.get("channel_id", channel) != channel or not message["id"] or message["sequence"] < 1):
        raise RuntimeError("Private channel did not confirm the appended post")
    return message


def seed_history(commands, workspace):

    listing = {"method": "list", "workspace_id": workspace, "after": None, "limit": 32}

    def desk(reply):
        channel, = (c for c in reply["channels"]
                    if c["workspace_id"] == workspace and c["name"].lstrip("#") == "desk")
        return channel

    channel = desk(commands("chat-select", [listing])[0])
    bodies = [OLDEST, NEXT, *(f"Fixture note {i}" for i in range(3, 6)), READING_ANCHOR,
              *(f"Fixture note {i}" for i in range(7, 65)), LATEST]
    requests = [post_request(channel["id"], f"fixture-{i}", text) for i, text in enumerate(bodies, 1)]
    *posted, baseline = commands("chat-seed", [*requests, listing])
    if [r["message"]["sequence"] for r in posted] != list(range(1, len(bodies) + 1)):
        raise RuntimeError("Private channel did not commit the expected post sequences")

    def position(reply):
        channel = desk(reply)
        return {key: channel[key] for key in ("id", "last_sequence", "read_through", "unread_attention")}

    before = position(baseline)
    if not 0 <= before["read_through"] < before["last_sequence"] == len(bodies):
        raise RuntimeError("Private channel did not start with unread posts")
    last_sequence = before["last_sequence"]
    observed_posts = {}

    def post(text):
        nonlocal last_sequence
        message = append_post(commands, before["id"], text)
        if message["sequence"] != last_sequence + 1:
            raise RuntimeError("Private channel appended outside the expected sequence")
        last_sequence = message["sequence"]
        return message

    def observe_post(text):
        nonlocal last_sequence
        history, = commands(f"chat-check-post-{uuid.uuid4().hex}", [{
            "method": "history", "channel_id": before["id"], "before": None,
            "after": before["last_sequence"], "limit": 32,
        }])
        matches = [item["message"] for item in history["messages"] if item["text"] == text]
        if not matches:
            return None
        if len(matches) != 1:
            raise RuntimeError(f"Expected one committed copy of {text!r}, found {len(matches)}")
        message, = matches
        identity = {key: message[key] for key in ("id", "sequence")}
        if text in observed_posts:
            if identity != observed_posts[text]:
                raise RuntimeError(f"Committed Android post changed identity: {text!r}")
        else:
            if message["sequence"] != last_sequence + 1:
                raise RuntimeError(f"Unexpected sequence for {text!r}: {message['sequence']}")
            last_sequence = message["sequence"]
            observed_posts[text] = identity
        return identity

    def verify():
        after = commands(f"chat-after-read-{last_sequence}", [listing])[0]
        if last_sequence > before["last_sequence"]:
            desk(baseline)["last_sequence"] = last_sequence
        if after != baseline:
            raise RuntimeError("History navigation changed the authoritative channel state")
        return {"before": before, "after": position(after)}

    return post, verify, observe_post


def history_fixture(bkpr, ssh, root, port, user, session, workspace, env, attempt, *, direct_receipt=None):
    base = channel_console(bkpr, ssh, root, port, user, session, env)

    def commands(label, requests, *, denial=None):
        return channel_commands(lambda name, source: attempt(name, base, env, source),
                                label, session, requests, denial=denial)

    direct = None
    if direct_receipt is not None:
        channel_id = direct_receipt["channel_id"]
        denial = commands("chat-direct-user-denied", [{
            **post_request(channel_id, "fixture-direct-denial", "User must not write here"),
            "method": "post_user", "bindings": [],
        }], denial="direct channel does not support this operation")
        res, history = commands("chat-direct-user-visible", [
            {"method": "list", "workspace_id": workspace, "after": None, "limit": 32},
            {"method": "history", "channel_id": channel_id, "before": None, "after": None, "limit": 8},
        ])
        direct, = (c for c in res["channels"] if c.get("direct") and c["id"] == channel_id)
        item, = history["messages"]
        if item["text"] != DIRECT_TEXT or item["message"]["id"] != direct_receipt["message"]["id"]:
            raise RuntimeError("The user's history did not contain exactly the authenticated direct post")
        direct = {**direct, "denial": denial, "seed_message_id": item["message"]["id"]}
    return (*seed_history(commands, workspace), direct)


def forward_until_post(source, output, helper, text, deadline):
    """Forward real native stdio, but stop before relaying the marked post's reply."""
    marker = text.encode("ascii")
    suffix = b""
    while (remaining := deadline - time.monotonic()) > 0:
        ready, _, _ = select.select([source, helper], [], [], remaining)
        if source in ready:
            data = os.read(source, 64 * 1024)
            if not data:
                raise RuntimeError("The Android post stream closed before the marked request")
            buffered = suffix + data
            helper.sendall(data)
            if marker in buffered:
                return time.monotonic_ns()
            suffix = buffered[1-len(marker):]
        if helper in ready:
            data = helper.recv(64 * 1024)
            if not data:
                raise RuntimeError("The native helper closed before the marked request")
            while data:
                data = data[os.write(output, data):]
    raise TimeoutError("The Android app did not send the marked native post request")
