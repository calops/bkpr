use anyhow::{Context, Result};
use bkpr_foreground_transport::{
    Config, HostPin, SessionEntry, UserIdentity, inspect_existing, list_existing_panes,
    list_existing_sessions,
};
use clap::{ArgGroup, Parser};
use serde::Serialize;
use std::{io::Write, path::PathBuf, time::Duration};

#[derive(Parser)]
#[command(
    about = "Discover or inspect existing Bkpr sessions over pinned embedded SSH",
    group(ArgGroup::new("mode").required(true).args(["session", "list_sessions", "list_panes"])),
)]
struct Args {
    /// JSON with address (DNS name or IP, optional port), username, and optional remote_bkpr_bin.
    #[arg(long)]
    config: PathBuf,
    /// Exact server host key in OpenSSH .pub format, provisioned out of band.
    #[arg(long, visible_alias = "host-key")]
    pin: PathBuf,
    /// Unencrypted Ed25519 OpenSSH private key for this connection only.
    #[arg(long, visible_alias = "identity")]
    private_key: PathBuf,
    /// Exact name of the existing session; never created by this command.
    #[arg(long)]
    session: Option<String>,
    /// Also sample the visible canonical scene of this exact pane ID.
    #[arg(long, requires = "session", conflicts_with_all = ["list_sessions", "list_panes"])]
    pane: Option<String>,
    /// List existing named sessions without attaching or starting a daemon.
    #[arg(long)]
    list_sessions: bool,
    /// List running panes in one exact session and daemon incarnation.
    #[arg(long, value_name = "NAME", requires_all = ["expect_session_id", "expect_daemon_id"])]
    list_panes: Option<String>,
    /// Stable session ID from --list-sessions.
    #[arg(long, value_name = "ID", requires = "list_panes", conflicts_with_all = ["list_sessions", "session"])]
    expect_session_id: Option<String>,
    /// Live daemon ID from --list-sessions.
    #[arg(long, value_name = "ID", requires = "list_panes", conflicts_with_all = ["list_sessions", "session"])]
    expect_daemon_id: Option<String>,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args = Args::parse();
    let config: Config = serde_json::from_slice(
        &std::fs::read(&args.config).context("reading foreground transport config")?,
    )
    .context("decoding foreground transport config")?;
    let pin = HostPin::read(&args.pin)?;
    let identity = UserIdentity::ed25519_file(args.private_key);
    let deadline = Duration::from_secs(30);
    if args.list_sessions {
        let sessions = list_existing_sessions(&config, &pin, &identity, deadline).await?;
        print_json(&sessions)
    } else if let Some(name) = args.list_panes {
        let selected = SessionEntry {
            name,
            session_id: args
                .expect_session_id
                .context("missing expected session ID")?,
            running: true,
            daemon_id: Some(
                args.expect_daemon_id
                    .context("missing expected daemon ID")?,
            ),
        };
        let panes =
            list_existing_panes(&config, &pin, &identity, &selected, None, deadline).await?;
        print_json(&panes)
    } else {
        let inspection = inspect_existing(
            &config,
            &pin,
            &identity,
            args.session.context("missing session name")?,
            args.pane,
            deadline,
        )
        .await?;
        print_json(&inspection)
    }
}

fn print_json(result: &impl Serialize) -> Result<()> {
    let mut stdout = std::io::stdout().lock();
    serde_json::to_writer(&mut stdout, result)?;
    writeln!(stdout)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_mode(mode: &[&str]) -> clap::error::Result<Args> {
        Args::try_parse_from(
            [
                "transport",
                "--config",
                "config",
                "--host-key",
                "pin",
                "--identity",
                "key",
            ]
            .into_iter()
            .chain(mode.iter().copied()),
        )
    }

    #[test]
    fn discovery_modes_require_explicit_exclusive_selection() {
        assert!(parse_mode(&["--list-sessions"]).unwrap().list_sessions);
        assert!(
            parse_mode(&[
                "--list-panes",
                "selected",
                "--expect-session-id",
                "session",
                "--expect-daemon-id",
                "daemon",
            ])
            .is_ok()
        );
        for invalid in [
            &[][..],
            &["--list-panes", "name"],
            &["--list-sessions", "--session", "name"],
            &["--list-sessions", "--pane", "pane"],
            &["--list-sessions", "--expect-session-id", "session"],
        ] {
            assert!(
                parse_mode(invalid).is_err(),
                "accepted invalid selection: {invalid:?}"
            );
        }
        assert!(parse_mode(&["--session", "name", "--pane", "pane"]).is_ok());
    }
}
