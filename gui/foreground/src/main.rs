use anyhow::{Context, Result};
use bkpr_foreground_runtime::{ForegroundRuntime, PaneRequest, UserIdentity};
use bkpr_mobile_preview::ForegroundPane;
use clap::Parser;
use slint::ComponentHandle as _;
use std::{cell::RefCell, path::PathBuf, rc::Rc};

#[derive(Parser)]
#[command(about = "Observe one existing pane over pinned SSH without input or sizing rights")]
struct Args {
    /// JSON with address (IP:port), username, and absolute remote_bkpr_bin.
    #[arg(long)]
    config: PathBuf,
    /// Out-of-band Ed25519 SSH server public key in OpenSSH format.
    #[arg(long)]
    pin: PathBuf,
    /// Explicit unencrypted Ed25519 SSH private key for this lab connection.
    #[arg(long)]
    private_key: PathBuf,
    /// Exact existing session name. Never creates a session.
    #[arg(long)]
    session: String,
    /// Exact pane ID in this session.
    #[arg(long)]
    pane: String,
}

fn request(args: Args) -> Result<PaneRequest> {
    let config = serde_json::from_slice(
        &std::fs::read(args.config).context("reading foreground transport config")?,
    )
    .context("decoding foreground transport config")?;
    Ok(PaneRequest {
        config,
        pin: args.pin,
        identity: UserIdentity::Ed25519File(args.private_key),
        session: args.session,
        pane: args.pane,
    })
}

fn main() -> Result<()> {
    let args = Args::parse();
    let window = ForegroundPane::new()?;
    let mut foreground = ForegroundRuntime::new(&window)?;
    let outcome = Rc::new(RefCell::new(None));
    foreground.attach(move || request(args), {
        let outcome = outcome.clone();
        move |result| {
            outcome.replace(Some(result));
            let _ = slint::quit_event_loop();
        }
    })?;
    let shown = window.run();
    let stopped = foreground.shutdown();
    shown?;
    outcome.take().unwrap_or(stopped)
}
