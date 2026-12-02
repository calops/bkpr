use anyhow::{Context, Result};
use bkpr_foreground_runtime::{
    EndpointRequest, ForegroundRuntime, HostPin, PaneBrowser, PaneRequest, UserIdentity,
};
use bkpr_mobile_preview::ForegroundPane;
use clap::Parser;
use slint::ComponentHandle as _;
use std::{cell::RefCell, path::PathBuf, rc::Rc, sync::Arc};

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
    #[arg(long, requires = "pane")]
    session: Option<String>,
    /// Exact pane ID in this session.
    #[arg(long, requires = "session")]
    pane: Option<String>,
}

fn endpoint(args: &Args) -> Result<EndpointRequest> {
    let config = serde_json::from_slice(
        &std::fs::read(&args.config).context("reading foreground transport config")?,
    )
    .context("decoding foreground transport config")?;
    Ok(EndpointRequest {
        config,
        pin: HostPin::read(&args.pin)?,
        identity: UserIdentity::Ed25519File(args.private_key.clone()),
    })
}

fn main() -> Result<()> {
    let mut args = Args::parse();
    let window = ForegroundPane::new()?;
    let Some((session, pane)) = args.session.take().zip(args.pane.take()) else {
        let chooser = PaneBrowser::bind(&window)?;
        window.set_manual_connection(true);
        window.set_message("Browse this host’s existing sessions and panes.".into());
        let args = Arc::new(args);
        let weak = Rc::downgrade(&chooser);
        let view = window.as_weak();
        window.on_toggle_connection(move || {
            if let Some((chooser, view)) = weak.upgrade().zip(view.upgrade()) {
                if view.get_active() {
                    chooser.disconnect();
                } else {
                    let args = args.clone();
                    chooser.connect(move || endpoint(&args));
                }
            }
        });
        let shown = window.run();
        let stopped = Rc::into_inner(chooser)
            .context("foreground chooser still in use")?
            .shutdown();
        shown?;
        return stopped;
    };
    let mut foreground = ForegroundRuntime::new(&window)?;
    let outcome = Rc::new(RefCell::new(None));
    foreground.attach(
        move || {
            Ok(PaneRequest {
                endpoint: Arc::new(endpoint(&args)?),
                session: session.into(),
                pane,
            })
        },
        {
            let outcome = outcome.clone();
            move |result| {
                outcome.replace(Some(result));
                let _ = slint::quit_event_loop();
            }
        },
    )?;
    let shown = window.run();
    let stopped = foreground.shutdown();
    shown?;
    outcome.take().unwrap_or(stopped)
}
