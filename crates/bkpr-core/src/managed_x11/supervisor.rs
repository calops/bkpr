use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use std::{
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd},
        unix::{
            fs::{FileTypeExt, OpenOptionsExt, PermissionsExt},
            net::UnixStream,
            process::{CommandExt, ExitStatusExt},
        },
    },
    path::Path,
    process::{Child, ChildStdout, Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

use super::{START_TIMEOUT, Startup, validate_geometry};

const CONTROL_FD: RawFd = libc::STDIN_FILENO;
const TOOL: &str = "bkpr-xvnc-host";
const TERM_GRACE: Duration = Duration::from_secs(1);
const KILL_RESCAN: Duration = Duration::from_millis(50);

pub(super) fn run(cwd: std::path::PathBuf, geometry: String, argv: Vec<OsString>) -> Result<()> {
    let mut reply = Some(io::stdout().lock());
    let result = (|| {
        let (width, height) = geometry.split_once('x').context("invalid Xvnc geometry")?;
        let (width, height) = (width.parse()?, height.parse()?);
        validate_geometry(width, height)?;
        let geometry = format!("{width}x{height}");
        let (program, args) = argv.split_first().context("missing application argv")?;
        let host_path = std::env::var_os("PATH").context("daemon PATH is unavailable")?;
        let host_tool = std::env::split_paths(&host_path)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join(TOOL))
            .find(|path| path.is_file())
            .context("install the optional bkpr-xvnc-host package on the daemon's PATH")?;
        let mut app = command(program);
        app.current_dir(cwd).args(args);
        let processes = Processes::new()?;
        let root = tempfile::Builder::new()
            .prefix("bkpr-xvnc-")
            .tempdir_in("/tmp")?;
        let result = supervise(
            &processes,
            root.path(),
            &mut reply,
            &host_tool,
            &host_path,
            &geometry,
            app,
        );
        processes
            .terminate()
            .context("stopping private Xvnc processes")?;
        root.close().context("removing private display directory")?;
        if reply.is_none() {
            if let Err(error) = result {
                eprintln!("bkprd: private Xvnc source stopped: {error:#}");
            }
            return Ok(());
        }
        result
    })();
    if let (Some(reply), Err(error)) = (reply, &result) {
        send(reply, &Startup::Failed(format!("{error:#}")))?;
    }
    result
}

fn supervise(
    processes: &Processes,
    root: &Path,
    reply: &mut Option<io::StdoutLock<'_>>,
    host_tool: &Path,
    host_path: &OsString,
    geometry: &str,
    mut app: Command,
) -> Result<()> {
    let end = Instant::now() + START_TIMEOUT;
    let mut random = [0; 22];
    File::open("/dev/urandom")?.read_exact(&mut random)?;
    let (cookie_bytes, secret) = random.split_at(16);
    let cookie = cookie_bytes
        .iter()
        .fold(String::with_capacity(32), |mut encoded, byte| {
            use std::fmt::Write as _;
            write!(encoded, "{byte:02x}").unwrap();
            encoded
        });
    let password = URL_SAFE_NO_PAD.encode(secret);
    let password_file = root.join("vnc.auth");
    let server_auth = root.join("server.auth");
    let client_auth = root.join("client.auth");
    let socket = root.join("rfb.sock");

    let tool = |subcommand| {
        let mut command = command(host_tool);
        command.env("PATH", host_path).arg(subcommand);
        command
    };
    let mut passwd = tool("vncpasswd");
    passwd.arg("-f").stdout(private_file(&password_file)?);
    processes.configure(
        &mut passwd,
        |input| writeln!(input, "{password}"),
        end,
        None,
    )?;
    ensure!(
        fs::metadata(&password_file)?.len() == 8,
        "invalid VncAuth password file"
    );

    let authorize = |file: &Path, display: &str, watched| {
        private_file(file)?;
        let mut xauth = tool("xauth");
        xauth.args(["-q", "-f"]).arg(file);
        processes.configure(
            &mut xauth,
            |input| writeln!(input, "add {display} MIT-MAGIC-COOKIE-1 {cookie}"),
            end,
            watched,
        )?;
        ensure!(
            fs::metadata(file)?.len() > 0,
            "xauth did not write the display cookie"
        );
        Ok::<_, anyhow::Error>(())
    };
    authorize(&server_auth, ":0", None)?;

    let mut xvnc = tool("Xvnc");
    xvnc.args(["-displayfd", "1", "-auth"])
        .arg(&server_auth)
        .args(["-nolisten", "tcp", "-noreset", "-geometry"])
        .arg(geometry)
        .args([
            "-depth",
            "24",
            "-dpi",
            "96",
            "-desktop",
            "Bkpr",
            "-rfbport",
            "-1",
            "-rfbunixpath",
        ])
        .arg(&socket)
        .args([
            "-rfbunixmode",
            "0600",
            "-SecurityTypes",
            "VncAuth",
            "-PasswordFile",
        ])
        .arg(&password_file)
        .args([
            "-AlwaysShared",
            "-AllowOverride=",
            "-noclipboard",
            "-AcceptCutText=0",
            "-SendCutText=0",
            "-AcceptSetDesktopSize=0",
        ])
        .stdout(Stdio::piped());
    let mut x = processes.spawn(&mut xvnc)?;
    let mut displayfd = x.stdout.take().expect("displayfd is piped");
    let x = x.id();
    let display_number = read_display(processes, x, &mut displayfd, end)?;
    let display = format!(":{display_number}");
    let metadata = fs::symlink_metadata(&socket).context("Xvnc did not create its RFB socket")?;
    ensure!(
        metadata.file_type().is_socket() && metadata.permissions().mode() & 0o777 == 0o600,
        "Xvnc RFB socket is not private"
    );
    authorize(&client_auth, &display, Some(x))?;

    let runtime = root.join("run");
    fs::create_dir(&runtime)?;
    let mut bus = OsString::from("unix:path=");
    bus.push(runtime.join("no-session-bus"));
    app.env("PATH", host_path)
        .env("HOME", root)
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_CACHE_HOME", root.join("cache"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_STATE_HOME", root.join("state"))
        .env("XDG_RUNTIME_DIR", runtime)
        .env("XDG_SESSION_TYPE", "x11")
        .env("DBUS_SESSION_BUS_ADDRESS", bus)
        .env("DISPLAY", display)
        .env("XAUTHORITY", client_auth)
        .stderr(Stdio::null());
    for (name, value) in std::env::vars_os() {
        if name.to_str().is_some_and(|name| {
            matches!(
                name,
                "LANG" | "LANGUAGE" | "XDG_CONFIG_DIRS" | "XDG_DATA_DIRS"
            ) || name.starts_with("LC_")
        }) {
            app.env(name, value);
        }
    }
    let app = processes
        .spawn(&mut app)
        .context("starting X11 application")?
        .id();
    let channel = unsafe { BorrowedFd::borrow_raw(CONTROL_FD) }.try_clone_to_owned()?;
    let control = UnixStream::from(channel);
    std::thread::Builder::new()
        .name("bkpr-xvnc-viewport".into())
        .spawn(move || {
            if let Err(error) = super::viewport::serve(&control, display_number, x, &random[..16]) {
                eprintln!("bkprd: private Xvnc viewport stopped: {error:#}");
            }
            let _ = control.shutdown(std::net::Shutdown::Write);
        })?;
    send(
        reply.take().expect("one startup reply"),
        &Startup::Ready { socket, password },
    )?;
    if let Event::Exited(pid, status) = processes.wait(&[x, app], None, None)? {
        ensure!(pid == app, "private Xvnc exited ({status})");
    }
    Ok(())
}

fn command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut command = Command::new(program);
    command
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    command
}

fn private_file(path: &Path) -> Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("creating {}", path.display()))
}

fn send(mut out: impl Write, reply: &Startup) -> Result<()> {
    serde_json::to_writer(&mut out, reply)?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}

fn read_display(
    processes: &Processes,
    pid: u32,
    fd: &mut ChildStdout,
    end: Instant,
) -> Result<u16> {
    let mut bytes = [0; 6];
    let mut used = 0;
    while used < bytes.len() {
        match processes.wait(&[pid], Some(fd.as_raw_fd()), Some(end))? {
            Event::Ready => {
                let size = fd.read(&mut bytes[used..])?;
                ensure!(
                    size > 0,
                    "Xvnc closed displayfd before reporting its display"
                );
                used += size;
                if bytes[used - 1] == b'\n' {
                    return std::str::from_utf8(&bytes[..used - 1])?
                        .parse()
                        .context("invalid Xvnc display number");
                }
            }
            event => return Err(event.startup_error("Xvnc")),
        }
    }
    bail!("invalid Xvnc display number")
}

struct Processes(OwnedFd);

enum Event {
    Ready,
    Stopped,
    TimedOut,
    Exited(u32, ExitStatus),
}

impl Event {
    fn startup_error(self, stage: &str) -> anyhow::Error {
        match self {
            Self::Ready => anyhow::anyhow!("unexpected readiness while starting {stage}"),
            Self::Stopped => anyhow::anyhow!("{stage} startup cancelled"),
            Self::TimedOut => anyhow::anyhow!("{stage} startup timed out"),
            Self::Exited(_, status) => anyhow::anyhow!("{stage} exited during startup ({status})"),
        }
    }
}

impl Processes {
    fn new() -> Result<Self> {
        // Exclusive, single-thread wait ownership includes descendants that call setsid or double fork.
        File::open("/proc/thread-self/children").context("opening the supervisor's child list")?;
        if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } < 0 {
            return Err(io::Error::last_os_error()).context("owning X11 subprocesses");
        }
        unsafe {
            libc::umask(0o077);
            if libc::signal(libc::SIGCHLD, libc::SIG_DFL) == libc::SIG_ERR {
                return Err(io::Error::last_os_error())
                    .context("claiming supervisor wait ownership");
            }
            let mut signals = std::mem::zeroed();
            libc::sigemptyset(&mut signals);
            for signal in [libc::SIGCHLD, libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
                libc::sigaddset(&mut signals, signal);
            }
            if libc::sigprocmask(libc::SIG_BLOCK, &signals, std::ptr::null_mut()) < 0 {
                return Err(io::Error::last_os_error()).context("blocking supervisor signals");
            }
            let fd = libc::signalfd(-1, &signals, libc::SFD_CLOEXEC | libc::SFD_NONBLOCK);
            if fd < 0 {
                return Err(io::Error::last_os_error())
                    .context("opening supervisor signal descriptor");
            }
            Ok(Self(OwnedFd::from_raw_fd(fd)))
        }
    }

    fn spawn(&self, command: &mut Command) -> Result<Child> {
        unsafe {
            command.pre_exec(|| {
                let mut mask = std::mem::zeroed();
                libc::sigemptyset(&mut mask);
                if libc::sigprocmask(libc::SIG_SETMASK, &mask, std::ptr::null_mut()) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        command
            .spawn()
            .with_context(|| format!("executing {:?}", command.get_program()))
    }

    fn configure(
        &self,
        command: &mut Command,
        write_input: impl FnOnce(&mut dyn Write) -> io::Result<()>,
        end: Instant,
        other: Option<u32>,
    ) -> Result<()> {
        let mut child = self.spawn(command.stdin(Stdio::piped()))?;
        let mut input = child.stdin.take().expect("tool stdin is piped");
        let written = write_input(&mut input);
        drop(input);
        let watched = [child.id(), other.unwrap_or(0)];
        match self.wait(&watched, None, Some(end))? {
            Event::Exited(pid, status) if pid == child.id() && status.success() => Ok(written?),
            event => Err(event.startup_error("display authentication setup")),
        }
    }

    fn wait(&self, watched: &[u32], output: Option<RawFd>, end: Option<Instant>) -> Result<Event> {
        loop {
            while let Wait::Exited(pid, status) = reap()? {
                if watched.contains(&pid) {
                    return Ok(Event::Exited(pid, status));
                }
            }
            let mut fds = [
                pollfd(CONTROL_FD),
                pollfd(self.0.as_raw_fd()),
                pollfd(output.unwrap_or(-1)),
            ];
            if end.is_none() {
                fds[0].events = libc::POLLRDHUP;
            }
            if !poll(&mut fds, end)? {
                return Ok(Event::TimedOut);
            }
            if fds[0].revents != 0 || fds[1].revents != 0 && self.stop_signal()? {
                return Ok(Event::Stopped);
            }
            if fds[2].revents != 0 {
                return Ok(Event::Ready);
            }
        }
    }

    fn stop_signal(&self) -> Result<bool> {
        let mut stop = false;
        loop {
            let mut info = std::mem::MaybeUninit::<libc::signalfd_siginfo>::uninit();
            let len = unsafe {
                libc::read(
                    self.0.as_raw_fd(),
                    info.as_mut_ptr().cast(),
                    size_of::<libc::signalfd_siginfo>(),
                )
            };
            if len < 0 {
                let error = io::Error::last_os_error();
                match error.kind() {
                    io::ErrorKind::Interrupted => continue,
                    io::ErrorKind::WouldBlock => return Ok(stop),
                    _ => return Err(error.into()),
                }
            }
            ensure!(
                len as usize == size_of::<libc::signalfd_siginfo>(),
                "short supervisor signal read"
            );
            stop |= unsafe { info.assume_init() }.ssi_signo != libc::SIGCHLD as u32;
        }
    }

    fn terminate(&self) -> Result<()> {
        let end = Instant::now() + TERM_GRACE;
        signal_children(libc::SIGTERM)?;
        loop {
            match reap()? {
                Wait::None => return Ok(()),
                Wait::Exited(..) => continue,
                Wait::Pending => {}
            }
            if !poll(&mut [pollfd(self.0.as_raw_fd())], Some(end))? {
                break;
            }
            self.stop_signal()?;
        }
        self.kill_remaining(|| signal_children(libc::SIGKILL))
    }

    fn kill_remaining(&self, mut signal: impl FnMut() -> Result<()>) -> Result<()> {
        loop {
            signal()?;
            let mut reaped = false;
            loop {
                match reap()? {
                    Wait::None => return Ok(()),
                    Wait::Exited(..) => reaped = true,
                    Wait::Pending => break,
                }
            }
            // Reaping can expose newly adopted children. Even without an exit to
            // wake us, retry: procfs may have omitted a live child during the scan.
            if !reaped
                && poll(
                    &mut [pollfd(self.0.as_raw_fd())],
                    Some(Instant::now() + KILL_RESCAN),
                )?
            {
                self.stop_signal()?;
            }
        }
    }
}

fn signal_children(signal: libc::c_int) -> Result<()> {
    // waitpid can reap children of any supervisor thread; adoption can move
    // a child to the thread-group leader.
    for task in fs::read_dir("/proc/self/task").context("listing supervisor threads")? {
        let listing = match fs::read_to_string(task?.path().join("children")) {
            Ok(listing) => listing,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error).context("reading the supervisor's owned children"),
        };
        for pid in listing.split_whitespace() {
            let pid: libc::pid_t = pid.parse()?;
            // The sole reaper has not yet freed any listed PID for reuse.
            if unsafe { libc::kill(pid, signal) } < 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::ESRCH) {
                    return Err(error.into());
                }
            }
        }
    }
    Ok(())
}

enum Wait {
    None,
    Pending,
    Exited(u32, ExitStatus),
}

fn reap() -> Result<Wait> {
    loop {
        let mut raw = 0;
        match unsafe { libc::waitpid(-1, &mut raw, libc::WNOHANG) } {
            0 => return Ok(Wait::Pending),
            pid if pid > 0 => return Ok(Wait::Exited(pid as u32, ExitStatus::from_raw(raw))),
            _ => match io::Error::last_os_error() {
                error if error.raw_os_error() == Some(libc::ECHILD) => return Ok(Wait::None),
                error if error.kind() == io::ErrorKind::Interrupted => {}
                error => return Err(error.into()),
            },
        }
    }
}

pub(super) fn pollfd(fd: RawFd) -> libc::pollfd {
    libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    }
}

pub(super) fn poll(fds: &mut [libc::pollfd], end: Option<Instant>) -> Result<bool> {
    loop {
        let timeout = end.map_or(-1, |end| {
            let nanos = end.saturating_duration_since(Instant::now()).as_nanos();
            nanos.div_ceil(1_000_000).min(i32::MAX as u128) as i32
        });
        match unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) } {
            n if n >= 0 => return Ok(n != 0),
            _ => {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error.into());
                }
            }
        }
    }
}

#[cfg(test)]
mod cleanup_tests;
