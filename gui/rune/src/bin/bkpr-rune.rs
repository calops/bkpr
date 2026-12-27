//! Desktop host for the Bkpr mobile client: the offline demo or a live connection.
//!
//! Rune's own flags (`--snap`, `--scene`, `--size`, ...) are handled by Rune; the remaining
//! arguments are parsed here.

use anyhow::{Context, Result};
use bkpr_foreground_transport::{Config, HostProfile};
use bkpr_mobile_rune::hosts::HostEntry;
use bkpr_mobile_rune::identity::{FileIdentity, Identities, NoIdentity};
use bkpr_mobile_rune::{app, drive, worker::Services};
use clap::Parser;
use std::os::unix::fs::DirBuilderExt as _;
use std::{path::PathBuf, sync::Arc};

#[derive(Parser)]
#[command(about = "Bkpr mobile client")]
struct Args {
    /// JSON with address (DNS name or IP, optional port), username, and optional remote_bkpr_bin.
    /// Listed as a fixed, unsaved host.
    #[arg(long, requires_all = ["pin", "identity"])]
    config: Option<PathBuf>,
    /// Exact server host key in OpenSSH .pub format, provisioned out of band.
    #[arg(long, visible_alias = "host-key", requires = "config")]
    pin: Option<PathBuf>,
    /// Unencrypted Ed25519 OpenSSH private key used as this device's identity.
    #[arg(long)]
    identity: Option<PathBuf>,
    /// Private HostProfiles file for hosts added in the app.
    #[arg(long)]
    hosts: Option<PathBuf>,
    /// Measure glass frame costs on the offline demo headlessly and write JSON here.
    #[arg(long, value_name = "FILE", conflicts_with_all = ["config", "identity", "hosts"])]
    perf: Option<PathBuf>,
    /// Private directory for staged uploads and downloads; a per-process temporary directory
    /// when omitted.
    #[arg(long)]
    cache: Option<PathBuf>,
    /// Run the scripted end-to-end tour headlessly, writing captures and receipt.json here.
    #[arg(long, requires = "identity", value_name = "DIR")]
    drive: Option<PathBuf>,
    /// With --drive: add this host through the Add host form (probe, trust, save) first.
    #[arg(long, requires_all = ["drive", "hosts", "setup_username"])]
    setup_address: Option<String>,
    /// With --setup-address: SSH user typed into the form.
    #[arg(long, requires = "setup_address")]
    setup_username: Option<String>,
    /// With --setup-address: remote bkpr executable typed into the form.
    #[arg(long, requires = "setup_address", default_value = "")]
    setup_binary: String,
    /// With --drive: exact session name to open.
    #[arg(long, requires = "drive", default_value = "foreground-smoke")]
    session: String,
    /// With --drive: text the first pane shows once attached.
    #[arg(long, requires = "drive", default_value = "")]
    expect_text: String,
    /// With --drive: line submitted to the pane after the input grant.
    #[arg(long, requires = "drive", default_value = "hello from rune")]
    input_line: String,
    /// With --drive: text the pane shows after receiving the line.
    #[arg(long, requires = "drive", default_value = "hello from rune")]
    expect_echo: String,
    /// With --drive: body posted to the first postable channel.
    #[arg(
        long,
        requires = "drive",
        default_value = "Posted by the Bkpr mobile client"
    )]
    post: String,
    /// With --drive: follow the session through a restart, a stop and a changed SSH host key
    /// instead. Asks for each in a line on stdout and awaits "done" on stdin.
    #[arg(long, requires = "drive")]
    lifecycle: bool,
    /// With --drive: open the quota details of the session's only account, and follow a changed
    /// report and the end of its agent, instead. Asks for both as --lifecycle does.
    #[arg(long, requires = "drive", conflicts_with = "lifecycle")]
    usage: bool,
    /// With --drive: run, hide and end the widget of the session's only post, instead. --post is
    /// the text that pushes it out of view. Asks for a look at each step as --lifecycle does.
    #[arg(long, requires = "drive", conflicts_with_all = ["lifecycle", "usage"])]
    widgets: bool,
    /// With --drive: only run that widget and capture it, instead.
    #[arg(long, requires = "drive", conflicts_with_all = ["lifecycle", "usage", "widgets"])]
    widget_still: bool,
    /// With --drive: width of the screen in points.
    #[arg(long, requires = "drive", default_value_t = app::PHONE.0)]
    drive_width: f32,
    /// With --drive: pixels per point.
    #[arg(long, requires = "drive", default_value_t = 2.0)]
    drive_scale: f32,
    /// Glass appearance preference file (created on first change); not stored without it.
    #[arg(long)]
    appearance: Option<PathBuf>,
}

fn fixed_host(config: PathBuf, pin: PathBuf) -> Result<HostEntry> {
    let config: Config =
        serde_json::from_slice(&std::fs::read(&config).context("reading endpoint config")?)
            .context("decoding endpoint config")?;
    let pin = std::fs::read_to_string(&pin).context("reading host key pin")?;
    let profile = HostProfile::new(
        &config.address.to_string(),
        &config.username,
        &config.remote_bkpr_bin,
        &pin,
    )?;
    Ok(HostEntry::fixed(profile))
}

fn main() -> Result<()> {
    let args = Args::try_parse_from(
        std::iter::once("bkpr-rune".to_owned()).chain(rune::extra_args().iter().cloned()),
    )
    .unwrap_or_else(|error| error.exit());
    if let Some(path) = args.perf {
        let report = bkpr_mobile_rune::perf::measure()?;
        std::fs::write(&path, serde_json::to_vec_pretty(&report)?)?;
        println!("{}", path.display());
        return Ok(());
    }
    if args.config.is_none() && args.identity.is_none() && args.hosts.is_none() {
        app::demo_app().run();
        return Ok(());
    }
    let fixed = match (args.config, args.pin) {
        (Some(config), Some(pin)) => vec![fixed_host(config, pin)?],
        _ => Vec::new(),
    };
    let identities: Arc<dyn Identities> = match args.identity {
        Some(path) => Arc::new(FileIdentity(path)),
        None => Arc::new(NoIdentity),
    };
    let cache = match args.cache {
        Some(cache) => cache,
        None => std::env::temp_dir().join(format!("bkpr-rune-{}", std::process::id())),
    };
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&cache)
        .with_context(|| format!("creating {}", cache.display()))?;
    let (store, appearance) = (args.hosts, args.appearance);
    let app = app::live_app(|_| {
        Ok(Services {
            store,
            fixed,
            appearance,
            ..Services::new(identities, cache)
        })
    })?;
    let Some(out) = args.drive else {
        app.run();
        return Ok(());
    };
    let script = drive::Script {
        out: out.clone(),
        setup: args.setup_address.map(|address| drive::Setup {
            address,
            username: args.setup_username.unwrap_or_default(),
            binary: args.setup_binary,
        }),
        session: args.session,
        expect_text: args.expect_text,
        input_line: args.input_line,
        expect_echo: args.expect_echo,
        post: args.post,
        lifecycle: args.lifecycle,
        usage: args.usage,
        widgets: args.widgets,
        still: args.widget_still,
        screen: ((args.drive_width, app::PHONE.1), args.drive_scale),
    };
    let receipt = drive::drive(app, script)?;
    std::fs::write(
        out.join("receipt.json"),
        serde_json::to_vec_pretty(&receipt)?,
    )?;
    println!("{}", out.join("receipt.json").display());
    Ok(())
}
