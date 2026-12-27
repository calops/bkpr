//! Scripted headless run of the live app for end-to-end smoke tests.
//!
//! Drives the real views with pointer taps through Rune's offscreen stepper, following the
//! mobile flow (Manage sessions → connect → attach → Home → workspaces → pane →
//! chat), captures each screen as a PNG and returns a JSON receipt. The app talks to the
//! endpoint exactly as it does when windowed: this module only replaces the finger and display.

use crate::app::{AppState, PHONE};
use crate::model::{Conn, FaultKind, InputState, Load, Modal, Page, Summary, Visit};
use crate::ui::in_view;
use anyhow::{Context, Result, anyhow, bail, ensure};
use bkpr_foreground_transport::SessionEntry;
use rune::tooling::headless::{HeadlessStepper, HeadlessStepperConfig};
use rune::{App, TextEdit};
use rune_core::input_scope::time as input_time;
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

/// A host to add through the SSH host profile form before connecting.
pub struct Setup {
    /// Address typed into the form.
    pub address: String,
    /// SSH user typed into the form.
    pub username: String,
    /// Remote bkpr executable typed into the form.
    pub binary: String,
}

/// What the scripted run expects from the fixture.
pub struct Script {
    /// Directory for the screen captures.
    pub out: PathBuf,
    /// Add this host through the form (save, verify fingerprint, trust); otherwise use the
    /// fixed host.
    pub setup: Option<Setup>,
    /// Exact session name to attach and open.
    pub session: String,
    /// Text the selected pane shows once attached.
    pub expect_text: String,
    /// Line to submit to the pane after the input grant is confirmed.
    pub input_line: String,
    /// Text the pane shows after it received the line.
    pub expect_echo: String,
    /// Body to post in the first postable channel.
    pub post: String,
    /// Follow the attached session through a restart, a stop and a changed SSH host key instead of
    /// using its pane and chat. Each change is asked for in a line on standard output and awaited
    /// as a line on standard input.
    pub lifecycle: bool,
    /// Follow the quotas of the session's only account through a new report and the end of its
    /// agent instead, asking for each change in the same way.
    pub usage: bool,
}

const STEP_TIMEOUT: Duration = Duration::from_secs(40);
const SETTLE_FRAMES: usize = 60;
/// How long something that should not happen, or need not, is given to happen.
const QUIET: Duration = Duration::from_secs(3);

struct Driver {
    stepper: HeadlessStepper<AppState>,
    out: PathBuf,
    started: Instant,
    timings: serde_json::Map<String, Value>,
}

impl Driver {
    fn step(&mut self) -> Result<()> {
        self.stepper.step_frame().map_err(|error| anyhow!(error))?;
        // A headless app never hears `on_frame_drawn`.
        self.state().drew(self.stepper.runtime());
        Ok(())
    }

    fn state(&self) -> &AppState {
        self.stepper.state()
    }

    /// Step frames until `done` holds, failing early if `failed` reports a reason.
    fn wait(
        &mut self,
        label: &str,
        done: impl Fn(&AppState) -> bool,
        failed: impl Fn(&AppState) -> Option<String>,
    ) -> Result<()> {
        let start = Instant::now();
        loop {
            self.step()?;
            if done(self.state()) {
                self.timings
                    .insert(label.into(), json!(start.elapsed().as_millis() as u64));
                return Ok(());
            }
            if let Some(reason) = failed(self.state()) {
                bail!("{label}: {reason}");
            }
            if start.elapsed() > STEP_TIMEOUT {
                let state = self.state();
                bail!(
                    "{label}: timed out on page {:?} (toast {:?}, post {:?}, composer {:?})",
                    state.model.page,
                    state.model.toast().map(|(_, message)| message),
                    state
                        .model
                        .chat
                        .as_ref()
                        .and_then(|chat| chat.post_status()),
                    state.composer.text,
                );
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn tap(&mut self, key: &str) -> Result<()> {
        let runtime = self.stepper.runtime_mut();
        let (x, y) = runtime
            .find(key)
            .with_context(|| format!("{key} is not presented"))?;
        {
            let _input = input_time::scope(Some(Instant::now()));
            runtime.pointer_down(x, y);
        }
        runtime.pointer_up(x, y);
        self.step()
    }

    /// Keep the app running for `time`, or until `done` holds. Returns whether it did.
    fn run_for(&mut self, time: Duration, done: impl Fn(&AppState) -> bool) -> Result<bool> {
        let start = Instant::now();
        while start.elapsed() < time {
            self.step()?;
            if done(self.state()) {
                return Ok(true);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(false)
    }

    /// Leave the foreground as Android does when the app is closed: every watch detaches.
    /// The worker owns no completion signal for detach, so give it a bounded grace period
    /// before the process exits and drops its sockets.
    fn leave(&mut self) -> Result<()> {
        self.stepper
            .update(|state, _| state.act(|model| model.set_foreground(false)));
        self.run_for(Duration::from_secs(2), |_| false)?;
        Ok(())
    }

    /// Capture the screen after its navigation transition has settled (one virtual second).
    fn snap(&mut self, name: &str) -> Result<()> {
        for _ in 0..SETTLE_FRAMES {
            self.step()?;
        }
        let (frame, _) = self
            .stepper
            .step_and_read_rgba()
            .map_err(|error| anyhow!(error))?;
        let path = self.out.join(format!("{name}.png"));
        rune::render::write_png(&path, frame.width, frame.height, &frame.bytes)
            .with_context(|| format!("writing {}", path.display()))?;
        Ok(())
    }
}

/// The displayed text of a post, one line per block.
fn post_text(row: &crate::chat::Row) -> String {
    let blocks: Vec<&str> = row
        .body
        .iter()
        .map(|block| block.text.text.as_str())
        .collect();
    blocks.join("\n")
}

fn pane_text(state: &AppState) -> Vec<String> {
    state
        .model
        .pane
        .as_ref()
        .map(|pane| pane.terminal.text_rows())
        .unwrap_or_default()
}

fn pane_failure(state: &AppState) -> Option<String> {
    if state.model.page != Page::Pane {
        return Some(
            state
                .model
                .toast()
                .map_or_else(|| "pane closed".into(), |(_, message)| message.to_owned()),
        );
    }
    None
}

fn remote_failure(state: &AppState, id: &str) -> Option<String> {
    match state.model.remote(id).map(|remote| &remote.conn) {
        Some(Conn::Failed(fault)) => Some(fault.message.clone()),
        None => Some(format!("remote {id} is not listed")),
        _ => None,
    }
}

/// Have the supervisor of this run perform `step`.
fn ask(step: &str) -> Result<()> {
    println!("{step}");
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    ensure!(answer == "done\n", "the supervisor did not perform {step}");
    Ok(())
}

/// Close the notice that the stopped session can no longer ask for approvals, if one comes.
fn close_notice(driver: &mut Driver, capture: &str) -> Result<Option<String>> {
    if !driver.run_for(QUIET, |s| s.model.prompt().is_some())? {
        return Ok(None);
    }
    driver.snap(capture)?;
    let notice = driver.state().model.prompt().context("notice closed")?;
    ensure!(notice.notice, "the app asks for a decision");
    let message = notice.message;
    driver.tap("consent-affirm")?;
    driver.wait("close_notice_ms", |s| s.model.prompt().is_none(), |_| None)?;
    driver.snap("closed-notice")?;
    Ok(Some(message))
}

/// The runtime of the open session, once its usage is current.
fn watched_runtime(state: &AppState) -> Option<&str> {
    let visit = state.model.visit()?;
    (visit.usage.current && visit.usage.error.is_none())
        .then(|| visit.info().map(|info| info.session_instance_id.as_str()))?
}

/// Follow `session`, which is attached and shown on Home, through its restart, its stop and a
/// changed host key.
fn lifecycle(driver: &mut Driver, host: &str, session: &SessionEntry) -> Result<Value> {
    let open = format!("open-session-{}", session.session_id);
    let retired = |s: &AppState| {
        (s.model.page == Page::Manage).then(|| format!("retired: {:?}", s.model.message))
    };
    let home = |driver: &mut Driver| {
        driver.tap("back")?;
        driver.wait("back_home_ms", |s| s.model.page == Page::Home, |_| None)?;
        driver.snap("home")
    };

    driver.tap(&open)?;
    driver.wait("usage_ms", |s| watched_runtime(s).is_some(), retired)?;
    let first = watched_runtime(driver.state()).map(str::to_owned);
    driver.snap("04-usage")?;
    home(driver)?;
    ask("reopen-session")?;
    let notice = close_notice(driver, "05-notice")?;
    driver.tap(&open)?;
    let ended = first.clone();
    driver.wait(
        "reopened_usage_ms",
        move |s| watched_runtime(s).is_some_and(|now| Some(now) != ended.as_deref()),
        retired,
    )?;
    let second = watched_runtime(driver.state()).map(str::to_owned);
    let same_session = (driver.state().model.visit())
        .and_then(Visit::info)
        .is_some_and(|info| info.session_id == session.session_id);
    driver.snap("06-reopened")?;

    home(driver)?;
    ask("stop-session")?;
    close_notice(driver, "07-notice")?;
    driver.tap(&open)?;
    ensure!(
        driver.state().model.page == Page::Workspaces,
        "the stopped session was not opened"
    );
    driver.wait("refusal_ms", |s| s.model.page == Page::Home, retired)?;
    let refusal = match (driver.state().model.remote(host))
        .and_then(|remote| remote.summaries.get(&session.session_id))
    {
        Some(Summary::Unavailable(message)) if !message.is_empty() => message.clone(),
        _ => bail!("the refusal is not on the session's card"),
    };
    let still_connected =
        (driver.state().model.remote(host)).is_some_and(|remote| remote.connected());
    driver.snap("08-refused")?;

    ask("replace-host-key")?;
    driver.tap("manage-sessions")?;
    let refused_key = |s: &AppState| {
        s.model.remote(host).is_some_and(|remote| {
            matches!(&remote.conn, Conn::Failed(fault) if fault.kind == FaultKind::Authority)
        })
    };
    driver.wait("retirement_ms", refused_key, |_| None)?;
    driver.snap("09-retired")?;
    let retirement = match (driver.state().model.remote(host)).map(|remote| &remote.conn) {
        Some(Conn::Failed(fault)) => fault.message.clone(),
        _ => bail!("the remote connected again"),
    };
    ask("retired")?;
    let reconnected = driver.run_for(QUIET, |s| !refused_key(s))?;
    ask("settled")?;
    Ok(json!({
        "session": session,
        "runtimes": [first, second],
        "same_session": same_session,
        "notice": notice,
        "refusal": refusal,
        "connected_after_refusal": still_connected,
        "retirement": retirement,
        "reconnected": reconnected,
    }))
}

/// The first quota amounts of the open session, while its usage is current.
fn first_amounts(state: &AppState) -> Option<&str> {
    let usage = &state.model.visit()?.usage;
    let accounts = &usage
        .projection
        .as_ref()
        .filter(|_| usage.current)?
        .accounts;
    Some(&accounts.first()?.windows.first()?.amounts)
}

/// Follow the quotas of the only account of `session`, which is shown on Home, through a new
/// report and the end of its agent. Returns the texts in view each time.
fn usage(driver: &mut Driver, session: &SessionEntry) -> Result<Value> {
    let retired =
        |s: &AppState| (s.model.page != Page::Workspaces).then(|| "the session closed".to_owned());
    let texts = |driver: &Driver| -> Vec<String> {
        let elements = driver.stepper.runtime().elements();
        let shown = elements.into_iter().filter(in_view);
        shown.filter_map(|element| element.text).collect()
    };
    driver.tap(&format!("open-session-{}", session.session_id))?;
    driver.wait("usage_ms", |s| first_amounts(s).is_some(), retired)?;
    driver.snap("04-usage")?;
    driver.tap("usage-tile-0")?;
    driver.snap("05-quotas")?;
    let before = texts(driver);

    let first = first_amounts(driver.state()).map(str::to_owned);
    ask("update-usage")?;
    driver.wait(
        "usage_update_ms",
        |s| first_amounts(s).is_some_and(|now| Some(now) != first.as_deref()),
        retired,
    )?;
    driver.snap("06-updated-quotas")?;
    let after = texts(driver);

    ask("end-agent")?;
    let withdrawn = |s: &AppState| {
        (s.model.visit()).is_some_and(|visit| {
            let accounts = visit.usage.projection.as_ref().map(|now| &now.accounts);
            visit.usage.current && accounts.is_none_or(Vec::is_empty)
        })
    };
    driver.wait("usage_withdrawal_ms", withdrawn, retired)?;
    driver.snap("07-withdrawn")?;
    let left = texts(driver);
    Ok(json!({
        "session": session,
        "before": before,
        "after": after,
        "withdrawn": !left.iter().any(|text| text.ends_with("% used")),
    }))
}

/// Run the script against a live app and return the receipt.
pub fn drive(app: App<AppState>, script: Script) -> Result<Value> {
    std::fs::create_dir_all(&script.out)?;
    let stepper = app
        .headless_stepper(HeadlessStepperConfig {
            size: Some(PHONE),
            scale: 2.0,
            dark: true,
            ..HeadlessStepperConfig::default()
        })
        .map_err(|error| anyhow!(error))?;
    let mut driver = Driver {
        stepper,
        out: script.out.clone(),
        started: Instant::now(),
        timings: serde_json::Map::new(),
    };
    driver.step()?;
    driver.wait(
        "setup_loaded_ms",
        |s| s.model.key.ready().is_some_and(Option::is_some) && s.model.hosts_loaded,
        |s| match &s.model.key {
            Load::Failed(error) => Some(error.clone()),
            _ => s
                .model
                .message
                .as_ref()
                .filter(|(_, error)| *error)
                .map(|(message, _)| message.clone()),
        },
    )?;
    driver.snap("01-home")?;
    driver.tap("manage-sessions")?;
    driver.wait("open_manage_ms", |s| s.model.page == Page::Manage, |_| None)?;

    let mut setup_receipt = Value::Null;
    let host = match &script.setup {
        None => "cli".to_owned(),
        Some(setup) => {
            driver.tap("add-remote")?;
            driver.stepper.update(|state, _| {
                state.address = TextEdit::new(setup.address.clone());
                state.username = TextEdit::new(setup.username.clone());
                state.binary = TextEdit::new(setup.binary.clone());
            });
            driver.step()?;
            driver.snap("01a-profile")?;
            driver.tap("save-profile")?;
            driver.wait(
                "save_profile_ms",
                |s| s.model.page == Page::Manage && !s.model.editor.saving,
                |s| s.model.editor.error.clone(),
            )?;
            let id = driver
                .state()
                .model
                .remotes
                .iter()
                .rev()
                .find(|remote| remote.host.saved.is_some())
                .map(|remote| remote.id().to_owned())
                .context("saved remote not listed")?;
            driver.tap(&format!("connect-{id}"))?;
            let probed = id.clone();
            driver.wait(
                "host_key_probe_ms",
                |s| matches!(s.model.modal, Some(Modal::Verify { .. })),
                move |s| remote_failure(s, &probed),
            )?;
            driver.snap("01b-verify")?;
            let observed = match &driver.state().model.modal {
                Some(Modal::Verify { key, .. }) => key.clone(),
                _ => bail!("verification dialog closed"),
            };
            driver.tap("trust")?;
            let trusted = id.clone();
            driver.wait(
                "trust_ms",
                move |s| {
                    s.model
                        .remote(&trusted)
                        .is_some_and(|remote| remote.host.verified())
                },
                |s| {
                    s.model
                        .message
                        .as_ref()
                        .filter(|(_, error)| *error)
                        .map(|(message, _)| message.clone())
                },
            )?;
            let saved = driver
                .state()
                .model
                .remote(&id)
                .map(|remote| remote.host.profile.pin_line().to_owned())
                .context("trusted remote not listed")?;
            if saved != observed.pin_line {
                bail!("saved pin differs from the probed key");
            }
            setup_receipt = json!({
                "observed_fingerprint": observed.fingerprint,
                "saved_pin_line": saved,
                "saved_id": id,
            });
            id
        }
    };

    if !driver
        .state()
        .model
        .remote(&host)
        .is_some_and(|remote| remote.enabled)
    {
        driver.tap(&format!("connect-{host}"))?;
    }
    let connected = host.clone();
    driver.wait(
        "connect_to_sessions_ms",
        move |s| {
            s.model
                .remote(&connected)
                .is_some_and(|remote| remote.connected())
        },
        |s| remote_failure(s, &host),
    )?;
    driver.snap("02-manage")?;
    let session = driver
        .state()
        .model
        .remote(&host)
        .and_then(|remote| remote.sessions.as_ref())
        .and_then(|sessions| sessions.iter().find(|entry| entry.name == script.session))
        .cloned()
        .with_context(|| format!("session {} not listed", script.session))?;
    if !driver
        .state()
        .model
        .remote(&host)
        .is_some_and(|remote| remote.picks.contains(&session.session_id))
    {
        driver.tap(&format!("attach-{}", session.session_id))?;
    }
    let attached = (host.clone(), session.session_id.clone());
    driver.wait(
        "attach_ms",
        move |s| {
            s.model
                .remote(&attached.0)
                .is_some_and(|remote| remote.picks.contains(&attached.1))
        },
        |s| remote_failure(s, &host),
    )?;
    driver.tap("back")?;
    let summarized = (host.clone(), session.session_id.clone());
    driver.wait(
        "home_summary_ms",
        move |s| {
            s.model.page == Page::Home
                && s.model.remote(&summarized.0).is_some_and(|remote| {
                    matches!(remote.summaries.get(&summarized.1), Some(Summary::Ready(_)))
                })
        },
        |s| remote_failure(s, &host),
    )?;
    driver.snap("03-home")?;
    if script.lifecycle || script.usage {
        let mut receipt = if script.usage {
            usage(&mut driver, &session)?
        } else {
            lifecycle(&mut driver, &host, &session)?
        };
        driver.leave()?;
        receipt["timings_ms"] = Value::Object(driver.timings);
        return Ok(receipt);
    }

    driver.tap(&format!("open-session-{}", session.session_id))?;
    driver.wait(
        "session_to_catalog_ms",
        |s| s.model.visit().is_some_and(|visit| visit.catalog.is_some()),
        |s| s.model.message.as_ref().map(|(message, _)| message.clone()),
    )?;
    let (workspace, pane_id) = {
        let visit = driver.state().model.visit().context("visit closed")?;
        let catalog = visit.catalog.as_ref().context("catalog missing")?;
        let workspace = catalog
            .workspaces
            .iter()
            .find(|workspace| !workspace.panes.is_empty())
            .context("session has no pane")?;
        (
            workspace.workspace_id.clone(),
            workspace.panes[0].pane_id.clone(),
        )
    };
    if !driver
        .state()
        .model
        .visit()
        .is_some_and(|visit| visit.expanded.contains(&workspace))
    {
        driver.tap(&format!("expand-{workspace}"))?;
    }
    driver.snap("04-workspaces")?;

    driver.tap(&format!("pane-{pane_id}"))?;
    let expect = script.expect_text.clone();
    driver.wait(
        "pane_tap_to_expected_text_ms",
        move |s| pane_text(s).iter().any(|row| row.contains(&expect)),
        pane_failure,
    )?;
    let attached_revision = driver
        .state()
        .model
        .pane
        .as_ref()
        .map(|pane| pane.terminal.revision());
    driver.wait(
        "input_grant_ms",
        |s| {
            s.model
                .pane
                .as_ref()
                .is_some_and(|pane| pane.input == InputState::Enabled)
        },
        |s| match s.model.pane.as_ref().map(|pane| pane.input) {
            Some(InputState::Blocked) => Some("input blocked".into()),
            _ => pane_failure(s),
        },
    )?;
    driver.snap("05-pane")?;
    driver
        .stepper
        .update(|state, _| state.type_line(&script.input_line));
    driver.step()?;
    driver.tap("send-line")?;
    let echo = script.expect_echo.clone();
    driver.wait(
        "submit_to_echo_ms",
        move |s| pane_text(s).iter().any(|row| row.contains(&echo)),
        pane_failure,
    )?;
    driver.snap("06-pane-input")?;
    let (pane_rows, echoed_revision) = {
        let pane = driver.state().model.pane.as_ref().context("pane closed")?;
        (pane.terminal.text_rows(), pane.terminal.revision())
    };

    driver.tap("back")?;
    driver.wait(
        "back_workspaces_ms",
        |s| s.model.page == Page::Workspaces,
        |_| None,
    )?;
    driver.tap(&format!("chat-{workspace}"))?;
    driver.wait(
        "chat_to_current_ms",
        |s| s.model.chat.as_ref().is_some_and(|chat| chat.live()),
        |s| {
            let (error, _) = s.model.chat.as_ref()?.reader.failure()?;
            Some(error.to_owned())
        },
    )?;
    let channel = driver
        .state()
        .model
        .chat
        .as_ref()
        .and_then(|chat| chat.reader.selected.clone())
        .context("no channel selected")?;
    if !channel.can_post {
        bail!("selected channel {} does not accept posts", channel.name);
    }
    driver.snap("07-chat")?;
    driver
        .stepper
        .update(|state, _| state.type_draft(&script.post));
    driver.step()?;
    driver.tap("post")?;
    let body = script.post.clone();
    driver.wait(
        "post_to_receipt_ms",
        move |s| {
            s.model.chat.as_ref().is_some_and(|chat| {
                chat.composer.sending().is_none()
                    && chat.rows().any(|row| post_text(row).contains(&body))
            })
        },
        |s| {
            let chat = s.model.chat.as_ref()?;
            chat.composer
                .sending()
                .is_none()
                .then(|| chat.post_status())?
        },
    )?;
    driver.snap("08-chat-posted")?;
    let messages: Vec<Value> = driver
        .state()
        .model
        .chat
        .as_ref()
        .map(|chat| {
            chat.rows()
                .map(|row| {
                    json!({
                        "sequence": row.sequence,
                        "author": row.author,
                        "text": post_text(row),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    driver.tap("back")?;
    driver.step()?;
    driver.leave()?;
    let total = driver.started.elapsed().as_millis() as u64;
    Ok(json!({
        "setup": setup_receipt,
        "host": driver.state().model.remotes.iter().map(|remote| remote.id().to_owned()).collect::<Vec<_>>(),
        "session": session,
        "workspace": workspace,
        "pane_id": pane_id,
        "attached_revision": attached_revision,
        "echoed_revision": echoed_revision,
        "pane_rows": pane_rows,
        "channel": {"id": channel.id.0, "name": channel.name},
        "messages": messages,
        "timings_ms": driver.timings,
        "total_ms": total,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{app, fixtures};

    #[test]
    fn demo_post_tap_reaches_the_backend() {
        let stepper = app::demo_app()
            .headless_stepper(HeadlessStepperConfig {
                size: Some(PHONE),
                scale: 1.0,
                dark: true,
                ..HeadlessStepperConfig::default()
            })
            .expect("stepper");
        let mut driver = Driver {
            stepper,
            out: std::env::temp_dir(),
            started: Instant::now(),
            timings: serde_json::Map::new(),
        };
        driver.step().unwrap();
        let session = fixtures::sessions()[0].session_id.clone();
        driver.tap(&format!("open-session-{session}")).unwrap();
        driver.tap("chat-workspace-rune").unwrap();
        assert!(driver.state().model.chat.as_ref().unwrap().live());
        driver.stepper.update(|state, _| state.type_draft("hello"));
        driver.step().unwrap();
        driver.tap("post").unwrap();
        let chat = driver.state().model.chat.as_ref().unwrap();
        let status = chat.post_status().unwrap_or_default();
        assert!(status.contains("does not post"), "{status}");
        assert_eq!(driver.state().composer.text, "hello", "the draft is kept");
    }
}
