#!/usr/bin/env python3
"""Drive the Rune client against a private native Bkpr over a real OpenSSH fixture.

Run from the checkout as a non-root Linux user inside `nix develop .#mobile-rune`
(OpenSSH, util-linux user/mount namespaces and a Vulkan driver are required):

  python3 -I gui/rune/smoke/live.py --pair target/debug \
      --client target/gui-rune/debug/bkpr-rune --out target/smoke/rune/live

The fixture reuses gui/transport-smoke: a private bkprd with its own HOME/XDG, a
pinned Ed25519 host key, a client file key, a forced-command allowlist (`bkpr list`
and `bkpr __remote-helper --stdio` only) and owned-process cleanup. Unlike in
`run.py`, connections are admitted concurrently, because the client keeps a channel
watch open while it posts. The client runs headlessly (`--drive`), tapping its own
views; captures and the client's receipt land in --out with acceptance.json.
"""

from __future__ import annotations

import argparse
from contextlib import ExitStack, closing, contextmanager
import json
import os
from pathlib import Path
import re
import shutil
import signal
import socket
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time

sys.dont_write_bytecode = True
SMOKE = Path(__file__).resolve().parents[2] / "transport-smoke"
sys.path.insert(0, str(SMOKE))
sys.path.insert(0, str(SMOKE.parents[1] / "scripts/showcase"))

from run import (  # noqa: E402
    COMMAND_TIMEOUT,
    SESSION,
    STOP_SIGNALS,
    WORKSPACE,
    OwnedProcesses,
    create_fixture_workspace,
    finish_helper,
    forced_helper,
    freeze,
    pair_versions,
    prepare_ssh,
    private_env,
    read_tail,
    request,
    require,
    spawn_sshd,
    start_daemon,
    unprivileged_native,
    wait_for,
)
from runtime import digest, write_json  # noqa: E402
from usage_agent import UsageAgent, report  # noqa: E402

MARKER = "RUNE FIXTURE PANE READY"
INPUT = "typed through rune"
ECHO = f"rune-input: {INPUT}"
POST = "Posted by the Rune experiment smoke"
CLIENT_TIMEOUT = 180

PANE = """
import os
from pathlib import Path
import sys

if not all(os.isatty(fd) for fd in (0, 1, 2)):
    raise SystemExit('fixture pane has no PTY')
ready, marker = Path(sys.argv[1]), sys.argv[2]
print(f'\\x1b[1;32m{marker}\\x1b[0m')
print('styles: \\x1b[31mred\\x1b[0m \\x1b[44;97m blue \\x1b[0m \\x1b[7m inverse \\x1b[0m wide: \\u754c')
sys.stdout.flush()
ready.with_suffix('.tmp').write_text(str(os.getpid()))
ready.with_suffix('.tmp').replace(ready)
for line in sys.stdin:
    print(f'rune-input: {line.rstrip()}', flush=True)
"""


class Admission:
    """Admit every loopback SSH connection and fixed-command handoff, concurrently."""

    def __init__(self, owned, listener, bridge, sshd, bkpr, stop):
        self.owned, self.listener, self.bridge = owned, listener, bridge
        self.sshd, self.bkpr, self.stop = sshd, bkpr, stop
        self.lock = threading.Lock()
        self.connections: list[subprocess.Popen] = []
        self.helpers: list[dict] = []
        self.errors: list[str] = []
        self.threads = [threading.Thread(target=self.admit, args=(accept,), name=accept.__name__, daemon=True)
                        for accept in (self.accept_ssh, self.accept_helpers)]

    @contextmanager
    def running(self):
        """Admit until the block ends, then stop both threads before their sockets close.

        Admission errors fail the block, or become a note on the failure it already has.
        """
        try:
            for thread in self.threads:
                thread.start()
            yield
        except BaseException as failure:
            if errors := self.join():
                failure.add_note(f"admission errors: {errors}")
            raise
        if errors := self.join():
            raise RuntimeError(f"admission errors: {errors}")

    def admit(self, accept):
        try:
            accept()
        except Exception as error:  # noqa: BLE001 - recorded and failed by the run
            self.errors.append(f"{accept.__name__}: {type(error).__name__}: {error}")

    def join(self):
        """Stop and join the threads that started, within one time limit, and return every admission error."""
        self.stop.set()
        deadline = time.monotonic() + COMMAND_TIMEOUT
        for thread in self.threads:
            if thread.ident is None:
                continue
            thread.join(max(0, deadline - time.monotonic()))
            if thread.is_alive():
                self.errors.append(f"{thread.name} did not stop")
        return list(self.errors)

    def accept_ssh(self):
        while not self.stop.is_set():
            try:
                conn, peer = self.listener.accept()
            except BlockingIOError:
                time.sleep(0.01)
                continue
            with conn:
                if peer[0] != "127.0.0.1":
                    self.errors.append("SSH peer outside loopback")
                    continue
                conn.setblocking(True)
                index = len(self.connections)
                log = (self.owned.evidence / f"ssh-{index}.sshd").open("wb")
                with self.lock:
                    server = spawn_sshd(self.owned, conn, self.sshd, log)
                    self.owned.children.append((f"ssh-{index}", server))
                    self.owned.discover()
                self.connections.append(server)

    def accept_helpers(self):
        index = 0
        while not self.stop.is_set():
            readable = select_readable(self.bridge, 0.05)
            if not readable:
                continue
            label = f"helper-{index}"
            index += 1
            context = forced_helper(self.owned, self.bridge, self.bkpr, label,
                                    time.monotonic() + CLIENT_TIMEOUT, self.stop.is_set)
            with self.lock:
                active = context.__enter__()
            if active is None:
                context.__exit__(None, None, None)
                continue
            threading.Thread(target=self.finish, args=(label, context, *active), daemon=True).start()

    def finish(self, label, context, conn, helper):
        record = {"label": label, "argv": helper.args[1:]}
        self.helpers.append(record)
        try:
            record["status"] = finish_helper(conn, helper, time.monotonic() + CLIENT_TIMEOUT)
        except Exception as error:  # noqa: BLE001 - recorded and failed below
            record["error"] = str(error)
        finally:
            context.__exit__(None, None, None)


def allow_concurrent_entries(shell: Path, entry: Path) -> None:
    """Record each forced-shell entry in its own audit file instead of the harness's single one.

    gui/transport-smoke admits one connection at a time and creates `entry` exclusively; this client
    keeps a watch open while it lists or posts, so every connection gets `entry.<pid>` instead.
    """
    body = shell.read_text()
    single = f"Path({str(entry)!r}).open('xb')"
    require(body.count(single) == 1, "unexpected forced-shell audit entry")
    shell.chmod(0o700)
    shell.write_text(body.replace(single, f"Path({str(entry)!r} + f'.{{os.getpid()}}').open('xb')"))
    shell.chmod(0o500)


def select_readable(sock, timeout):
    import select
    return select.select([sock], [], [], timeout)[0]


class Steps:
    """Changes to the fixture that the client asks for by name while it runs."""

    def __init__(self, steps):
        self.steps = steps

    def supervise(self, process, log):
        """Perform the steps the client asks for until it exits."""
        for line in process.stdout:
            log.write(line)
            step = line.decode().strip()
            if step in self.steps:
                self.steps[step]()
                self.performed(step)
                process.stdin.write(b"done\n")
                process.stdin.flush()

    def performed(self, step):
        pass


class Usage(Steps):
    """Report made-up usage as an agent of the session, change it, and end that agent."""

    BEFORE, AFTER = "28% used", "61% used"
    OTHERS = {"Five hour", "Weekly", "12000 tokens used · 50000 tokens limit", "Overage",
              "2 credits used · -2 credits remaining · 0 credits limit", "Limited by provider"}

    def __init__(self, agent):
        super().__init__({"update-usage": lambda: agent.publish(report(2, 0.61)), "end-agent": agent.leave})
        agent.publish(report(1, 0.28))

    def verify(self, client, session, logs):
        require(client["session"]["session_id"] == session["session_id"], "client opened a different session")
        for shown, present, absent in ((client["before"], self.BEFORE, self.AFTER),
                                       (client["after"], self.AFTER, self.BEFORE)):
            missing = {present, *self.OTHERS} - set(shown)
            require(not missing, f"the quota details lack {missing}: {shown}")
            require(absent not in shown, f"the quota details still show {absent}")
            require(not any("example.test" in text for text in shown), "the only account's label is shown")
        require(client["withdrawn"], "the ended agent's usage is still shown")


def post_widget(owned, seeder, endpoint, workspace, source, text):
    seeded = json.loads(owned.command(
        [seeder, endpoint, SESSION, workspace, source, source.name, "text/x-psychoscript",
         text, "--inline-image"], timeout=60).stdout)
    require(seeded["file"]["sha256"] == digest(source), "the posted widget differs from the fixture")


class Still(Steps):
    """Post a widget that the client runs and captures on a screen of the given size."""

    def __init__(self, owned, seeder, endpoint, workspace, source):
        post_widget(owned, seeder, endpoint, workspace, source, "Still widget below")
        super().__init__({})

    def verify(self, client, session, logs):
        require(client["session"]["session_id"] == session["session_id"], "client opened a different session")
        require(client["inline"], "the widget drew nothing")


class Widgets(Steps):
    """Post one widget, and look at its program whenever the client changed something.

    The program is the checked one, run through its open file. It is known by its process ID and
    birth, so a restarted one is never taken for the first.
    """

    # It draws all the time, over an area large enough to show in the CPU time.
    SCRIPT = """
const ui = require("@rune/ui");
module.exports = {
  render() {
    return ui.col({ w: "full", pad: 12, gap: 8, fill: ui.hex("#0f172a") }, [
      ui.text("Smoke widget", { size: 15, color: ui.hex("#f8fafc") }),
      ui.box({ key: "busy", w: "full", h: 160, fill: ui.hex("#60a5fa"), loop: "blink:1.2:0.25" }),
    ]);
  },
};
"""
    TEXT = "\n\n".join(f"Line {line} below the widget" for line in range(60))
    PROGRAM = re.compile(rb"/proc/self/fd/\d+")
    SAMPLE = 3.0
    # CPU seconds in one sample: at least while it draws, and at most while it rests.
    WORKS, RESTS = 0.05, 0.02
    # Each step, whether a program runs then, whether it draws, and whether it is a new one.
    STEPS = {"offered": (False, False, False), "still-offered": (False, False, False),
             "running": (True, True, True), "scrolled-away": (True, False, False),
             "scrolled-back": (True, True, False), "full-screen": (True, True, False),
             "restored": (True, True, False), "stopped": (False, False, False),
             "running-again": (True, True, True), "left": (False, False, False),
             "reopened": (False, False, False), "running-last": (True, True, True),
             "background": (False, False, False), "resumed": (False, False, False)}

    def __init__(self, owned, admission, seeder, endpoint, workspace, root, errors):
        self.admission, self.client, self.seen, self.known = admission, None, {}, []
        self.errors = errors
        source = root / "smoke.psychoscript"
        source.write_text(self.SCRIPT)
        post_widget(owned, seeder, endpoint, workspace, source, "Smoke widget below")
        super().__init__({step: lambda step=step: self.look(step) for step in self.STEPS})

    def programs(self):
        """The widget programs of the client: process ID and birth, and CPU ticks so far."""
        found = {}
        for entry in Path("/proc").iterdir():
            if not entry.name.isdigit():
                continue
            try:
                argv = (entry / "cmdline").read_bytes().split(b"\0")
                state, parent, *fields = (entry / "stat").read_text().rpartition(")")[2].split()
            except OSError:
                continue
            if int(parent) == self.client.pid and state not in "ZX" and self.PROGRAM.fullmatch(argv[0]):
                found[int(entry.name), int(fields[17])] = int(fields[9]) + int(fields[10])
        return found

    def look(self, step):
        runs, draws, new = self.STEPS[step]
        if not runs:
            wait_for(lambda: not self.programs(), f"every widget program to end: {step}")
        before = self.programs()
        time.sleep(self.SAMPLE if runs else 0)
        after = self.programs()
        used = {key: (after[key] - before[key]) / os.sysconf("SC_CLK_TCK") for key in after if key in before}
        self.seen[step] = {"programs": [{"pid": pid, "birth": birth, "cpu_seconds": used.get((pid, birth))}
                                        for pid, birth in after],
                           "connections": len(self.admission.connections)}
        require(before.keys() == after.keys() and len(after) == runs, f"{step}: programs were {before}, then {after}")
        if not runs:
            return
        (program, cpu), = used.items()
        if new:
            require(program not in self.known, f"{step}: an ended program is back")
            self.known.append(program)
        require(program == self.known[-1], f"{step}: the program was replaced")
        require(cpu >= self.WORKS if draws else cpu <= self.RESTS, f"{step}: it used {cpu} CPU seconds")

    def verify(self, client, session, logs):
        require(client["session"]["session_id"] == session["session_id"], "client opened a different session")
        require(self.seen.keys() == self.STEPS.keys(), f"steps are missing: {sorted(self.seen)}")
        connections = {step: seen["connections"] for step, seen in self.seen.items()}
        require(connections["offered"] == connections["still-offered"], "something was read before Run")
        require(connections["running"] > connections["still-offered"], "Run read nothing")
        require(client["full"] != client["inline"], "the widget did not fill the screen")
        require("unkeyed sibling shift" not in self.errors.read_text(errors="replace"),
                "the app confused the elements of a post")


class Lifecycle(Steps):
    """Restart and stop the fixture session and change the SSH host key when the client asks to."""

    def __init__(self, admission, ssh_root, receipt, stop, reopen):
        self.admission, self.ssh_root, self.receipt = admission, ssh_root, receipt
        self.stop, self.reopen = stop, reopen
        self.connections = {}
        super().__init__({"reopen-session": self.reopen_session, "stop-session": stop,
                          "replace-host-key": self.replace_host_key, "retired": lambda: None,
                          "settled": lambda: None})

    def reopen_session(self):
        self.stop()
        self.receipt["reopened"] = self.reopen()

    def replace_host_key(self):
        config = self.ssh_root / "sshd_config"
        changed = self.ssh_root / "changed_sshd_config"
        line = f"HostKey {self.ssh_root / 'host'}\n"
        body = config.read_text()
        require(body.count(line) == 1, "unexpected fixture host key")
        changed.write_text(body.replace(line, f"HostKey {self.ssh_root / 'wrong-host'}\n"))
        server = [str(changed) if part == str(config) else part for part in self.admission.sshd]
        require(server != self.admission.sshd, "unexpected fixture sshd command")
        self.admission.sshd = server

    def performed(self, step):
        self.connections[step] = len(self.admission.connections)

    def verify(self, client, session, logs):
        reopened, seen = self.receipt["reopened"], self.connections
        self.receipt["connections_at"] = seen
        require(all(reopened[key] == session[key] for key in ("session_id", "daemon_id", "name"))
                and reopened["session_instance_id"] != session["session_instance_id"],
                "the fixture did not reopen the same session as a new runtime")
        require(client["same_session"] and client["runtimes"] == [
            session["session_instance_id"], reopened["session_instance_id"]],
                "the client did not follow the session to its new runtime")
        require(client["refusal"] and client["connected_after_refusal"],
                "the client did not keep the remote of the refused session")
        require("pin mismatch" in client["retirement"], "the changed host key was not reported")
        require(not client["reconnected"] and seen["retired"] == seen["settled"] == len(logs),
                "the client connected again after the host key changed")
        after = logs[seen["replace-host-key"]:]
        require(after and not any("Accepted publickey" in log for log in after),
                "the client authenticated to a server with another host key")


def run(owned, tools, bkpr, bkprd, client, root, out, receipt, setup_flow=False, lifecycle=False,
        usage=False, widgets=None, still=None):
    cwd = Path(owned.env["HOME"])
    receipt["versions"] = pair_versions(owned, bkpr, bkprd, cwd)
    receipt["binaries"] = {exe.name: {"sha256": digest(exe)} for exe in (bkpr, bkprd, client)}
    ssh_root = root / "ssh"
    ssh_root.mkdir(mode=0o700)
    handoff = ssh_root / "stdio.sock"
    user, entry, sshd = prepare_ssh(owned, tools, ssh_root, handoff, bkpr, file_key=True,
                                    catalog=True, container=False)
    allow_concurrent_entries(ssh_root / "forced-shell", entry)
    daemon, host, family = start_daemon(owned, bkpr, bkprd, cwd)
    pane_ready = root / "pane-ready"
    defaults = {"argv": [str(tools["python"]), "-IS", "-c", PANE, str(pane_ready), MARKER],
                "cwd": str(cwd), "home": str(cwd), "isolated_environment": True}
    daemon_info, session, endpoint, created, _, before = create_fixture_workspace(
        owned, bkpr, family, host, daemon, defaults, pane_ready)
    receipt["fixture"] = {"session": session, "workspace": WORKSPACE, "pane_id": created["pane_id"]}

    client_env = private_env(root / "c")
    for name in ("LD_LIBRARY_PATH", "VK_ICD_FILENAMES", "VK_DRIVER_FILES"):
        if name in os.environ:
            client_env[name] = os.environ[name]
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as listener, \
            socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as bridge:
        listener.bind(("127.0.0.1", 0))
        listener.listen(8)
        listener.setblocking(False)
        bridge.bind(str(handoff))
        bridge.listen(8)
        bridge.setblocking(False)
        config = ssh_root / "endpoint.json"
        write_json(config, {"address": f"127.0.0.1:{listener.getsockname()[1]}", "username": user,
                            "remote_bkpr_bin": str(bkpr)})
        drive = out / "client"
        address = f"127.0.0.1:{listener.getsockname()[1]}"
        if setup_flow:
            # Add the host through the app's form: probe the key, trust it, save it.
            endpoint_args = ["--hosts", Path(client_env["HOME"]) / "hosts.json",
                             "--setup-address", address, "--setup-username", user,
                             "--setup-binary", bkpr]
        else:
            endpoint_args = ["--config", config, "--pin", ssh_root / "host.pub"]
        argv = [client, *endpoint_args, "--identity", ssh_root / "client",
                "--cache", Path(client_env["HOME"]) / "cache",
                "--drive", drive, "--session", SESSION, "--expect-text", MARKER,
                "--input-line", INPUT, "--expect-echo", ECHO, "--post", POST]
        stop = threading.Event()
        admission = Admission(owned, listener, bridge, sshd, bkpr, stop)
        with admission.running():
            changes = None
            if lifecycle:
                argv.append("--lifecycle")
                changes = Lifecycle(
                    admission, ssh_root, receipt,
                    lambda: owned.command([bkpr, "--session", SESSION, "stop"], timeout=COMMAND_TIMEOUT,
                                          cwd=cwd, stdin=subprocess.DEVNULL),
                    lambda: request(owned, bkpr, family, host, "session_open", name=SESSION,
                                    defaults=defaults, initial=None)["session"])
            elif usage:
                argv.append("--usage")
                changes = Usage(UsageAgent(owned, tools, bkpr, family, endpoint, created["workspace_id"],
                                           defaults, root / "usage"))
            elif widgets:
                client_env["BKPR_WIDGETS"] = "1"
                for exe in (widgets, client.with_name("bkpr-widget-host")):
                    receipt["binaries"][exe.name] = {"sha256": digest(exe)}
                if still:
                    source, width, scale = still
                    argv += ["--widget-still", "--drive-width", width, "--drive-scale", scale]
                    receipt["still"] = {"script": digest(source), "width": width, "scale": scale}
                    changes = Still(owned, widgets, endpoint, created["workspace_id"], source)
                else:
                    argv[argv.index(POST)] = Widgets.TEXT
                    argv.append("--widgets")
                    changes = Widgets(owned, admission, widgets, endpoint, created["workspace_id"], root,
                                      out / "client.err")
                    receipt["widget_programs"] = changes.seen
            pipe = subprocess.PIPE if changes else None
            started = time.monotonic()
            with (out / "client.out").open("wb") as stdout, (out / "client.err").open("wb") as stderr:
                process = subprocess.Popen(list(map(str, argv)), cwd=client_env["HOME"], env=client_env,
                                           start_new_session=True, stdin=pipe, stdout=pipe or stdout, stderr=stderr)
                owned.children.append(("rune-client", process))
                if widgets and not still:
                    changes.client = process
                try:
                    if changes:
                        deadline = threading.Timer(CLIENT_TIMEOUT, process.kill)
                        deadline.start()
                        try:
                            changes.supervise(process, stdout)
                        finally:
                            deadline.cancel()
                    code = process.wait(timeout=CLIENT_TIMEOUT)
                except subprocess.TimeoutExpired:
                    process.kill()
                    raise RuntimeError(f"Rune client timed out: {read_tail(out / 'client.err')}")
            receipt["client_seconds"] = round(time.monotonic() - started, 3)
            # Let detaching helpers and their sshd processes finish before checking them.
            deadline = time.monotonic() + COMMAND_TIMEOUT
            while time.monotonic() < deadline and (
                    any(server.poll() is None for server in admission.connections)
                    or any("status" not in h and "error" not in h for h in admission.helpers)):
                time.sleep(0.05)
            require(code == 0, f"Rune client failed ({code}): {read_tail(out / 'client.err')}")
        receipt["ssh_connections"] = len(admission.connections)
        receipt["sshd_exit"] = [server.poll() for server in admission.connections]
        receipt["helpers"] = admission.helpers
        receipt["forced_shell_entries"] = sorted(path.read_bytes().decode() for path in ssh_root.glob("helper-entered.*"))
        # A host key probe completes key exchange only. Every SSH session must have entered the
        # forced command.
        logs = [(owned.evidence / f"ssh-{index}.sshd").read_text(errors="replace")
                for index in range(len(admission.connections))]
        authenticated = sum("Accepted publickey" in log for log in logs)
        sessions = sum("Starting session:" in log for log in logs)
        receipt["ssh_authenticated"] = authenticated
        # A watch the client cancels just after authenticating closes without opening any
        # channel; such a connection never reaches a shell or command.
        idle = [log for log in logs if "Accepted publickey" in log and "Starting session:" not in log]
        require(not any("server_input_channel_open" in log for log in idle),
                "an authenticated SSH connection opened a channel without a session")
        receipt["ssh_authenticated_without_channel"] = len(idle)
        require(sessions == len(receipt["forced_shell_entries"]),
                "an SSH session bypassed the forced command allowlist")
        if setup_flow:
            require(authenticated <= len(admission.connections) - 1,
                    "the host key probe authenticated")
        client_receipt = json.loads((drive / "receipt.json").read_text())
        receipt["client"] = client_receipt
        if changes:
            require(not any("error" in h for h in admission.helpers), f"a fixed helper failed: {admission.helpers}")
            changes.verify(client_receipt, session, logs)
            return
        require(all(h.get("status") == 0 for h in admission.helpers),
                f"a fixed helper failed: {admission.helpers}")

    if setup_flow:
        pin = " ".join((ssh_root / "host.pub").read_text().split()[:2])
        require(client_receipt["setup"]["saved_pin_line"] == pin,
                "the app saved a pin other than the fixture's exact host key")
    require(client_receipt["session"]["session_id"] == session["session_id"],
            "client opened a different session")
    require(any(MARKER in row for row in client_receipt["pane_rows"]), "pane marker missing")
    echoes = sum(row.count(ECHO) for row in client_receipt["pane_rows"])
    posts = sum(message["text"] == POST for message in client_receipt["messages"])
    require(echoes == 1, f"Expected exactly one terminal echo, got {echoes}")
    require(posts == 1, f"Expected exactly one rendered post, got {posts}")
    # The client can finish its tour before a duplicate appears on its screen.
    pane = request(owned, bkpr, family, endpoint, "pane", pane_id=created["pane_id"], request={"op": "inspect"})
    rows = ("".join(cell["text"] or " " for cell in row["cells"]).strip() for row in pane["frame"]["rows"])
    backend_echoes = sum(row.count(ECHO) for row in rows)
    store, = (Path(owned.env["XDG_STATE_HOME"]) / "bkpr").rglob("channels.sqlite3")
    with closing(sqlite3.connect(f"{store.as_uri()}?mode=ro", uri=True, timeout=5)) as connection:
        durable_posts = connection.execute(
            "SELECT count(*) FROM posts WHERE CAST(body AS TEXT)=?", (POST,)
        ).fetchone()[0]
    receipt["delivery_counts"] = {"visible_echoes": echoes, "visible_posts": posts,
                                  "backend_echoes": backend_echoes, "durable_posts": durable_posts}
    require(backend_echoes == 1 and durable_posts == 1, f"Duplicate or missing delivery: {receipt['delivery_counts']}")
    after = request(owned, bkpr, family, endpoint, "inspect")
    receipt["session_still_open"] = any(
        w["id"] == created["workspace_id"] for w in after["registry"]["workspaces"])
    require(receipt["session_still_open"], "the client changed the session's workspaces")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--pair", type=Path, required=True, help="directory with matching bkpr and bkprd")
    parser.add_argument("--client", type=Path, required=True, help="built bkpr-rune executable")
    parser.add_argument("--sshd", default="sshd", help="native OpenSSH server executable")
    parser.add_argument("--out", type=Path, required=True, help="new evidence directory")
    flows = parser.add_mutually_exclusive_group()
    flows.add_argument("--setup-flow", action="store_true",
                       help="add the host through the app's Add host form instead of --config/--pin")
    flows.add_argument("--lifecycle", action="store_true",
                       help="follow the session through a restart, a stop and a changed SSH host key instead")
    flows.add_argument("--usage", action="store_true",
                       help="show the made-up usage of a made-up agent, a change to it and its end instead")
    flows.add_argument("--widgets", action="store_true",
                       help="run, hide and end a posted widget and look at its program each time instead")
    flows.add_argument("--widget-still", type=Path, metavar="SCRIPT",
                       help="run this widget and capture it instead, on a screen of --width points at --scale")
    parser.add_argument("--width", type=float, default=390.0, help="with --widget-still: width of the screen in points")
    parser.add_argument("--scale", type=float, default=2.0, help="with --widget-still: pixels per point")
    parser.add_argument("--widget-host", type=Path, help="for both widget flows: built bkpr-widget-host executable")
    parser.add_argument("--seeder", type=Path,
                        help="for both widget flows: built channel_file_fixture example of bkpr-client")
    args = parser.parse_args()
    shows_widget = args.widgets or args.widget_still is not None
    if shows_widget != bool(args.widget_host and args.seeder):
        parser.error("--widgets and --widget-still need --widget-host and --seeder, and they need one of them")
    still = args.widget_still and (args.widget_still.resolve(strict=True), args.width, args.scale)
    if sys.platform != "linux" or not os.getuid() or os.getuid() != os.geteuid():
        parser.error("requires the current unprivileged Linux user")
    os.umask(0o077)
    tools = {name: unprivileged_native(name) for name in ("sh", "ssh-keygen", "unshare", "setpriv")}
    tools["sshd"] = unprivileged_native(args.sshd)
    tools["python"] = unprivileged_native(sys.executable)
    args.out.mkdir(mode=0o700, parents=True, exist_ok=False)
    out = args.out.resolve()
    receipt: dict = {"accepted": False}
    try:
        with tempfile.TemporaryDirectory(prefix="bkr.", dir="/tmp") as directory, ExitStack():
            root = Path(directory)
            bin_dir = root / "bin"
            bin_dir.mkdir(mode=0o700)
            bkpr = freeze(args.pair / "bkpr", bin_dir / "bkpr")
            bkprd = freeze(args.pair / "bkprd", bin_dir / "bkprd")
            client = freeze(args.client, bin_dir / "bkpr-rune")
            seeder = None
            if shows_widget:
                # The client finds its widget program next to itself.
                freeze(args.widget_host, bin_dir / "bkpr-widget-host")
                seeder = freeze(args.seeder, bin_dir / "channel_file_fixture")
            owned = OwnedProcesses(private_env(root / "s"), root)
            try:
                run(owned, tools, bkpr, bkprd, client, root, out, receipt, args.setup_flow, args.lifecycle,
                    args.usage, seeder, still)
            finally:
                previous = signal.pthread_sigmask(signal.SIG_BLOCK, STOP_SIGNALS)
                try:
                    receipt["cleanup"] = owned.close()
                    for log in root.glob("*.sshd"):
                        shutil.copyfile(log, out / log.name)
                finally:
                    signal.pthread_sigmask(signal.SIG_SETMASK, previous)
        receipt["accepted"] = True
    except (OSError, RuntimeError, ValueError, KeyError, subprocess.SubprocessError) as error:
        receipt["error"] = "\n".join([str(error), *getattr(error, "__notes__", ())])
        raise SystemExit(f"Rune live smoke failed: {receipt['error']}") from error
    finally:
        write_json(out / "acceptance.json", receipt)
    print(out / "acceptance.json")


if __name__ == "__main__":
    main()
