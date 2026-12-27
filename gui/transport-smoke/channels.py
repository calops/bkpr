"""Post to the private SSH fixture's channels with the released user CLI."""

import json
from pathlib import Path
import tempfile
import uuid


OLDEST = "Archived maple note"
NEXT = "Earlier birch note"
LATEST = "Recent cedar note"
READING_ANCHOR = "Midstream alder note"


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


def channel_commands(attempt, label, session, requests):
    with tempfile.TemporaryFile() as source:
        for request in requests:
            source.write((json.dumps({"op": "channels", "request": request}) + "\n").encode())
        source.seek(0)
        output = attempt(label, source)
    connected, *replies = (json.loads(row) for row in output.splitlines())
    if (connected.get("event") != "connected" or connected["session"] != session
            or len(replies) != len(requests)):
        raise RuntimeError(f"Registered fixture user did not complete {label}: {replies[-1:]}")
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
    """Post the fixture history to #desk and return that channel."""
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

    seeded = desk(baseline)
    if not 0 <= seeded["read_through"] < seeded["last_sequence"] == len(bodies):
        raise RuntimeError("Private channel did not start with unread posts")
    return seeded
