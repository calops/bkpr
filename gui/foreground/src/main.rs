use anyhow::{Context, Result};
use bkpr_foreground_runtime::{
    EndpointRequest, ForegroundRuntime, HostProfile, PaneBrowser, PaneRequest, SavedHost,
    UserIdentity,
};
use bkpr_mobile_preview::ForegroundPane;
use clap::Parser;
use slint::ComponentHandle as _;
use slint::winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent};
use std::{cell::RefCell, path::PathBuf, rc::Rc, sync::Arc};

#[derive(Parser)]
#[command(about = "Browse live panes over pinned SSH without taking over their size")]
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
}

fn endpoint(profile: HostProfile, identity: PathBuf) -> EndpointRequest {
    let (config, pin) = profile.endpoint();
    EndpointRequest {
        config,
        pin,
        identity: UserIdentity::ed25519_file(identity),
    }
}

fn main() -> Result<()> {
    let mut args = Args::parse();
    let window = ForegroundPane::new()?;
    let Some((session, pane)) = args.session.take().zip(args.pane.take()) else {
        let chooser = PaneBrowser::bind(&window)?;
        let focused = Rc::downgrade(&chooser);
        window.window().on_winit_window_event(move |_, event| {
            if let WindowEvent::Focused(foreground) = event
                && let Some(chooser) = focused.upgrade()
            {
                chooser.set_terminal_foreground(*foreground);
            }
            EventResult::Propagate
        });
        let remote_browser = Rc::downgrade(&chooser);
        let store = SavedHost::bind(&window, args.profile, move |id| {
            if let Some(chooser) = remote_browser.upgrade() {
                chooser.invalidate_remote(id);
            }
        });
        window.set_manual_connection(true);
        window.set_message("Browse this host’s existing sessions and panes.".into());
        let private_key = args.private_key;
        let weak = Rc::downgrade(&chooser);
        let view = window.as_weak();
        window.on_toggle_connection(move |id, connected| {
            if let Some((chooser, view)) = weak.upgrade().zip(view.upgrade()) {
                if !connected {
                    chooser.disconnect_remote(&id);
                } else {
                    let store = store.clone();
                    let selection = SavedHost::selection(&view, &id);
                    let identity = UserIdentity::ed25519_file(private_key.clone());
                    chooser.connect(id.to_string(), move || {
                        let (config, pin) = store.endpoint(selection?)?;
                        Ok(EndpointRequest {
                            config,
                            pin,
                            identity,
                        })
                    });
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
                endpoint: Arc::new(endpoint(
                    HostProfile::load(&args.profile)?.context("No saved host profile")?,
                    args.private_key,
                )),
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
