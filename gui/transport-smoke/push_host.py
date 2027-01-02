"""Private native session, real OpenSSH and authenticated synthetic OSC actor."""

import contextlib
import errno
import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import sys
import uuid

from channels import channel_commands, channel_console
from run import freeze, pair_versions, private_env, require, wait_for
from runtime import digest, native

SESSION = "push-source"
WORKSPACE = "Push observatory"
PROMPT = "PRIVATE_PROMPT_MUST_NEVER_PUSH"
SSH_PORT = 2222


def ssh_connections():
    return subprocess.check_output([native("ss"), "-Htn", "state", "established",
                                    f"( sport = :{SSH_PORT} )"], timeout=10).splitlines()


def ssh_listening():
    return bool(subprocess.check_output([native("ss"), "-Hltn", f"( sport = :{SSH_PORT} )"], timeout=10).strip())


def mount_tool(name):
    paths = os.pathsep.join(path for path in os.get_exec_path() if not path.startswith("/run/wrappers/"))
    return native(shutil.which(name, path=paths) or name)


def mount_host_root(root):
    jail = root / "jail"
    jail.mkdir()
    mount = mount_tool("mount")

    def mount_at(*options):
        subprocess.run([mount, *options], timeout=10, check=True)

    def bind(source, *, writable=False):
        source = Path(source)
        destination = jail / source.relative_to("/")
        destination.parent.mkdir(exist_ok=True, parents=True)
        if source.is_symlink():
            destination.symlink_to(os.readlink(source))
            return
        if source.is_dir():
            destination.mkdir()
        else:
            destination.touch()
        mount_at("--bind" if writable else "--rbind", source, destination)
        if not writable:
            mount_at("-o", "remount,bind,ro", destination)

    mount_at("--bind", jail, jail)
    for path in ("/nix", "/proc", "/bin", "/usr", "/lib", "/lib64", "/run/current-system"):
        if Path(path).exists():
            bind(path)
    bind(root, writable=True)
    for name in ("null", "zero", "random", "urandom", "tty"):
        bind(f"/dev/{name}", writable=True)
    dev = jail / "dev"
    (dev / "pts").mkdir()
    mount_at("-t", "devpts", "-o", "newinstance,ptmxmode=0666,mode=0620", "devpts", dev / "pts")
    (dev / "ptmx").symlink_to("pts/ptmx")
    (dev / "fd").symlink_to("/proc/self/fd")
    etc = jail / "etc"
    etc.mkdir()
    (etc / "nsswitch.conf").write_text("passwd: files\ngroup: files\nshadow: files\nhosts: files\n")
    (etc / "group").write_text(f"bkpr-fixture:x:{os.getgid()}:\n")
    return jail


def fixture_passwd(jail, user, home, shell, password_hash="fixture"):
    (jail / "etc/passwd").write_text(f"{user}:{password_hash}:{os.getuid()}:{os.getgid()}:Fixture:{home}:{shell}\n")


def start_jailed_daemon(owned, prefix, bkpr, bkprd, root):
    endpoint = Path(owned.env["XDG_RUNTIME_DIR"]) / "bkpr/d"
    state = Path(owned.env["XDG_STATE_HOME"]) / "bkpr"
    for directory in (endpoint.parent, state):
        directory.mkdir(mode=0o700)
    daemon = owned.start("daemon", [*prefix, bkprd, "--bkpr", bkpr, "--socket", endpoint, "--state-root", state,
                                    "--home", owned.env["HOME"], "--cwd", root])
    log = owned.evidence / "daemon.log"

    def ready():
        require(daemon.poll() is None, "Private daemon exited before readiness")
        for line in log.read_text().splitlines():
            if line.startswith("{"):
                message = json.loads(line)
                if message.get("ready") is True and endpoint.is_socket():
                    return message["version"]
        return None

    return daemon, endpoint, wait_for(ready, "jailed native daemon readiness")


class Host:
    def __init__(self, pair, owned, root, ca, receipt):
        self.owned, self.root = owned, root
        pair_dir = root / "pair"
        pair_dir.mkdir()
        self.bkpr, bkprd = (freeze(pair / name, pair_dir / name) for name in ("bkpr", "bkprd"))
        receipt.update(pair={"bkpr": digest(self.bkpr), "bkprd": digest(bkprd),
                            "versions": pair_versions(owned, self.bkpr, bkprd, root)})
        tools = root / "bin"
        tools.mkdir()
        actor = tools / "claude"
        compiler = shutil.which("cc")
        require(compiler, "Native fixture requires a C compiler")
        subprocess.run([compiler, "-std=c17", "-Wall", "-Wextra", "-Werror", "-O2",
                        Path(__file__).with_name("push-actor.c"), "-o", actor], check=True, timeout=30)
        receipt["synthetic_actor_sha256"] = digest(actor)
        bash = native("bash")
        owned.env.update(PATH=os.pathsep.join(map(str, (tools, pair_dir, os.defpath))),
                         SHELL=str(bash), SSL_CERT_FILE=str(ca))
        self.jail = mount_host_root(root)
        fixture_passwd(self.jail, "bkpr-push-fixture", owned.env["HOME"], bash)
        self.prefix = [native("chroot"), self.jail]
        self.daemon, self.endpoint, self.family = start_jailed_daemon(owned, self.prefix, self.bkpr, bkprd, root)
        self.daemon_id = self.request(self.endpoint, "daemon_info")["daemon"]
        require(self.daemon_id["pid"] == self.daemon.pid, "Unexpected native daemon identity")
        defaults = {"argv": [str(bash), "--noprofile", "--norc"], "cwd": str(root),
                    # The daemon prepares this HOME itself and refuses one that already holds files.
                    "home": str(root / "shell-home"), "isolated_environment": True}
        opened = self.request(self.endpoint, "session_open", name=SESSION, defaults=defaults, initial=None)
        self.session = opened["session"]
        require(self.session["daemon_id"] == self.daemon_id["daemon_id"] and self.session["name"] == SESSION,
                "Native session did not belong to the fixture host")
        self.session_endpoint = Path(opened["socket"])
        require(self.session_endpoint.is_relative_to(self.endpoint.parent) and self.session_endpoint.is_socket(),
                "Native session escaped the private runtime")
        self.fifo = root / "status"
        os.mkfifo(self.fifo, 0o600)
        spec = {**defaults, "argv": [*defaults["argv"], "-c", "exec bkpr run claude -- -- " + shlex.quote(str(self.fifo))],
                "home": owned.env["HOME"], "isolated_environment": False, "title": None,
                "size": {"cols": 80, "rows": 24, "cell_width": 8, "cell_height": 16}}
        self.pane = self.request(self.session_endpoint, "workspace_create", name=WORKSPACE, initial=spec)["pane_id"]
        binding = wait_for(self.managed, "Synthetic actor did not acquire real native launch/conversation authority")
        receipt["source"] = {"session": self.session, "pane_id": self.pane, "launch_id": binding["launch_id"]}

    def request(self, endpoint, op, **fields):
        payload = json.dumps({"version": self.family, "op": op, **fields}).encode()
        result = self.owned.command([*self.prefix, self.bkpr, "request", "--socket", endpoint, "-"],
                                    input=payload, timeout=35)
        reply = json.loads(result.stdout)
        require(reply.get("ok") is True, f"Fixture native {op} failed: {reply.get('error')}")
        return reply["result"]

    def notifications(self, method, **fields):
        return self.request(self.endpoint, "notifications", request={"method": method, **fields})

    def push(self, method, **fields):
        return self.notifications("push", request={"method": method, **fields})

    def records(self):
        query = {"scope": {"session_id": self.session["session_id"]}, "kinds": ["attention"], "limit": 16}
        return self.notifications("inspect", query=query, after=None)["notifications"]

    def pane_state(self):
        snapshot = self.request(self.session_endpoint, "inspect")["registry"]
        return next((row for row in snapshot["panes"] if row["id"] == self.pane), {})

    def managed(self):
        binding = (self.pane_state().get("harness") or {}).get("managed") or {}
        return binding if binding.get("launch_id") and (binding.get("conversation") or {}).get("id") else None

    def emit(self, state):
        def writable():
            try:
                return os.open(self.fifo, os.O_WRONLY | os.O_NONBLOCK)
            except OSError as error:
                if error.errno == errno.ENXIO:
                    return None
                raise
        fd = wait_for(writable, "PTY actor did not open status fixture FIFO")
        with os.fdopen(fd, "w") as stream:
            stream.write(state + "\n")
        wait_for(lambda: self.pane_state().get("title") == f"processed-{state}",
                 "Backend did not process actual PTY status")

    def role(self, command):
        """Send one Coordinator command as the synthetic agent and return the backend's complete reply."""
        reply = self.fifo.with_name(self.fifo.name + ".role.json")
        reply.unlink(missing_ok=True)
        self.emit(command)

        # The title still reads "processed" when a command repeats, so only the new reply shows it was handled.
        def complete():
            with contextlib.suppress(FileNotFoundError, json.JSONDecodeError):
                return json.loads(reply.read_text())

        return wait_for(complete, f"backend reply to {command}")

    def agent_request(self, request):
        """Send a capture request through the authenticated synthetic agent."""
        self.emit("working")
        self.fifo.with_name(self.fifo.name + ".post.json").write_text(json.dumps(request))
        self.emit("post")
        return json.loads(self.fifo.with_name(self.fifo.name + ".posted.json").read_text())

    def post_report(self, text):
        """Post a user-attention report to #desk as the authenticated synthetic agent."""
        self.agent_request({"method": "channel_post", "channel_id": "#desk", "intent": "report",
                            "idempotency_key": f"fixture-{uuid.uuid4().hex}", "text": text})

    def channel_user(self):
        """Open registered user consoles with a private fixture identity."""
        root = self.root
        self.owned.command([native("ssh-keygen"), "-q", "-t", "ed25519", "-N", "", "-f", root / "client"])
        with (root / "authorized_keys").open("ab") as keys:
            keys.write(b"restrict " + (root / "client.pub").read_bytes())
        env = private_env(root / "chat-user")
        console = channel_console(self.bkpr, native("ssh"), root, SSH_PORT, "bkpr-push-fixture", self.session, env)

        def attempt(label, source):
            result = subprocess.run(console, cwd=env["HOME"], env=env, stdin=source, capture_output=True, timeout=60)
            require(result.returncode == 0, f"{label} failed over private SSH: {result.stderr.decode(errors='replace')}")
            return result.stdout.decode()

        def commands(label, requests):
            return channel_commands(attempt, label, self.session, requests)

        return commands

    def prepare_ssh(self, device_key, *, password=None):
        require(not any(Path(path).exists() for path in ("/etc/ssh/sshrc", "/usr/local/etc/sshrc")),
                "Refusing system-wide SSH startup scripts")
        root, owned, bkpr = self.root, self.owned, self.bkpr
        user = "bkpr-push-fixture"
        host_key = root / "host"
        owned.command([native("ssh-keygen"), "-q", "-t", "ed25519", "-N", "", "-f", host_key])
        password_hash = "fixture"
        if password is None:
            keys = root / "authorized_keys"
            keys.write_bytes(b"restrict " + device_key + b"\n")
        else:
            keys = Path(owned.env["HOME"]) / ".ssh/authorized_keys"
            password_hash = owned.command(
                [native("openssl"), "passwd", "-6", "-stdin"],
                input=(password + "\n").encode(),
            ).stdout.decode().strip()
            shadow = self.jail / "etc/shadow"
            shadow.write_text(f"{user}:{password_hash}:20000:0:99999:7:::\n")
            shadow.chmod(0o600)
            ldd = Path(shutil.which("ldd") or "").resolve(strict=True)
            require(ldd.is_relative_to("/nix/store") and ldd.is_file(), "Expected the devshell’s glibc ldd")
            deps = owned.command([ldd, native("sshd")]).stdout.decode()
            pam = next(Path(line.split()[2]).parent / "security/pam_unix.so"
                       for line in deps.splitlines() if line.strip().startswith("libpam.so."))
            require(pam.is_file(), "The fixture OpenSSH needs the pinned PAM Unix module")
            pam_config = self.jail / "etc/pam.d"
            pam_config.mkdir()
            permit = pam.with_name("pam_permit.so")
            (pam_config / "sshd").write_text(
                f"auth required {pam}\naccount required {pam}\nsession required {permit}\n"
            )
        bash = native("bash")
        installer_header = "sh -c '# bkpr-device-key-enrollment-v1\n" if password else None
        installer_env = {**owned.env, "PATH": os.pathsep.join(map(str, (
            native("mkdir").parent, native("awk").parent, native("sh").parent,
        )))}
        login = root / "ssh-login"
        routes = (("list",), ("__remote-helper", "--stdio"), ("__remote-notifications", "--stdio"))
        accepted = {f"exec '{bkpr}' {' '.join(argv)}": argv for argv in routes}
        accepted.update({f"exec 'bkpr' {' '.join(argv)}": argv for argv in routes})
        accepted[f"'{bkpr}' __remote-helper --stdio"] = ("__remote-helper", "--stdio")
        accepted["'bkpr' __remote-helper --stdio"] = ("__remote-helper", "--stdio")
        login.write_text(f"""#!{native(sys.executable)} -IS
import os
import sys
if sys.argv[1:] != ["-c", "bkpr-fixture-helper"]:
    raise SystemExit("fixture does not provide a shell")
command = os.environ.get("SSH_ORIGINAL_COMMAND", "")
installer_header = {installer_header!r}
if installer_header and command.startswith(installer_header):
    os.chdir({owned.env["HOME"]!r})
    os.execve({str(bash)!r}, ("bash", "--noprofile", "--norc", "-c", command), {installer_env!r})
args = {accepted!r}.get(command)
if args is None:
    raise SystemExit("unrecognized fixture Bkpr command")
os.chdir({owned.env["HOME"]!r})
argv = ({str(bkpr)!r}, *args)
if os.path.exists({str(root / "withhold")!r}):
    argv = ({str(native(sys.executable))!r}, "-IS", {str(root / "withhold.py")!r}, {str(root / "withhold")!r}, *argv)
os.execve(argv[0], argv, {owned.env!r})
""")
        login.chmod(0o500)
        shutil.copy(Path(__file__).with_name("withhold.py"), root / "withhold.py")
        fixture_passwd(self.jail, user, owned.env["HOME"], login, password_hash=password_hash)
        config = root / "sshd.conf"
        config.write_text(f"""ListenAddress 127.0.0.1
Port {SSH_PORT}
HostKey {host_key}
HostKeyAlgorithms ssh-ed25519
PidFile {root / 'sshd.pid'}
AuthorizedKeysFile {keys}
StrictModes no
UsePAM {"yes" if password is not None else "no"}
AuthenticationMethods {"any" if password is not None else "publickey"}
PasswordAuthentication {"yes" if password is not None else "no"}
KbdInteractiveAuthentication no
PermitRootLogin no
AllowUsers {user}
DisableForwarding yes
PermitTTY no
PermitUserRC no
PermitUserEnvironment no
UseDNS no
PrintMotd no
LoginGraceTime 12
ForceCommand bkpr-fixture-helper
LogLevel VERBOSE
""")
        self.server = [*self.prefix, native("setpriv"), "--no-new-privs", "--ambient-caps=-all",
                       "--inh-caps=-all", "--bounding-set=-all", "--",
                       native("sshd"), "-D", "-e", "-f", config]
        owned.command([*self.server, "-t"])
        public = (root / "host.pub").read_text().split()
        return {"address": f"127.0.0.1:{SSH_PORT}", "username": user, "remote_bkpr_bin": str(bkpr)}, " ".join(public[:2])

    def withhold_receipt(self, text):
        """Lose every reply to a later connection once it has carried `text` to the daemon."""
        (self.root / "withhold").write_text(text)

    def dispatches(self):
        """How many times a connection has carried the withheld text."""
        log = self.root / "withhold.log"
        return len(log.read_text().splitlines()) if log.exists() else 0

    def start_ssh(self, label):
        process = self.owned.start(label, self.server)
        wait_for(lambda: ssh_listening() or process.poll() is not None, "private SSH listener")
        require(process.poll() is None, "Private OpenSSH exited before authentication")
        return process

    def stop(self):
        self.request(self.endpoint, "daemon_shutdown", daemon_id=self.daemon_id["daemon_id"])
        require(self.daemon.wait(timeout=30) == 0, "Private daemon did not shut down normally")
