use serde::{Deserialize, Serialize};
use std::{path::PathBuf, time::Duration};

mod launch;
pub(crate) use launch::ManagedX11;
mod supervisor;

const START_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Serialize, Deserialize)]
enum Startup {
    Ready { socket: PathBuf, password: String },
    Failed(String),
}

/// Supervise one private Xvnc display from the daemon's dedicated subprocess.
///
/// This is the Linux daemon executable's internal entry point. Standard input
/// is its parent lifetime channel and standard output carries a private startup
/// reply. It must not be run inside the long-lived daemon or a shared test host.
#[doc(hidden)]
pub fn run_managed_x11_supervisor(
    cwd: PathBuf,
    geometry: String,
    argv: Vec<std::ffi::OsString>,
) -> anyhow::Result<()> {
    supervisor::run(cwd, geometry, argv)
}
