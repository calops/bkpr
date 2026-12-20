use anyhow::{Context, Result};
use bkpr_foreground_runtime::{
    EndpointRequest, ForegroundRuntime, HostProfile, PaneBrowser, PaneRequest, SavedHost,
    UserIdentity, bind_appearance,
};
use bkpr_mobile_preview::ForegroundPane;
use clap::Parser;
use slint::ComponentHandle as _;
use slint::winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent};
use std::{cell::RefCell, path::PathBuf, rc::Rc, sync::Arc};

#[derive(Parser)]
#[command(about = "Browse existing panes over pinned SSH")]
struct Args {
    /// SSH host profile in an existing private directory. The chooser can create it.
    #[arg(long)]
    profile: PathBuf,
    /// Explicit unencrypted Ed25519 SSH private key for this lab connection.
    #[arg(long)]
    private_key: PathBuf,
    /// Exact existing session name. Never creates a session.
    #[arg(long, requires = "pane")]
    session: Option<String>,
    /// Exact pane ID in this session.
    #[arg(long, requires = "session")]
    pane: Option<String>,
    /// Glass appearance preference in an existing private directory; without it, Settings
    /// changes last only for this window.
    #[arg(long)]
    appearance: Option<PathBuf>,
}

fn endpoint(profile: HostProfile, identity: PathBuf) -> Result<EndpointRequest> {
    let (config, pin) = profile.endpoint()?;
    Ok(EndpointRequest {
        config,
        pin,
        identity: UserIdentity::ed25519_file(identity),
    })
}

fn main() -> Result<()> {
    let mut args = Args::parse();
    let window = ForegroundPane::new()?;
    if let Some(path) = args.appearance.take() {
        bind_appearance(&window, path)?;
    }
    let Some((session, pane)) = args.session.take().zip(args.pane.take()) else {
        window.set_can_connect(false);
        let chooser =
            PaneBrowser::bind(&window, bkpr_foreground_runtime::UsageThresholds::default())?;
        let focused = Rc::downgrade(&chooser);
        let availability = window.as_weak();
        window.window().on_winit_window_event(move |_, event| {
            if let WindowEvent::Focused(foreground) = event
                && let Some(chooser) = focused.upgrade()
            {
                if let Some(view) = availability.upgrade() {
                    view.set_can_connect(*foreground);
                }
                if *foreground {
                    chooser.resume_focus();
                } else {
                    chooser.pause_focus();
                }
                chooser.set_terminal_foreground(*foreground);
            }
            EventResult::Propagate
        });
        let remote_browser = Rc::downgrade(&chooser);
        let changed = Rc::downgrade(&chooser);
        let store = SavedHost::bind(
            &window,
            args.profile,
            move |id| {
                if let Some(chooser) = remote_browser.upgrade() {
                    chooser.invalidate_remote(id);
                }
            },
            move |profiles| {
                if let Some(chooser) = changed.upgrade() {
                    chooser.replace_saved(profiles);
                }
            },
        )?;
        window.set_manual_connection(true);
        window.set_message("Browse this host’s existing sessions and panes.".into());
        let private_key = args.private_key;
        let identity_path = private_key.clone();
        let endpoint = store.endpoint_loader();
        chooser.configure(store, move |profile, fingerprint| {
            let (config, pin) = endpoint(profile)?;
            Ok(EndpointRequest {
                config,
                pin,
                identity: UserIdentity::ed25519_file_pinned(
                    identity_path.clone(),
                    fingerprint.to_owned(),
                ),
            })
        });
        let view = window.as_weak();
        std::thread::Builder::new()
            .name("bkpr-public-identity".into())
            .spawn(move || {
                let fingerprint = UserIdentity::file_fingerprint(&private_key);
                let _ = view.upgrade_in_event_loop(move |view| match fingerprint {
                    Ok(fingerprint) => view.set_key_fingerprint(fingerprint.into()),
                    Err(error) => {
                        view.set_message(slint::format!("SSH identity unavailable: {error:#}"))
                    }
                });
            })?;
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
                endpoint: Arc::new(endpoint(
                    HostProfile::load(&args.profile)?.context("No saved host profile")?,
                    args.private_key,
                )?),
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
