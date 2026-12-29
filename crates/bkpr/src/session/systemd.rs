use super::HostPaths;
use anyhow::{Context, Result, ensure};
use std::{
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

pub(super) struct Launch {
    uid: u32,
    runtime: PathBuf,
    unit: String,
}

fn tool(name: &str) -> Result<PathBuf> {
    ["/usr/bin", "/bin", "/run/current-system/sw/bin"]
        .into_iter()
        .map(|dir| Path::new(dir).join(name))
        .find(|path| path.is_file())
        .with_context(|| format!("install the systemd {name} executable on the SSH host"))
}

fn systemd_cgroup(cgroups: &str) -> Option<&str> {
    let mut unified = None;
    for line in cgroups.lines() {
        let mut fields = line.splitn(3, ':');
        if let (Some(id), Some(controllers), Some(path)) =
            (fields.next(), fields.next(), fields.next())
        {
            if controllers == "name=systemd" {
                return Some(path);
            }
            if id == "0" && controllers.is_empty() {
                unified = Some(path);
            }
        }
    }
    unified
}

fn session_scope(path: &str) -> bool {
    path.split('/')
        .any(|part| part.starts_with("session-") && part.ends_with(".scope"))
}

fn needs_service(cgroups: &str, runtime: &Path, systemd_booted: bool) -> bool {
    systemd_cgroup(cgroups).is_some_and(session_scope)
        || (systemd_booted && runtime.starts_with("/run/user"))
}

fn validate_runtime(properties: &str, runtime: &Path) -> Result<()> {
    ensure!(
        properties.lines().any(|line| line == "Linger=yes"),
        "the SSH user has no systemd lingering; ask the host administrator to enable lingering for this user, or attach to an already-running bkprd"
    );
    ensure!(
        properties.lines().any(|line| line
            .strip_prefix("RuntimePath=")
            .is_some_and(|path| !path.is_empty() && Path::new(path) == runtime)),
        "use the logind-managed XDG_RUNTIME_DIR on the SSH host so the session sockets survive logout (selected {})",
        runtime.display()
    );
    Ok(())
}

impl Launch {
    pub(super) async fn resolve(
        paths: &HostPaths,
        cancellation: &CancellationToken,
    ) -> Result<Option<Self>> {
        let runtime = paths
            .socket
            .parent()
            .and_then(Path::parent)
            .context("remote socket needs a runtime root")?;
        let cgroups = fs::read_to_string("/proc/self/cgroup")
            .context("checking whether the SSH helper is in a logind session scope")?;
        if !needs_service(&cgroups, runtime, Path::new("/run/systemd/system").is_dir()) {
            return Ok(None);
        }
        let uid = rustix::process::geteuid().as_raw();
        let mut loginctl = tokio::process::Command::new(tool("loginctl")?);
        loginctl
            .env_clear()
            .args(["--no-pager", "--no-ask-password", "show-user"])
            .arg(uid.to_string())
            .args(["--property=Linger", "--property=RuntimePath"])
            .stdin(Stdio::null())
            .kill_on_drop(true);
        let result = tokio::select! {
            biased;
            _ = cancellation.cancelled() => anyhow::bail!("remote session preparation cancelled"),
            result = tokio::time::timeout(Duration::from_secs(5), loginctl.output()) => {
                result.context("timed out checking remote systemd lingering and runtime")??
            }
        };
        ensure!(
            result.status.success(),
            "cannot verify remote systemd lingering and runtime with loginctl: {}",
            String::from_utf8_lossy(&result.stderr).trim()
        );
        validate_runtime(std::str::from_utf8(&result.stdout)?, runtime)?;
        ensure!(
            super::private_directory(runtime, false)?,
            "the logind-managed XDG_RUNTIME_DIR is absent on the SSH host"
        );
        Ok(Some(Self {
            uid,
            runtime: runtime.to_owned(),
            unit: format!("bkpr-host-{}.service", uuid::Uuid::new_v4().simple()),
        }))
    }

    pub(super) fn command(&self, daemon: &Command) -> Result<Command> {
        let env = Path::new("/usr/bin/env");
        ensure!(env.is_file(), "install /usr/bin/env on the SSH host");
        let mut runner = Command::new(tool("systemd-run")?);
        runner
            .env_clear()
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .args([
                "--user",
                "--pipe",
                "--quiet",
                "--collect",
                "--no-ask-password",
                "--service-type=exec",
                "--description=Bkpr host daemon",
                "--unit",
            ])
            .arg(&self.unit)
            .arg("--")
            .arg(env)
            .arg("-i");
        // Do not import SSH, graphical login, or other session context from either
        // the connection or the user manager into the long-lived daemon.
        for (name, value) in std::env::vars_os() {
            let Some(name) = name.to_str() else { continue };
            if matches!(
                name,
                "HOME"
                    | "SHELL"
                    | "PATH"
                    | "USER"
                    | "LOGNAME"
                    | "LANG"
                    | "LANGUAGE"
                    | "TERMINFO"
                    | "TERMINFO_DIRS"
                    | "BKPR_TERMINFO_DIR"
                    | "XDG_CONFIG_HOME"
                    | "XDG_DATA_HOME"
                    | "XDG_CACHE_HOME"
                    | "XDG_STATE_HOME"
                    | "XDG_DATA_DIRS"
                    | "XDG_CONFIG_DIRS"
            ) || name.starts_with("LC_")
            {
                let mut assignment = std::ffi::OsString::from(name);
                assignment.push("=");
                assignment.push(value);
                literal_arg(&mut runner, &assignment)?;
            }
        }
        let mut runtime = std::ffi::OsString::from("XDG_RUNTIME_DIR=");
        runtime.push(&self.runtime);
        literal_arg(&mut runner, &runtime)?;
        for arg in std::iter::once(daemon.get_program()).chain(daemon.get_args()) {
            literal_arg(&mut runner, arg)?;
        }
        Ok(runner)
    }

    pub(super) fn verify_pid(&self, pid: u32) -> Result<()> {
        let cgroups = fs::read_to_string(format!("/proc/{pid}/cgroup"))
            .context("checking the ready remote bkprd's systemd cgroup")?;
        ensure!(
            self.owns_cgroup(&cgroups),
            "ready bkprd (PID {pid}) is not in the expected systemd user service {}; refusing to open a session that may die at SSH logout",
            self.unit
        );
        Ok(())
    }

    fn owns_cgroup(&self, cgroups: &str) -> bool {
        let manager = format!(
            "/user.slice/user-{}.slice/user@{}.service/",
            self.uid, self.uid
        );
        systemd_cgroup(cgroups).is_some_and(|path| {
            path.starts_with(&manager) && path.rsplit('/').next() == Some(self.unit.as_str())
        })
    }
}

fn literal_arg(command: &mut Command, arg: &OsStr) -> Result<()> {
    let arg = arg
        .to_str()
        .context("systemd requires UTF-8 executable, paths and environment on the SSH host")?;
    if arg.contains('$') {
        command.arg(arg.replace('$', "$$"));
    } else {
        command.arg(arg);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logind_scope_or_runtime_requires_a_service() {
        let private = Path::new("/tmp/private");
        let standard = Path::new("/run/user/1000");
        let session = "0::/user.slice/user-1000.slice/session-34.scope";
        let sshd = "0::/system.slice/sshd.service";
        assert!(needs_service(session, private, false));
        assert!(needs_service(sshd, standard, true));
        assert!(!needs_service(sshd, standard, false));
        assert!(!needs_service(sshd, private, true));
    }

    #[test]
    fn lingering_and_the_matching_runtime_are_both_required() {
        let runtime = Path::new("/run/user/1000");
        assert!(validate_runtime("Linger=yes\nRuntimePath=/run/user/1000\n", runtime).is_ok());
        assert!(validate_runtime("Linger=no\nRuntimePath=/run/user/1000\n", runtime).is_err());
        assert!(validate_runtime("Linger=yes\nRuntimePath=/run/user/1001\n", runtime).is_err());
        assert!(validate_runtime("Linger=yes\n", runtime).is_err());
    }

    #[test]
    fn ready_daemon_must_be_in_the_exact_user_service() {
        let launch = Launch {
            uid: 1000,
            runtime: "/run/user/1000".into(),
            unit: "bkpr-host-key.service".into(),
        };
        assert!(launch.owns_cgroup(
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/bkpr-host-key.service"
        ));
        assert!(
            !launch.owns_cgroup(
                "0::/user.slice/user-1000.slice/session-3.scope/bkpr-host-key.service"
            )
        );
        assert!(!launch.owns_cgroup(
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/bkpr-host-other.service"
        ));
    }
}
