use anyhow::{Context, Result};
use bkpr_foreground_transport::{Config, UserIdentity, inspect_existing};
use clap::Parser;
use std::{io::Write, path::PathBuf, time::Duration};

#[derive(Parser)]
#[command(about = "Inspect an existing Bkpr session over pinned embedded SSH")]
struct Args {
    /// JSON with address (IP:port), username, and absolute remote_bkpr_bin.
    #[arg(long)]
    config: PathBuf,
    /// Exact server host key in OpenSSH .pub format, provisioned out of band.
    #[arg(long)]
    pin: PathBuf,
    /// Unencrypted Ed25519 OpenSSH private key for this connection only.
    #[arg(long)]
    private_key: PathBuf,
    /// Exact name of the existing session; never created by this command.
    #[arg(long)]
    session: String,
    /// Also sample the visible canonical scene of this exact pane ID.
    #[arg(long)]
    pane: Option<String>,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args = Args::parse();
    let config: Config = serde_json::from_slice(
        &std::fs::read(&args.config).context("reading foreground transport config")?,
    )
    .context("decoding foreground transport config")?;
    let result = inspect_existing(
        &config,
        &args.pin,
        &UserIdentity::Ed25519File(args.private_key),
        args.session,
        args.pane,
        Duration::from_secs(30),
    )
    .await?;
    let mut stdout = std::io::stdout().lock();
    serde_json::to_writer(&mut stdout, &result)?;
    writeln!(stdout)?;
    Ok(())
}
