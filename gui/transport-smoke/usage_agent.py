"""A made-up agent that reports made-up usage through Bkpr's real capture commands.

It is a script named `omp`, started by `bkpr run omp` in a private home. No harness, provider,
account or credential is involved.
"""

import json
import os
from pathlib import Path
import shlex
import time

from run import SIZE, freeze, request, require, wait_for

ACTOR = r'''
import json
import os
from pathlib import Path
import subprocess
import sys

home = Path.home()
config = json.loads(Path(os.environ['BKPR_INTEGRATION_FILE']).read_text())
grant = config['grant']
env = {**os.environ, 'BKPR_CAPTURE_LAUNCH_ID': grant['launch_id'],
       'BKPR_CAPTURE_TOKEN': grant['token'], 'BKPR_CAPTURE_HARNESS': 'omp',
       'BKPR_CAPTURE_PROGRAM': config['program'], 'BKPR_SOCKET': config['socket'],
       'BKPR_PANE_ID': grant['pane_id']}

def capture(*args, report=None):
    child = subprocess.run([config['program'], 'capture', *args], env=env,
        input=None if report is None else report.encode(), capture_output=True, timeout=10)
    if child.returncode:
        raise RuntimeError(child.stderr.decode(errors='replace').replace(grant['token'], '[REDACTED]'))

try:
    capture('bind', '--source', 'omp_extension', '--session-id', 'mobile-usage-fixture')
    with os.fdopen(os.open(sys.argv[1], os.O_RDWR), 'r') as reports:
        (home / 'launch').write_text(grant['launch_id'])
        for line in reports:
            if line == 'exit\n':
                break
            capture('usage', '--stdin', report=line)
except Exception as error:
    (home / 'failed').write_text(str(error))
    raise
'''


def report(sequence, used):
    """One account whose five-hour quota is `used`, a share of 1."""
    now = int(time.time() * 1000)

    def window(id, label, unit, *, used, remaining=None, limit=None, duration=None, limited=None):
        return {"id": id, "label": label, "unit": {"kind": unit}, "used": used, "remaining": remaining,
                "limit": limit, "resets_at_ms": None, "duration_seconds": duration, "notes": [],
                "limited": limited, "observed_at_ms": now}

    account = {"provider_id": "fixture-provider", "account_id": "private-single-account"}
    return {"sequence": sequence, "active": [account], "accounts": [{
        "account": {**account, "provider_name": "Fixture Provider", "account_label": "hidden@example.test"},
        "observed_at_ms": now,
        "observation": {"state": "available", "source_at_ms": None, "windows": [
            window("01-five-hour", "Five hour", "fraction", used=used, duration=18000, limited=False),
            window("02-weekly", "Weekly", "tokens", used=12000.0, limit=50000.0, duration=604800),
            window("03-overage", "Overage", "credits", used=2.0, remaining=-2.0, limit=0.0, limited=True)]}}]}


class UsageAgent:
    """The agent in a window of its own, in `workspace` of the session at `endpoint`."""

    def __init__(self, owned, tools, bkpr, family, endpoint, workspace, defaults, root, *, requester=None):
        root.mkdir(mode=0o700)
        self.home = root / "home"
        self.home.mkdir(mode=0o700)
        self.reports = root / "reports"
        os.mkfifo(self.reports, 0o600)
        actor = root / "agent.py"
        actor.write_text(ACTOR)
        runner = freeze(tools["sh"], root / "omp")
        command = shlex.join(map(str, (tools["python"], "-I", "-S", actor, self.reports)))
        wrapper = Path(owned.env["PATH"].split(os.pathsep, 1)[0]) / "omp"
        wrapper.write_text(f"#!{runner}\n{command}\n")
        wrapper.chmod(0o500)
        self.request = requester or (lambda op, **fields: request(owned, bkpr, family, endpoint, op, **fields))
        current, = (item for item in self.request("inspect")["registry"]["workspaces"] if item["id"] == workspace)
        self.request("window_create", workspace_id=workspace, expected_revision=current["revision"],
                     name="Usage fixture", spec={
                         **defaults, "argv": [str(bkpr), "run", "omp"], "cwd": str(self.home),
                         "home": str(self.home), "title": "Usage fixture", "size": SIZE})
        self.launch = wait_for(lambda: self.written("launch"), "the usage agent's authenticated launch")

    def written(self, name):
        failed, wanted = self.home / "failed", self.home / name
        require(not failed.is_file(), f"The usage agent failed: {failed.read_text() if failed.is_file() else ''}")
        return wanted.read_text() if wanted.is_file() else None

    def source(self):
        """What the daemon holds of this launch."""
        self.written("launch")
        sources = self.request("usage", after=None, wait_ms=0, curated=True)["sources"]
        return next((source for source in sources if source["launch_id"] == self.launch), None)

    def send(self, line):
        # Without a reader this fails at once instead of waiting for one.
        with os.fdopen(os.open(self.reports, os.O_WRONLY | os.O_NONBLOCK), "w") as stream:
            stream.write(line + "\n")

    def publish(self, update):
        """Report `update` and return once the daemon holds it."""
        self.send(json.dumps(update))

        def held():
            source = self.source()
            return source and (source.get("report") or {}).get("sequence") == update["sequence"]

        wait_for(held, f"usage report {update['sequence']} at the daemon")

    def leave(self):
        """End the agent and return once the daemon has withdrawn its usage."""
        self.send("exit")
        wait_for(lambda: self.source() is None, "the daemon to withdraw the ended agent's usage")
