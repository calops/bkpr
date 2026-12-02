use anyhow::{Context, Result, anyhow};
use bkpr_foreground_transport::{Config, PaneScene, watch_existing};
use bkpr_mobile_preview::{ForegroundPane, PaneProjection, Recording};
use clap::Parser;
use slint::ComponentHandle as _;
use std::{cell::RefCell, path::PathBuf, rc::Rc};
use tokio::sync::{mpsc, watch};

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

fn receive(args: Args, stop: watch::Receiver<bool>, frames: mpsc::Sender<PaneScene>) -> Result<()> {
    let config: Config = serde_json::from_slice(
        &std::fs::read(args.config).context("reading foreground transport config")?,
    )
    .context("decoding foreground transport config")?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(watch_existing(
            &config,
            &args.pin,
            &args.private_key,
            args.session,
            args.pane,
            stop,
            frames,
        ))
}

fn main() -> Result<()> {
    let args = Args::parse();
    let window = ForegroundPane::new()?;
    let weak = window.as_weak();
    let (frames, mut inbox) = mpsc::channel::<PaneScene>(1);
    let (stop, closed) = watch::channel(false);
    let failure = Rc::new(RefCell::new(None));
    let failure_sink = failure.clone();
    let ui = slint::spawn_local(async move {
        let mut projection = PaneProjection::default();
        while let Some(frame) = inbox.recv().await {
            let Some(window) = weak.upgrade() else { break };
            if let Err(message) = projection.project(window.global::<Recording>(), frame.scene) {
                failure_sink.replace(Some(anyhow!(
                    "projecting scene {}: {message}",
                    frame.revision
                )));
                break;
            }
            let _ = frame.projected.send(());
        }
        let _ = slint::quit_event_loop();
    })?;
    let worker = std::thread::Builder::new()
        .name("foreground-ssh".into())
        .spawn(move || receive(args, closed, frames))?;
    let result = window.run();
    stop.send_replace(true);
    ui.abort();
    let transport = worker
        .join()
        .map_err(|_| anyhow!("foreground SSH thread panicked"))?;
    result?;
    if let Some(error) = failure.take() {
        return Err(error);
    }
    transport
}
