"""Seed and independently inspect a history in the private SSH fixture, using the released user CLI."""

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
            or len(replies) != len(requests) or not all(r.get("ok") is True for r in replies)):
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

    def post(text):
        nonlocal last_sequence
        message = append_post(commands, before["id"], text)
        if message["sequence"] != last_sequence + 1:
            raise RuntimeError("Private channel appended outside the expected sequence")
        last_sequence = message["sequence"]
        return message

    def verify():
        after = commands("chat-after-read", [listing])[0]
        if last_sequence > before["last_sequence"]:
            desk(baseline)["last_sequence"] = last_sequence
        if after != baseline:
            raise RuntimeError("History navigation changed the authoritative channel state")
        return {"before": before, "after": position(after)}

    return before, post, verify


def history_fixture(bkpr, ssh, root, port, user, session, workspace, env, attempt):
    base = channel_console(bkpr, ssh, root, port, user, session, env)

    def commands(label, requests):
        return channel_commands(lambda name, source: attempt(name, base, env, source),
                                label, session, requests)

    _, post, verify = seed_history(commands, workspace)
    return post, verify
