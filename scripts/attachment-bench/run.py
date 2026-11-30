#!/usr/bin/env python3
"""Measure attachment-copy substrates on Linux; optionally run a native product probe.

Baseline: python3 -I scripts/attachment-bench/run.py --out target/smoke/121-baseline
Product: add --pair /absolute/immutable/pair --probe /absolute/native-probe

The probe runs in private client HOME/XDG, with the BKPR_BENCH_* environment
listed by --help. It must write the downloaded bytes to BKPR_BENCH_DESTINATION
and print one JSON object with positive `stage_ns.upload` and `stage_ns.download`
durations in nanoseconds. Before a product run over SSH, inspect the account's
native login shell and its system startup files; OpenSSH invokes it for remote
commands. The SFTP baseline uses the internal subsystem without a login shell.
SSH product probes require unprivileged user/mount namespaces. They see a
private directory at the daemon's state path to test identical-path files.
BKPR_BENCH_REMOTE_POISON_ROOT is present only in that remote client namespace.
BKPR_BENCH_SESSION is the logical name; BKPR_BENCH_SOCKET is its local socket.
BKPR_BENCH_HOST and BKPR_BENCH_SSH_CONFIG are empty for local calls.
"""
from __future__ import annotations

import argparse
from collections import defaultdict
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import random
import pwd
import select
import shlex
import socket
import statistics
import subprocess
import sys
import tempfile
import threading
import time

HERE = Path(__file__).resolve().parent
SHOWCASE = HERE.parent / "showcase"
IMAGE_BENCH = HERE.parent / "image-bench"
LINK = IMAGE_BENCH / "link.py"
MIB = 1024**2
SIZES = (100 * MIB, 1024 * MIB)
LINK_MBIT, LINK_DELAY_MS = 1000, 10
SFTP_REQUESTS, SFTP_BUFFER = 64, 64 * 1024
RSS_INTERVAL_SECONDS = 0.025
DESTINATION = "benchhost"
SESSION = "attachments-bench"
PROBE_ENV = "SOCKET OTHER_SOCKET DAEMON_SOCKET HOST SESSION TOPOLOGY SSH_CONFIG REMOTE_BKPR SOURCE DESTINATION SIZE PANE WORKSPACE REMOTE_POISON_ROOT"

sys.dont_write_bytecode = True
sys.path[:0] = [str(SHOWCASE), str(IMAGE_BENCH)]
from runtime import Changes, OwnedProcesses, digest, native, private_environment, wait_path, write_json
from run import request, start_host


def start_ssh(owned: OwnedProcesses, root: Path, host_env: dict[str, str],
              tools: dict[str, Path], product: bool) -> dict[str, Path]:
    if Path("/etc/ssh/sshrc").exists():
        raise RuntimeError("Refusing host-global SSH startup script /etc/ssh/sshrc")
    root.mkdir(mode=0o700)
    for name in ("host", "client"):
        owned.command([tools["ssh-keygen"], "-q", "-t", "ed25519", "-N", "", "-f", root / name])
    with socket.socket() as reservation:
        reservation.bind(("127.0.0.1", 0))
        port = reservation.getsockname()[1]
    account = pwd.getpwuid(os.getuid())
    native(account.pw_shell)
    server_config = root / "sshd_config"
    # For the NixOS fish login shell, skip its host environment initializers.
    session_env = {**host_env, "__NIXOS_SET_ENVIRONMENT_DONE": "1", "__fish_nixos_general_config_sourced": "1"}
    settings = " ".join(f"{name}={value}" for name, value in session_env.items())
    force = "" if product else "ForceCommand internal-sftp\n"
    server_config.write_text(f"""ListenAddress 127.0.0.1
Port {port}
HostKey {root / 'host'}
PidFile {root / 'pid'}
AuthorizedKeysFile {root / 'client.pub'}
StrictModes no
AuthenticationMethods publickey
PasswordAuthentication no
KbdInteractiveAuthentication no
PubkeyAuthentication yes
UsePAM no
PermitRootLogin no
AllowUsers {account.pw_name}
DisableForwarding yes
PermitTTY no
UseDNS no
PrintMotd no
PermitUserRC no
SetEnv {settings}
Subsystem sftp internal-sftp
{force}LogLevel VERBOSE
""")
    daemon = owned.start("sshd", [tools["sshd"], "-D", "-e", "-f", server_config], cwd=root)
    log = owned.evidence / "sshd.log"
    with Changes([log]) as changes:
        def listening() -> bool:
            if daemon.poll() is not None:
                raise RuntimeError(f"Private sshd exited: {log.read_text()}")
            return "Server listening on" in log.read_text()

        changes.until(listening, "private loopback sshd", timeout=10)

    key_type, key, *_ = (root / "host.pub").read_text().split()
    known_hosts = root / "known_hosts"
    known_hosts.write_text(f"[127.0.0.1]:{port} {key_type} {key}\n")
    proxy = shlex.join(map(str, [tools["python"], "-I", LINK, "--mbit", LINK_MBIT,
                                  "--delay-ms", LINK_DELAY_MS, "%h", "%p"]))
    configs = {}
    for topology in ("ssh-clear", "ssh-shaped"):
        config = root / topology
        link = f"    ProxyCommand {proxy}\n" if topology == "ssh-shaped" else ""
        config.write_text(f"""Host {DESTINATION}
{link}    HostName 127.0.0.1
    Port {port}
    User {account.pw_name}
    IdentityFile {root / 'client'}
    IdentityAgent none
    IdentitiesOnly yes
    BatchMode yes
    StrictHostKeyChecking yes
    UserKnownHostsFile {known_hosts}
    GlobalKnownHostsFile /dev/null
    UpdateHostKeys no
    ClearAllForwardings yes
    Compression no
    ControlMaster no
    ControlPath none
    LogLevel ERROR
""")
        config.chmod(0o600)
        configs[topology] = config
    return configs


def link_rtt(owned: OwnedProcesses, python: Path) -> dict:
    def echo(listener: socket.socket) -> None:
        for _ in range(2):
            connection, _ = listener.accept()
            with connection:
                while byte := connection.recv(1):
                    connection.sendall(byte)

    def measure(send, receive) -> dict:
        samples = []
        for _ in range(12):
            begin = time.monotonic_ns()
            send(b"x")
            if receive() != b"x":
                raise RuntimeError("Unexpected loopback echo reply")
            samples.append((time.monotonic_ns() - begin) / 1_000_000)
        return {"samples_ms": samples, "median_ms": statistics.median(samples)}

    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        listener.settimeout(5)
        address = listener.getsockname()
        server = threading.Thread(target=echo, args=(listener,), daemon=True)
        server.start()
        with socket.create_connection(address, timeout=5) as direct:
            clear = measure(direct.sendall, lambda: direct.recv(1))
        argv = [python, "-I", LINK, "--mbit", LINK_MBIT, "--delay-ms", LINK_DELAY_MS, *address]
        with subprocess.Popen(list(map(str, argv)), env=owned.env, stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE) as shaped:
            owned.discover()
            assert shaped.stdin is not None and shaped.stdout is not None

            def receive() -> bytes:
                if not select.select([shaped.stdout], [], [], 5)[0]:
                    raise TimeoutError("Private shaped TCP echo")
                return shaped.stdout.read(1)

            try:
                limited = measure(lambda byte: os.write(shaped.stdin.fileno(), byte), receive)
            finally:
                shaped.stdin.close()
                try:
                    shaped.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    shaped.kill()
                    raise
        server.join(timeout=5)
    return {"method": "One-byte TCP echo, before SSH; first sample includes proxy startup",
            "clear": clear, "shaped": limited}


def sample_rss(owned: OwnedProcesses, stop: threading.Event, rss: dict) -> None:
    while not stop.is_set():
        owned.discover()
        total, roles = 0, defaultdict(int)
        for pid, birth in owned.births.items():
            status = Path(f"/proc/{pid}/status")
            try:
                fields = dict(line.split(":", 1) for line in status.read_text().splitlines() if ":" in line)
                observed = (status.parent / "stat").read_text().rsplit(")", 1)[1].split()[19]
                if observed != birth:
                    continue
                if fields["Name"].strip().startswith("python"):
                    args = (status.parent / "cmdline").read_bytes().split(b"\0")
                    if os.fsencode(sys.argv[0]) in args:
                        continue  # The controller's fork, before exec.
                resident = int(fields.get("VmRSS", "0").split()[0])
            except (OSError, IndexError):
                continue
            total += resident
            roles[fields["Name"].strip()] += resident
        rss["sampled_peak_total_kib"] = max(rss["sampled_peak_total_kib"], total)
        for role, resident in roles.items():
            peaks = rss["sampled_peak_by_process_name_kib"]
            peaks[role] = max(peaks.get(role, 0), resident)
        stop.wait(RSS_INTERVAL_SECONDS)


def measure(owned: OwnedProcesses, tools: dict[str, Path], argv: list, work: Path,
            env: dict[str, str], batch: bytes | None = None) -> dict:
    usage = work / "time"
    rss = {"sampled_peak_total_kib": 0, "sampled_peak_by_process_name_kib": {}}
    stop = threading.Event()
    sampler = threading.Thread(target=sample_rss, args=(owned, stop, rss))
    sampler.start()
    start = time.monotonic_ns()
    try:
        completed = subprocess.run([str(tools["time"]), "-q", "-f", "%M %U %S", "-o", str(usage),
                                    *map(str, argv)], env=env, cwd=work, input=batch,
                                   capture_output=True, timeout=900, check=False)
        elapsed = (time.monotonic_ns() - start) / 1_000_000_000
    finally:
        stop.set()
        sampler.join()
    peak, user, system = usage.read_text().split()
    usage.unlink()
    return {"argv": list(map(str, argv)), "seconds": elapsed, "exit": completed.returncode,
            "command_max_rss_kib": int(peak), "command_user_seconds": float(user),
            "command_system_seconds": float(system), **rss,
            "stdout": completed.stdout.decode(errors="replace"),
            "stderr": completed.stderr.decode(errors="replace")}


def file_size(path: Path) -> dict:
    stat = path.stat()
    return {"logical_bytes": stat.st_size, "allocated_bytes": stat.st_blocks * 512}


def masked_probe(tools: dict[str, Path], probe: Path, private: Path, state: Path) -> list:
    # A one-ID user namespace cannot name root-owned host cache ancestors.
    # Give the probe its own connected, owner-mapped temp root before dropping caps.
    bind = """
import ctypes
import os
import sys

source, target, *command = sys.argv[1:]
mount = ctypes.CDLL(None, use_errno=True).mount
for src, dst in ((source, target), (os.environ["TMPDIR"], "/mnt")):
    if mount(os.fsencode(src), os.fsencode(dst), None, 4096, None):  # MS_BIND
        raise OSError(ctypes.get_errno(), "private probe bind", dst)
os.environ["TMPDIR"] = "/mnt"
os.execv(command[0], command)
"""
    return [tools["unshare"], "--map-current-user", "--mount", "--propagation", "private", "--keep-caps",
            tools["python"], "-I", "-c", bind, private, state, tools["setpriv"],
            "--no-new-privs", "--ambient-caps=-all", "--inh-caps=-all", "--bounding-set=-all", "--", probe]


def workload(owned: OwnedProcesses, tools: dict[str, Path], work: Path, client_env: dict[str, str],
             configs: dict[str, Path], result: dict,
             product: tuple[Path, dict[str, str], Path] | None, sizes: tuple[int, ...],
             topology_filter: str | None) -> None:
    source, dest = work / "source", work / "destination"
    for size in sizes:
        generator = random.Random(size)
        with source.open("wb") as stream:
            for _ in range(size // MIB):
                stream.write(generator.randbytes(MIB))
            stream.flush()
            os.fsync(stream.fileno())
        checksum = digest(source)
        base = {"bytes": size, "source": file_size(source), "sha256": checksum}
        cases = []
        if product:
            probe, endpoint_env, state = product
            for topology in ("local", *configs):
                if topology_filter is not None and topology != topology_filter:
                    continue
                values = {**endpoint_env, "TOPOLOGY": topology, "HOST": DESTINATION if topology in configs else "",
                          "SSH_CONFIG": str(configs.get(topology, "")), "SOURCE": str(source),
                          "DESTINATION": str(dest), "SIZE": str(size)}
                argv = [probe]
                if topology in configs:
                    private = Path(client_env["HOME"]).parent / f"poison-{topology}-{size}"
                    private.mkdir(mode=0o700)
                    argv = masked_probe(tools, probe, private, state)
                    values["REMOTE_POISON_ROOT"] = str(state)
                env = {**client_env, **{f"BKPR_BENCH_{key}": value for key, value in values.items()}}
                cases.append((topology, argv, None, env))
        else:
            cases.extend((label, argv, None, client_env) for label, argv in (
                ("local-copy", [tools["cp"], "--reflink=never", "--sparse=never", source, dest]),
                ("local-reflink", [tools["cp"], "--reflink=always", source, dest]),
                ("local-stream", [tools["dd"], f"if={source}", f"of={dest}", "bs=256K", "status=none"]),
            ))
            for topology, config in configs.items():
                argv = [tools["sftp"], "-q", "-S", tools["ssh"], "-F", config, "-b", "-",
                        "-B", SFTP_BUFFER, "-R", SFTP_REQUESTS, DESTINATION]
                cases.append((topology, argv, f'get "{source}" {dest.name}\n'.encode(), client_env))
        for label, argv, batch, env in cases:
            metrics = measure(owned, tools, argv, work, env, batch)
            reflink_unavailable = (label == "local-reflink" and metrics["exit"] != 0
                                   and "Operation not supported" in metrics["stderr"])
            case = {**base, "case": label, **metrics}
            if metrics["exit"] == 0:
                case["destination"] = file_size(dest)
                case["verified"] = digest(dest) == checksum
                if product:
                    stages = json.loads(metrics["stdout"])["stage_ns"]
                    case["mib_per_second"] = {stage: size * 1e9 / (MIB * stages[stage])
                                              for stage in ("upload", "download")}
                else:
                    case["mib_per_second"] = size / MIB / metrics["seconds"]
            else:
                case["verified"] = False
                if reflink_unavailable:
                    case["reflink_unavailable"] = True
            result["cases"].append(case)
            write_json(owned.evidence / "summary.json", result)
            dest.unlink(missing_ok=True)
            if not case["verified"] and not reflink_unavailable:
                raise RuntimeError(f"{label} did not copy {size} bytes: {metrics['stderr']}")
        source.unlink()


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__,
                                     epilog="Probe variables: " + ", ".join("BKPR_BENCH_" + key
                                                                            for key in PROBE_ENV.split()))
    parser.add_argument("--out", type=Path, required=True, help="new evidence directory on the measured filesystem")
    parser.add_argument("--pair", type=Path, help="immutable matching native bkpr and bkprd")
    parser.add_argument("--probe", type=Path, help="native probe executable (product mode)")
    parser.add_argument("--size-mib", type=int, choices=tuple(size // MIB for size in SIZES))
    parser.add_argument("--topology", choices=("local", "ssh-clear", "ssh-shaped"),
                        help="limit the product matrix to one topology")
    args = parser.parse_args()
    if bool(args.pair) != bool(args.probe):
        parser.error("--pair and --probe are required together")
    if args.topology and not args.probe:
        parser.error("--topology requires --probe")
    if sys.platform != "linux" or os.getuid() == 0:
        parser.error("requires a non-root Linux login")
    if args.pair:
        args.pair = args.pair.resolve(strict=True)
        for name in ("bkpr", "bkprd"):
            native(args.pair / name)
        args.probe = native(args.probe.absolute())
    use_ssh = args.topology != "local"
    required = ["time", "df", "bash"]
    if use_ssh:
        required.extend(("ssh", "sshd", "ssh-keygen"))
    if not args.probe:
        required.extend(("sftp", "cp", "dd"))
    elif use_ssh:
        required.extend(("env", "setpriv", "unshare"))
    tools = {name: native(name) for name in required}
    tools["python"] = native(sys.executable)
    args.out.mkdir(mode=0o700, parents=True, exist_ok=False)
    out = args.out.resolve()
    with tempfile.TemporaryDirectory(prefix="bkpa.", dir="/tmp") as namespace, \
            tempfile.TemporaryDirectory(prefix="data.", dir=out) as data:
        root = Path(namespace)
        work = root / "work"
        work.symlink_to(data, target_is_directory=True)
        bin_dir, temp = root / "bin", root / "tmp"
        bin_dir.mkdir(mode=0o700)
        temp.mkdir(mode=0o700)
        for name, path in tools.items():
            (bin_dir / name).symlink_to(path)
        base = {"PATH": str(bin_dir), "LANG": "C"}
        host, client = root / "host", root / "client"
        host.mkdir(mode=0o700)
        client.mkdir(mode=0o700)
        host_env = private_environment(host, base) | {"TMPDIR": str(temp)}
        client_env = private_environment(client, base) | {"TMPDIR": str(temp)}
        owned = OwnedProcesses(host_env, out)
        try:
            result = {"mode": "product-probe" if args.probe else "copy-substrate-only",
                      "started_utc": datetime.now(timezone.utc).isoformat(), "uname": list(os.uname()),
                      "fixture_sha256": {str(path.relative_to(HERE.parent)): digest(path)
                                         for path in (HERE / "run.py", LINK,
                                                      IMAGE_BENCH / "run.py", SHOWCASE / "runtime.py")},
                      "tools": {name: {"path": str(path), "resolved": str(path.resolve())}
                                for name, path in tools.items()},
                      "rss": {"sample_interval_seconds": RSS_INTERVAL_SECONDS,
                              "sample_scope": "sum of RSS of owned descendants, shared pages may count twice",
                              "command_peak": "GNU time reported max RSS for the command"},
                      "disk": {"allocation": "st_blocks * 512, not unique physical bytes for a reflink",
                               "source": "generated and fsynced before timing; warm",
                               "destination": ("product download syncs the file before publication"
                                               if args.probe else "copy substrate does not request a destination sync"),
                               "filesystem": owned.command([tools["df"], "-B1", "-T", work]).stdout.decode()},
                      "cases": []}
            for name, flag in (("ssh", "-V"), ("sshd", "-V"), ("python", "--version"), ("cp", "--version"),
                               ("dd", "--version"), ("df", "--version"), ("time", "--version"),
                               ("bash", "--version"), ("env", "--version")):
                if name not in tools:
                    continue
                version = owned.command([tools[name], flag])
                result["tools"][name]["version"] = (version.stdout or version.stderr).decode().splitlines()[0]
            for name in ("ssh-keygen", "sftp"):
                if name in tools:
                    result["tools"][name]["version"] = result["tools"]["ssh"]["version"]
            configs = {}
            if use_ssh:
                result["link"] = {"mbit_per_direction": LINK_MBIT, "one_way_delay_ms": LINK_DELAY_MS,
                                  "rtt": link_rtt(owned, tools["python"])}
                configs = start_ssh(owned, root / "ssh", host_env, tools, bool(args.probe))
            if not args.probe:
                result["sftp"] = {"outstanding_requests": SFTP_REQUESTS, "request_bytes": SFTP_BUFFER,
                                  "compression": False}
            product = None
            if args.probe and use_ssh:
                env_dump = owned.command([tools["ssh"], "-T", "-F", configs["ssh-clear"], "--",
                                          DESTINATION, f"{shlex.quote(str(tools['env']))} -0"]).stdout
                ssh_env = dict(entry.split(b"=", 1) for entry in env_dump.split(b"\0") if b"=" in entry)
                if any(ssh_env.get(os.fsencode(key)) != os.fsencode(value)
                       for key, value in host_env.items() if key == "HOME" or key.startswith("XDG_")):
                    raise RuntimeError("SSH login did not preserve the private HOME/XDG")
                result["ssh_login_shell"] = str(native(pwd.getpwuid(os.getuid()).pw_shell))
            if args.probe:
                result["product_sha256"] = {name: digest(path) for name, path in (
                    ("bkpr", args.pair / "bkpr"), ("bkprd", args.pair / "bkprd"), ("probe", args.probe))}
                _, daemon, family = start_host(owned, args.pair, host_env, host)
                defaults = {"argv": [str(tools["bash"]), "--norc", "--noprofile"], "cwd": str(host),
                            "home": host_env["HOME"], "isolated_environment": True}
                opened = request(args.pair, host_env, daemon, family, "session_open", name=SESSION,
                                 defaults=defaults, initial=None)
                other = request(args.pair, host_env, daemon, family, "session_open",
                                name=f"{SESSION}-other", defaults=defaults, initial=None)
                session = Path(opened["socket"])
                ready = root / "echo-ready"
                responder = """
import sys
from pathlib import Path
import termios

tty = sys.stdin.fileno()
modes = termios.tcgetattr(tty)
modes[3] &= ~(termios.ECHO | termios.ECHONL)
termios.tcsetattr(tty, termios.TCSANOW, modes)
output = sys.stdout.buffer
output.write(b"\\x1b[HBKPR-BENCH-READY\\n")
output.flush()
Path(sys.argv[1]).touch()
for line in sys.stdin.buffer:
    output.write(b"\\x1b[2;1H\\x1b[J")
    output.write(line)
    output.flush()
"""
                pane_spec = {**defaults, "argv": [str(tools["python"]), "-I", "-c", responder, str(ready)],
                             "size": {"cols": 100, "rows": 30, "cell_width": 8, "cell_height": 16},
                             "title": "Attachment latency echo"}
                created = request(args.pair, host_env, session, family, "workspace_create",
                                  name="attachments", initial=pane_spec)
                wait_path(ready, timeout=10)
                pane_id, workspace_id = created["pane_id"], created["workspace_id"]
                result["pane_readiness"] = {"pane": pane_id, "workspace": workspace_id,
                                            "marker": "BKPR-BENCH-READY",
                                            "scope": "PTY application wrote and flushed; probe checks native scene"}
                values = {"SOCKET": str(session), "DAEMON_SOCKET": str(daemon),
                          "OTHER_SOCKET": str(other["socket"]), "SESSION": SESSION,
                          "PANE": pane_id, "WORKSPACE": workspace_id}
                if use_ssh:
                    remote = root / "bkpr-remote"
                    environment = [f"{key}={value}" for key, value in host_env.items()]
                    command = shlex.join([str(tools["env"]), "-i", *environment, str(args.pair / "bkpr")])
                    remote.write_text(f'#!{tools["bash"]} --norc\nexec {command} "$@"\n')
                    remote.chmod(0o700)
                    values["REMOTE_BKPR"] = str(remote)
                    result["remote_state_mask"] = "same-UID, private bind mount in the remote probe only"
                state = Path(host_env["XDG_STATE_HOME"])
                result["disk"]["daemon_filesystem"] = owned.command([tools["df"], "-B1", "-T", state]).stdout.decode()
                product = (args.probe, values, state)
            write_json(out / "summary.json", result)
            sizes = (args.size_mib * MIB,) if args.size_mib else SIZES
            workload(owned, tools, work, client_env, configs, result, product, sizes, args.topology)
        finally:
            owned.close()


if __name__ == "__main__":
    main()
