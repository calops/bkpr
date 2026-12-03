"""Seed and independently inspect a history in the private SSH fixture, using the released user CLI."""

import json
from pathlib import Path


OLDEST = "Archived maple note"
NEXT = "Earlier birch note"
LATEST = "Recent cedar note"


def history_fixture(bkpr, ssh, root, port, user, session, workspace, env, attempt):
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
    base = [bkpr, "remote", "--remote", alias, "--session", session["name"], "--ssh-config", config,
            "--remote-bkpr-bin", bkpr, "connect"]

    def commands(label, requests):
        data = root / (label + ".jsonl")
        data.write_text("".join(json.dumps({"op": "channels", "request": r}) + "\n" for r in requests))
        with data.open("rb") as source:
            output = attempt(label, base, env, source)
        connected, *replies = (json.loads(row) for row in output.splitlines())
        if (connected.get("event") != "connected" or connected["session"] != session
                or len(replies) != len(requests) or not all(r.get("ok") is True for r in replies)):
            raise RuntimeError(f"Registered fixture user did not complete {label}: {replies[-1:]}")
        return [r["result"] for r in replies]

    listing = {"method": "list", "workspace_id": workspace, "after": None, "limit": 32}

    def desk(reply):
        channel, = (c for c in reply["channels"]
                    if c["workspace_id"] == workspace and c["name"].lstrip("#") == "desk")
        return channel

    channel = desk(commands("chat-select", [listing])[0])
    bodies = [OLDEST, NEXT, *(f"Fixture note {i}" for i in range(3, 65)), LATEST]
    requests = [{"method": "post", "channel_id": channel["id"],
                 "post": {"idempotency_key": f"fixture-{i}", "text": text}} for i, text in enumerate(bodies, 1)]
    *posted, baseline = commands("chat-seed", [*requests, listing])
    if [r["message"]["sequence"] for r in posted] != list(range(1, len(bodies) + 1)):
        raise RuntimeError("Private channel did not commit the expected post sequences")

    def position(reply):
        channel = desk(reply)
        return {key: channel[key] for key in ("id", "last_sequence", "read_through", "unread_attention")}

    before = position(baseline)
    if not 0 <= before["read_through"] < before["last_sequence"] == len(bodies):
        raise RuntimeError("Private channel did not start with unread posts")

    def verify():
        after = commands("chat-after-read", [listing])[0]
        if after != baseline:
            raise RuntimeError("History navigation changed the authoritative channel state")
        return {"before": before, "after": position(after)}

    return verify
