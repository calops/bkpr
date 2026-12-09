use bkpr_protocol::display::MANAGED_DISPLAY_MAX_AXIS;
use serde::{Deserialize, Serialize};
use std::{path::PathBuf, time::Duration};

mod launch;
pub(crate) use launch::ManagedX11;
mod supervisor;
mod viewport;

const START_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) fn validate_geometry(width: u16, height: u16) -> anyhow::Result<()> {
    anyhow::ensure!(
        (1..=MANAGED_DISPLAY_MAX_AXIS).contains(&width)
            && (1..=MANAGED_DISPLAY_MAX_AXIS).contains(&height),
        "managed display geometry must be 1..4096 pixels per axis"
    );
    Ok(())
}

#[derive(Serialize, Deserialize)]
enum Startup {
    Ready { socket: PathBuf, password: String },
    Failed(String),
}

/// Supervise one private Xvnc display from the daemon's dedicated subprocess.
///
/// This is the Linux daemon executable's internal entry point. Its standard
/// streams share the parent's private lifetime and resize channel. It must not
/// be run inside the long-lived daemon or a shared test host.
#[doc(hidden)]
pub fn run_managed_x11_supervisor(
    cwd: PathBuf,
    geometry: String,
    argv: Vec<std::ffi::OsString>,
) -> anyhow::Result<()> {
    supervisor::run(cwd, geometry, argv)
}
