//! Daemon startup, service wiring and owned shutdown over `bkpr-core`.

use anyhow::{Context, Result, ensure};
use bkpr_core::{
    daemon::{HostConfig, HostDaemon},
    diagnostics,
};
use bkpr_protocol::{PaneSpawnSpec, Size, SpawnDefaults};
use clap::Parser;
use std::path::PathBuf;

/// Own panes independently of connected clients. Only metadata/layout is persisted.
#[derive(Debug, Parser)]
#[command(name = "bkprd", version)]
struct Cli {
    /// Optional initial session; argv alone selects the default session.
    #[arg(short = 's', long)]
    session: Option<String>,
    /// Private host control socket. A live listener is never replaced.
    #[arg(long)]
    socket: Option<PathBuf>,
    /// Private host metadata root; named sessions retain independent roots.
    #[arg(long)]
    state_root: Option<PathBuf>,
    /// Matching Bkpr utility executable for managed harness launches.
    #[arg(long)]
    bkpr: Option<PathBuf>,
    /// An explicit fixture home scrubs inherited credentials/environment.
    /// Omit for the real user's normal environment and profiles.
    #[arg(long)]
    home: Option<PathBuf>,
    /// Initial pane working directory (defaults to invocation cwd).
    #[arg(long)]
    cwd: Option<PathBuf>,
    #[cfg(target_os = "linux")]
    #[arg(long, hide = true, requires_all = ["cwd", "argv"])]
    managed_x11_geometry: Option<String>,
    /// Initial terminal width in character cells.
    #[arg(long, default_value_t = 100)]
    cols: u16,
    /// Initial terminal height in character cells.
    #[arg(long, default_value_t = 30)]
    rows: u16,
    /// Initial character-cell width in pixels.
    #[arg(long, default_value_t = 8)]
    cell_width: u32,
    /// Initial character-cell height in pixels.
    #[arg(long, default_value_t = 16)]
    cell_height: u32,
    /// Restore saved owned panes/layout using this current shell command.
    /// Without argv, startup executes nothing; daemon SHELL only configures future panes.
    #[arg(last = true)]
    argv: Vec<std::ffi::OsString>,
    /// Retain the pending restart intent; set only by `bkpr daemon restart`.
    #[arg(long, hide = true)]
    restart: bool,
}
fn main() {
    if let Err(error) = run(Cli::parse()) {
        eprintln!("bkprd: {error:#}");
        std::process::exit(1);
    }
}
fn run(cli: Cli) -> Result<()> {
    #[cfg(target_os = "linux")]
    if let Some(geometry) = cli.managed_x11_geometry {
        return bkpr_core::run_managed_x11_supervisor(
            cli.cwd
                .context("missing managed display working directory")?,
            geometry,
            cli.argv,
        );
    }

    let socket = cli
        .socket
        .map(Ok)
        .unwrap_or_else(HostConfig::default_socket)?;
    let state_root = cli
        .state_root
        .map(Ok)
        .unwrap_or_else(HostConfig::default_state_root)?;
    ensure!(socket.is_absolute(), "socket must be absolute");
    let selected = cli
        .session
        .or_else(|| (!cli.argv.is_empty()).then(|| bkpr_protocol::DEFAULT_SESSION_NAME.into()));
    let initial_requested = !cli.argv.is_empty();
    let startup = if selected.is_some() {
        let defaults = (|| -> Result<SpawnDefaults> {
            let home = cli
                .home
                .clone()
                .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
                .context("HOME is unavailable; supply --home")?;
            let shell = std::env::var_os("SHELL")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from);
            let argv = if initial_requested {
                cli.argv
                    .into_iter()
                    .map(|arg| {
                        arg.into_string()
                            .map_err(|_| anyhow::anyhow!("default pane argv must be UTF-8"))
                    })
                    .collect::<Result<Vec<_>>>()?
            } else {
                vec![
                    shell
                        .as_ref()
                        .and_then(|path| path.to_str())
                        .context("SHELL is unavailable or not UTF-8 for future panes")?
                        .into(),
                ]
            };
            let defaults = SpawnDefaults {
                argv,
                cwd: match cli.cwd {
                    Some(cwd) => cwd,
                    None => std::env::current_dir()?,
                },
                home,
                isolated_environment: cli.home.is_some(),
                shell,
            };
            bkpr_core::registry::validate_spawn_defaults(&defaults)?;
            Ok(defaults)
        })();
        let defaults = if initial_requested {
            Some(defaults?)
        } else {
            defaults.ok()
        };
        let initial = initial_requested.then(|| {
            let defaults = defaults.as_ref().expect("explicit startup defaults");
            PaneSpawnSpec {
                argv: defaults.argv.clone(),
                cwd: defaults.cwd.clone(),
                home: defaults.home.clone(),
                isolated_environment: defaults.isolated_environment,
                title: None,
                size: Size {
                    cols: cli.cols,
                    rows: cli.rows,
                    cell_width: cli.cell_width,
                    cell_height: cli.cell_height,
                },
            }
        });
        Some((defaults, initial))
    } else {
        None
    };
    let executable = match cli.bkpr {
        Some(executable) => executable,
        None => std::env::current_exe()?.with_file_name("bkpr"),
    };
    let host = HostDaemon::bind(HostConfig {
        socket,
        state_root: state_root.clone(),
        bkpr: executable,
    })?;
    // Holding the host lease, an ordinary start supersedes any interrupted restart.
    if !cli.restart {
        let intent = state_root.join(bkpr_protocol::RESTART_INTENT_FILE);
        match std::fs::remove_file(&intent) {
            Ok(()) => {
                std::fs::File::open(&state_root)?.sync_all()?;
                eprintln!("bkprd: discarded interrupted restart intent");
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).context("discarding interrupted restart intent");
            }
        }
    }
    let diagnostic_guard = match diagnostics::install(&state_root, &host.info().daemon_id) {
        Ok(guard) => Some(guard),
        Err(error) => {
            eprintln!("bkprd: private diagnostics disabled: {error}");
            None
        }
    };
    diagnostics::record("daemon.start", None, "success");
    let result = match selected.zip(startup) {
        Some((name, (defaults, initial))) => host.serve_initial(name, defaults, initial),
        None => host.serve(),
    };
    diagnostics::record(
        "daemon.stop",
        None,
        if result.is_ok() { "success" } else { "failed" },
    );
    if let Some(guard) = diagnostic_guard {
        let report = guard.finish();
        if report.dropped != 0 || report.io_failures != 0 || report.pending != 0 || !report.stopped
        {
            eprintln!(
                "bkprd: best-effort diagnostics: written={} dropped={} io_failures={} pending={} stopped={}",
                report.written, report.dropped, report.io_failures, report.pending, report.stopped
            );
        }
    }
    result
}
