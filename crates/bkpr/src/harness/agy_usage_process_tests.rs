use super::*;
use std::{
    io::{Read, Write},
    os::unix::net::UnixStream,
};

fn fixture(name: &str, root: &Path) -> Result<Command> {
    let module = module_path!().split_once("::").unwrap().1;
    let mut command = Command::new(std::env::current_exe()?);
    command
        .env_clear()
        .args([
            "--exact",
            &format!("{module}::{name}"),
            "--ignored",
            "--nocapture",
        ])
        .env("BKPR_USAGE_FIXTURE_ROOT", root)
        .env("HOME", root.join("home"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_CACHE_HOME", root.join("cache"))
        .env("XDG_RUNTIME_DIR", root.join("runtime"));
    if let Some(path) = std::env::var_os("LD_LIBRARY_PATH") {
        command.env("LD_LIBRARY_PATH", path);
    }
    Ok(command)
}

/// The process group of a live `pid`.
fn process_group(pid: i32) -> i32 {
    let pid = rustix::process::Pid::from_raw(pid).unwrap();
    rustix::process::getpgid(Some(pid)).unwrap().as_raw_pid()
}

fn fixture_root() -> Result<std::path::PathBuf> {
    std::env::var_os("BKPR_USAGE_FIXTURE_ROOT")
        .map(Into::into)
        .context("private fixture root")
}

#[test]
#[ignore = "isolated native utility"]
#[allow(
    clippy::zombie_processes,
    reason = "The native fixture deliberately leaves a live child for the production utility owner."
)]
fn native_utility_fixture() -> Result<()> {
    let root = fixture_root()?;
    let mut descendant = fixture("native_descendant_fixture", &root)?;
    descendant.stdin(Stdio::null()).stderr(Stdio::null());
    if root.join("closed-stdio").exists() {
        descendant.stdout(Stdio::null());
    }
    let _child = descendant.spawn()?;
    let mut control = UnixStream::connect(root.join("ready.sock"))?;
    control.write_all(b"R")?;
    let mut action = [0];
    control.read_exact(&mut action)?;
    match action[0] {
        b'X' => return Ok(()),
        b'E' => std::process::exit(12),
        b'F' => {
            std::io::stdout().write_all(&vec![b'x'; 8192])?;
            std::io::stdout().flush()?;
        }
        b'I' => unsafe {
            libc::close(0);
        },
        _ => {}
    }
    loop {
        thread::park();
    }
}

#[test]
#[ignore = "isolated owned descendant"]
fn native_descendant_fixture() -> Result<()> {
    let mut control = UnixStream::connect(fixture_root()?.join("ready.sock"))?;
    control.write_all(b"D")?;
    loop {
        thread::park();
    }
}

struct OwnedPid(libc::pid_t);
impl Drop for OwnedPid {
    fn drop(&mut self) {
        if self.0 != 0 {
            unsafe {
                libc::kill(self.0, libc::SIGKILL);
                libc::waitpid(self.0, std::ptr::null_mut(), 0);
            }
        }
    }
}

#[test]
#[ignore = "isolated Linux subreaper controller"]
fn process_group_controller_fixture() -> Result<()> {
    rustix::process::set_child_subreaper(Some(rustix::process::getpid()))
        .context("fixture subreaper")?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        for mode in [
            "cancel", "abort", "timeout", "output", "write", "exit", "success",
        ] {
            let root = tempfile::tempdir_in(fixture_root()?)?;
            if matches!(mode, "exit" | "success") {
                std::fs::write(root.path().join("closed-stdio"), [])?;
            }
            let listener = tokio::net::UnixListener::bind(root.path().join("ready.sock"))?;
            let mut exits = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child())?;
            let command = fixture("native_utility_fixture", root.path())?;
            let cancelled = CancellationToken::new();
            let token = cancelled.clone();
            let input = (mode == "write").then(|| vec![0; 1024 * 1024]);
            let task = tokio::spawn(async move { invoke(command, input, 4096, &token).await });
            let mut root_pid = 0;
            let mut descendant = OwnedPid(0);
            let mut root_control = None;
            for _ in 0..2 {
                let (mut control, _) =
                    tokio::time::timeout(Duration::from_secs(5), listener.accept()).await??;
                let pid = control.peer_cred()?.pid().context("native peer PID")?;
                let mut role = [0];
                tokio::time::timeout(Duration::from_secs(5), control.read_exact(&mut role))
                    .await??;
                if role[0] == b'R' {
                    root_pid = pid;
                    root_control = Some(control);
                } else {
                    ensure!(role[0] == b'D', "native descendant role");
                    descendant.0 = pid;
                }
            }
            assert_eq!(process_group(root_pid), root_pid);
            assert_eq!(process_group(descendant.0), root_pid);
            let mut control = root_control.context("native root ready")?;
            match mode {
                "cancel" => cancelled.cancel(),
                "abort" => task.abort(),
                "timeout" => {
                    tokio::time::pause();
                    tokio::time::advance(Duration::from_secs(21)).await;
                }
                "output" => control.write_all(b"F").await?,
                "write" => control.write_all(b"I").await?,
                "exit" => control.write_all(b"E").await?,
                "success" => control.write_all(b"X").await?,
                _ => unreachable!(),
            }
            let outcome = tokio::time::timeout(Duration::from_secs(5), task).await?;
            if mode == "timeout" {
                tokio::time::resume();
            }
            if mode == "abort" {
                assert!(outcome.unwrap_err().is_cancelled());
            } else {
                let result = outcome?;
                match mode {
                    "success" => {
                        result?;
                    }
                    "cancel" => {
                        assert_eq!(result.unwrap_err().to_string(), "native usage cancelled")
                    }
                    "timeout" => {
                        assert_eq!(result.unwrap_err().to_string(), "native usage deadline")
                    }
                    "output" => assert_eq!(
                        result.unwrap_err().to_string(),
                        "native usage output exceeds capacity"
                    ),
                    "exit" => assert_eq!(
                        result.unwrap_err().to_string(),
                        "native usage utility failed"
                    ),
                    "write" => assert_eq!(
                        result
                            .unwrap_err()
                            .downcast_ref::<std::io::Error>()
                            .unwrap()
                            .kind(),
                        std::io::ErrorKind::BrokenPipe
                    ),
                    _ => unreachable!(),
                }
            }
            let mut root_pid = OwnedPid(root_pid);
            let root_wait =
                unsafe { libc::waitpid(root_pid.0, std::ptr::null_mut(), libc::WNOHANG) };
            if root_wait != 0 {
                root_pid.0 = 0;
            }
            assert_eq!(root_wait, -1, "{mode}: production owner must reap root");
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::ECHILD)
            );
            let status = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let mut status = 0;
                    let waited = unsafe { libc::waitpid(descendant.0, &mut status, libc::WNOHANG) };
                    if waited == descendant.0 {
                        descendant.0 = 0;
                        return Ok::<_, anyhow::Error>(status);
                    }
                    ensure!(waited == 0, "exact adopted descendant wait");
                    exits
                        .recv()
                        .await
                        .context("descendant exit signal closed")?;
                }
            })
            .await??;
            assert!(
                libc::WIFSIGNALED(status),
                "{mode}: descendant must be terminated"
            );
            assert_eq!(libc::WTERMSIG(status), libc::SIGKILL);
            eprintln!(
                "{mode}: live same-group root reaped; exact adopted descendant killed/reaped"
            );
        }
        Ok::<_, anyhow::Error>(())
    })
}

#[test]
fn native_usage_groups_clean_live_descendants_on_every_terminal_path() -> Result<()> {
    let root = tempfile::tempdir()?;
    let output = fixture("process_group_controller_fixture", root.path())?.output()?;
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    eprint!("{}", String::from_utf8_lossy(&output.stderr));
    Ok(())
}
