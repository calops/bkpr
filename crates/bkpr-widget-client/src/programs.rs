//! Whether widgets can run on this computer, and with which programs.

use crate::{
    process::{Launcher, Program, trusted},
    worker::Script,
};
use anyhow::Result;
use std::{
    ffi::OsStr,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    sync::Arc,
};

/// The program that runs scripts, and the variable that names another one. It is installed
/// next to the client. Without it, widgets can't run.
const HOST: (&str, &str) = ("bkpr-widget-host", "BKPR_WIDGET_HOST");
/// The same for the program that draws on the GPU. Without it, the CPU draws everything.
const GPU: (&str, &str) = ("bkpr-widget-gpu", "BKPR_WIDGET_GPU");

/// Where scripts run.
enum Host {
    /// In this program.
    File(PathBuf),
    /// Wherever this puts them.
    Launcher(Arc<dyn Launcher>),
}

impl std::fmt::Debug for Host {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::File(path) => path.fmt(f),
            Self::Launcher(_) => f.write_str("Launcher"),
        }
    }
}

impl PartialEq for Host {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::File(own), Self::File(other)) => own == other,
            (Self::Launcher(own), Self::Launcher(other)) => Arc::ptr_eq(own, other),
            _ => false,
        }
    }
}

impl Eq for Host {}

/// The widget programs that can run on this computer. Each start checks them again.
#[derive(Debug, PartialEq, Eq)]
pub struct Programs {
    host: Host,
    /// Draws on the GPU, if one is set up.
    gpu: Option<PathBuf>,
    /// Private directory for the cache of the GPU's driver.
    gpu_cache: Option<PathBuf>,
}

impl Programs {
    /// Use these programs. Nothing is checked before `script`.
    pub fn new(host: PathBuf, gpu: Option<PathBuf>, gpu_cache: Option<PathBuf>) -> Self {
        Self {
            host: Host::File(host),
            gpu,
            gpu_cache,
        }
    }

    /// Run scripts through `launcher`, drawn on the CPU only.
    pub fn launched(launcher: Arc<dyn Launcher>) -> Self {
        Self {
            host: Host::Launcher(launcher),
            gpu: None,
            gpu_cache: None,
        }
    }

    fn host(&self) -> Result<Program> {
        match &self.host {
            Host::File(path) => trusted(path),
            Host::Launcher(launcher) => Ok(Program::launched(launcher.clone())),
        }
    }

    /// Check the host again, for a client that reads the script before it calls `script`. It
    /// opens files, so keep it off the interface's thread.
    ///
    /// # Errors
    ///
    /// When `trusted` refuses the host.
    pub fn check(&self) -> Result<()> {
        self.host().map(drop)
    }

    /// The script that `source` reads, and the checked programs for it. `source` isn't called
    /// for a host that can't run it. It blocks, so keep it off the interface's thread.
    ///
    /// # Errors
    ///
    /// When `trusted` refuses the host, or `source` fails.
    pub fn script(&self, source: impl FnOnce() -> Result<String>) -> Result<Script> {
        let host = self.host()?;
        Ok(Script {
            source: source()?,
            host,
            // Optional: without it, the CPU draws.
            gpu: self.gpu.as_deref().and_then(|path| self.gpu(path).ok()),
        })
    }

    fn gpu(&self, path: &Path) -> Result<Program> {
        let mut program = trusted(path)?;
        if let Some(cache) = &self.gpu_cache {
            let made = std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(cache);
            // It only starts slower without one.
            if made.is_ok() {
                program.arg(cache);
            }
        }
        Ok(program)
    }
}

/// What a client knows about its widget programs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Support {
    /// Nobody has looked yet.
    #[default]
    Unknown,
    /// The user turned widgets off.
    Off,
    /// Something needed is missing.
    Missing,
    /// Widgets can run with these.
    Ready(Arc<Programs>),
}

/// Look for a host program that `trusted` accepts and a kernel with the filter it locks
/// itself into. Widgets are on by default: `BKPR_WIDGETS` turns them off unless it is `1`. The
/// GPU program keeps its driver's cache in `gpu_cache`. It opens files, so keep it off the
/// interface's thread.
pub fn probe(gpu_cache: Option<PathBuf>) -> Support {
    support(
        cfg!(target_os = "linux"),
        std::env::var_os("BKPR_WIDGETS").as_deref(),
        || {
            let find = |name| program(name).filter(|path| trusted(path).is_ok());
            let host = find(HOST).filter(|_| kernel_filters())?;
            Some(Programs::new(host, find(GPU), gpu_cache))
        },
    )
}

/// `find` is only called where widgets may run, on a system with a `sandbox` for the programs.
fn support(
    sandbox: bool,
    setting: Option<&OsStr>,
    find: impl FnOnce() -> Option<Programs>,
) -> Support {
    if !sandbox {
        return Support::Missing;
    }
    if setting.is_some_and(|setting| setting != "1") {
        return Support::Off;
    }
    find().map_or(Support::Missing, |programs| {
        Support::Ready(Arc::new(programs))
    })
}

/// Find a program next to this one, or where its variable says.
fn program((name, variable): (&str, &str)) -> Option<PathBuf> {
    let path = match std::env::var_os(variable) {
        Some(path) => path.into(),
        None => std::env::current_exe()
            .ok()?
            .canonicalize()
            .ok()?
            .with_file_name(name),
    };
    path.is_file().then_some(path)
}

#[expect(unsafe_code, reason = "no crate asks the kernel this")]
#[cfg(target_os = "linux")]
fn kernel_filters() -> bool {
    let kill = libc::SECCOMP_RET_KILL_PROCESS;
    // SAFETY: the first call only reads `kill`, and the second closes an empty range.
    unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_GET_ACTION_AVAIL,
            0,
            &raw const kill,
        ) == 0
            && libc::syscall(libc::SYS_close_range, u32::MAX, u32::MAX, 0) == 0
    }
}

#[cfg(not(target_os = "linux"))]
fn kernel_filters() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt;

    #[test]
    fn widgets_are_on_unless_a_setting_or_the_system_forbids_them() {
        let programs = || Programs::new("/host".into(), None, None);
        for (setting, on) in [
            (None, true),
            (Some(b"1".as_slice()), true),
            (Some(b"0".as_slice()), false),
            (Some(b"".as_slice()), false),
            (Some(b"true".as_slice()), false),
            (Some(b"01".as_slice()), false),
            (Some(b"1 ".as_slice()), false),
            (Some(b"1\xff".as_slice()), false),
        ] {
            let setting = setting.map(OsStr::from_bytes);
            let unasked = || panic!("nothing may look for programs");
            assert_eq!(support(false, setting, unasked), Support::Missing);
            if on {
                let ready = Support::Ready(Arc::new(programs()));
                assert_eq!(support(true, setting, || Some(programs())), ready);
                assert_eq!(support(true, setting, || None), Support::Missing);
            } else {
                assert_eq!(support(true, setting, unasked), Support::Off, "{setting:?}");
            }
        }
    }

    #[test]
    fn a_script_is_only_read_for_a_host_that_can_run_it() {
        let programs = Programs::new("/nonexistent/host".into(), None, None);
        assert!(programs.check().is_err());
        let read = std::cell::Cell::new(false);
        let script = programs.script(|| {
            read.set(true);
            Ok(String::new())
        });
        assert!(script.is_err());
        assert!(!read.get());
    }
}
