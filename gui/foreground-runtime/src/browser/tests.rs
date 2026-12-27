use super::*;
use crate::{HostProfile, UsageThresholds, UserIdentity, browser::Refresh};
use bkpr_foreground_transport::{
    CreationOutcome, HostProfiles, PaneCatalog, SessionInfo, SessionRefused, WorkspaceEntry,
};
use bkpr_mobile_preview::{CatalogRoute, ForegroundPane, Recording, SummaryStatus};
use slint::{
    ComponentHandle, Model, PlatformError,
    platform::{
        Platform, WindowAdapter, set_platform,
        software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    },
};
use std::{
    collections::VecDeque,
    fs::{self, DirBuilder},
    os::unix::fs::DirBuilderExt,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

const KEY: &str = "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

struct Headless;

impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer))
    }
}

pub(in crate::browser) fn browser() -> Rc<PaneBrowser> {
    // No event-loop proxy: drive network completions without wall clock or SSH.
    set_platform(Box::new(Headless)).unwrap();
    window()
}

fn window() -> Rc<PaneBrowser> {
    let view = ForegroundPane::new().unwrap();
    PaneBrowser::bind(&view, UsageThresholds::default()).unwrap()
}

fn profile(ip: &str) -> HostProfile {
    HostProfile::new(
        &format!("{ip}:2022"),
        "user",
        "/bin/bkpr",
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILM+rvN+ot98qgEN796jTiQfZfG1KaT0PtFDJ/XFSqti",
    )
    .unwrap()
}

struct Settings(PathBuf);

impl Settings {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let directory = std::env::temp_dir().join(format!(
            "bkpr-discovery-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        DirBuilder::new().mode(0o700).create(&directory).unwrap();
        Self(directory.join("hosts.json"))
    }

    fn add(&self, ip: &str) -> SavedProfile {
        let catalog = HostProfiles::add(&self.0, profile(ip)).unwrap();
        let entry = catalog.entries().last().unwrap();
        HostProfiles::set_enabled(&self.0, entry, KEY, true).unwrap();
        HostProfiles::set_session(&self.0, entry, KEY, "kept", true).unwrap();
        self.saved().entry(entry.id()).unwrap().clone()
    }

    fn saved(&self) -> HostProfiles {
        HostProfiles::load(&self.0).unwrap()
    }
}

impl Drop for Settings {
    fn drop(&mut self) {
        fs::remove_dir_all(self.0.parent().unwrap()).unwrap();
    }
}

fn session(id: &str, name: &str, daemon: &str) -> SessionEntry {
    SessionEntry {
        name: name.into(),
        session_id: id.into(),
        running: true,
        daemon_id: Some(daemon.into()),
    }
}

fn begin(owner: &PaneBrowser, host: &str, retry: usize) -> Attempt {
    let mut connections = owner.connections.borrow_mut();
    let attempt = match connections.enabled[host].phase {
        Phase::Pending(current) => {
            assert_eq!(current, retry);
            connections.generation += 1;
            Attempt {
                retry,
                generation: connections.generation,
                password: false,
            }
        }
        Phase::Waiting { attempt, .. } => {
            assert_eq!(attempt.retry, retry);
            attempt
        }
        _ => panic!("no catalog attempt is due"),
    };
    connections.enabled.get_mut(host).unwrap().phase = Phase::Discovering(attempt, None);
    attempt
}

fn connected(profile: &SavedProfile, sessions: Vec<SessionEntry>) -> DiscoveryResult {
    let (config, pin) = profile.clone().endpoint().unwrap();
    Ok((
        Arc::new(EndpointRequest {
            config,
            pin,
            identity: UserIdentity::ed25519_file("unused".into()),
        }),
        sessions,
    ))
}

/// Save one host under a loaded device key and return its notification instance.
pub(in crate::browser) fn notified_host(owner: &Rc<PaneBrowser>) -> String {
    let settings = Settings::new();
    let profile = settings.add("127.0.0.1");
    owner.configure(SavedHost::idle(), |_, _| anyhow::bail!("unused"));
    owner.replace_saved(settings.saved().entries());
    owner.set_identity(Some(KEY.into()));
    profile.notification_instance(KEY)
}

pub(in crate::browser) fn workspace_visit(
    owner: &PaneBrowser,
) -> (SharedString, Arc<EndpointRequest>, Arc<PaneCatalog>) {
    let settings = Settings::new();
    let profile = settings.add("127.0.0.1");
    let host: SharedString = profile.id().into();
    let session = session("session", "local", "daemon");
    let panes = PaneCatalog {
        session: SessionInfo {
            session_id: session.session_id.clone(),
            name: session.name.clone(),
            daemon_id: session.daemon_id.clone().unwrap(),
            session_instance_id: "instance".into(),
        },
        workspaces: vec![WorkspaceEntry {
            workspace_id: "workspace".into(),
            workspace_name: "Workspace".into(),
            panes: Vec::new(),
        }],
    };
    let (endpoint, sessions) = connected(&profile, vec![session]).unwrap();
    {
        let mut remotes = owner.remotes.borrow_mut();
        remotes
            .connected
            .push(Catalog::new(host.clone(), endpoint.clone(), sessions, &[]));
        remotes.selected = Some(host.clone());
    }
    owner.view.set_can_connect(true);
    owner.show(Page::Workspaces);
    owner.apply_workspaces(panes, "".into(), false);
    let panes = owner
        .remotes
        .borrow()
        .selected()
        .unwrap()
        .panes
        .clone()
        .unwrap();
    (host, endpoint, panes)
}

#[test]
fn unknown_creation_blocks_both_write_routes_until_a_fresh_catalog_arrives() {
    let owner = browser();
    let (host, endpoint, panes) = workspace_visit(&owner);
    owner.complete_creation(
        &host,
        &endpoint,
        &panes,
        CreationOutcome::Unknown("no receipt".into()),
        "".into(),
    );
    owner.back(false);
    owner.remotes.borrow_mut().selected = Some(host);
    owner.show(Page::Workspaces);
    owner.refreshing.replace(Some(Refresh::Workspaces));
    owner.cancel_refresh();
    for (workspace, name) in [
        (None, Some("A workspace".into())),
        (Some("workspace".into()), None),
    ] {
        owner.create_shell(workspace, name);
        assert!(!owner.view.get_creating_workspace_content());
        assert!(owner.creation_unconfirmed());
    }
    owner.apply_workspaces((*panes).clone(), "".into(), false);
    assert!(!owner.creation_unconfirmed());
}

#[test]
fn late_verified_creation_updates_the_retained_visit_without_navigation() {
    let owner = browser();
    let (host, endpoint, panes) = workspace_visit(&owner);
    owner.back(false);
    let mut created = (*panes).clone();
    created.workspaces.push(WorkspaceEntry {
        workspace_id: "new".into(),
        workspace_name: "New workspace".into(),
        panes: Vec::new(),
    });
    owner.complete_creation(
        &host,
        &endpoint,
        &panes,
        CreationOutcome::Accepted(created),
        "".into(),
    );
    assert_eq!(owner.view.get_route(), CatalogRoute::Sessions);
    let remotes = owner.remotes.borrow();
    let visit = remotes.get(&host).unwrap().visits.front().unwrap();
    assert_eq!(visit.panes.workspaces.last().unwrap().workspace_id, "new");
}

fn status(owner: &PaneBrowser, id: &str) -> RemoteConnectionStatus {
    owner
        .view
        .get_host_connections()
        .iter()
        .find(|remote| remote.id == id)
        .unwrap()
        .status
}

fn shown(owner: &PaneBrowser, id: &str) -> Vec<i32> {
    owner
        .view
        .get_connected_hosts()
        .iter()
        .find(|remote| remote.id == id)
        .unwrap()
        .shown
        .iter()
        .collect()
}

#[test]
fn predictive_back_only_pops_the_route_that_started_it() {
    let owner = browser();
    let view = &owner.view;
    view.set_manual_connection(true);
    owner.show(Page::Watching);
    view.global::<Recording>().set_columns(80);

    view.invoke_back_started(1);
    view.invoke_back_progressed(0.7);
    view.invoke_back_cancelled();
    assert_eq!(view.get_route(), CatalogRoute::Pane);
    assert_eq!(view.global::<Recording>().get_columns(), 80);

    view.invoke_back_interrupted();
    view.invoke_back_started(0);
    owner.show(Page::Workspaces);
    view.invoke_back_invoked();
    assert_eq!(view.get_route(), CatalogRoute::Workspaces);

    view.invoke_back_interrupted();
    owner.show(Page::Watching);
    view.invoke_back_invoked();
    assert_eq!(view.get_route(), CatalogRoute::Workspaces);
    assert_eq!(view.global::<Recording>().get_columns(), 80);
    view.invoke_back_invoked();
    assert_eq!(view.get_route(), CatalogRoute::Workspaces);
    view.invoke_back_interrupted();
    assert_eq!(view.global::<Recording>().get_columns(), 0);
}

#[test]
fn suspending_for_permission_retires_visits_without_closing_settings() {
    let store = Settings::new();
    let remote = store.add("127.0.0.1");
    let id = remote.id();
    let owner = browser();
    owner.view.set_manual_connection(true);
    owner.replace_saved(store.saved().entries());
    owner.set_identity(Some(KEY.into()));
    owner.resume_focus();
    owner.complete_discovery(
        id,
        begin(&owner, id, 0),
        connected(&remote, vec![session("kept", "first label", "daemon")]),
    );
    owner.view.invoke_open_settings();
    assert_eq!(owner.view.get_route(), CatalogRoute::Settings);
    owner.view.set_can_connect(false);
    owner.suspend();
    assert_eq!(owner.view.get_route(), CatalogRoute::Settings);
    assert_eq!(owner.view.get_connected_hosts().row_count(), 0);
    owner.view.set_can_connect(true);
    owner.resume_focus();
    owner.view.invoke_back_invoked();
    assert_eq!(owner.view.get_route(), CatalogRoute::Sessions);
}

#[test]
fn committed_picks_restore_only_after_confirmed_discovery_even_across_off_and_restart() {
    use RemoteConnectionStatus::{Connected, Connecting, Off};
    let store = Settings::new();
    let remote = store.add("127.0.0.1");
    let id = remote.id();
    let owner = browser();
    owner.replace_saved(store.saved().entries());
    owner.set_identity(Some(KEY.into()));
    assert_eq!(owner.view.get_connected_hosts().row_count(), 0);
    assert_eq!(status(&owner, id), Connecting);
    owner.resume_focus();
    let first = begin(&owner, id, 0);
    owner.complete_discovery(
        id,
        first,
        connected(&remote, vec![session("kept", "first label", "old-daemon")]),
    );
    assert_eq!(status(&owner, id), Connected);
    assert_eq!(shown(&owner, id), [0]);

    owner.suspend();
    owner.resume_focus();
    let stale = begin(&owner, id, 0);
    let disabled = owner.fence_disabled(id);
    owner.complete_discovery(id, stale, connected(&remote, Vec::new()));
    assert_eq!(status(&owner, id), Off);
    assert_eq!(owner.view.get_connected_hosts().row_count(), 0);
    owner.replace_saved(
        HostProfiles::set_enabled(&store.0, &remote, KEY, false)
            .unwrap()
            .entries(),
    );
    owner.complete_disable(id, disabled, Ok(()));
    assert_eq!(owner.connections.borrow().picks(id), ["kept"]);
    Rc::into_inner(owner)
        .unwrap_or_else(|| panic!("window leaked"))
        .shutdown()
        .unwrap();

    let restarted = window();
    restarted.resume_focus();
    restarted.set_identity(Some(KEY.into()));
    restarted.replace_saved(store.saved().entries());
    assert_eq!(status(&restarted, id), Off);
    restarted.replace_saved(
        HostProfiles::set_enabled(&store.0, &remote, KEY, true)
            .unwrap()
            .entries(),
    );
    assert_eq!(restarted.view.get_connected_hosts().row_count(), 0);
    let fresh = begin(&restarted, id, 0);
    restarted.complete_discovery(
        id,
        fresh,
        connected(
            &remote,
            vec![
                session("other-native-id", "first label", "new-daemon"),
                session("kept", "new label", "new-daemon"),
            ],
        ),
    );
    assert_eq!(status(&restarted, id), Connected);
    assert_eq!(shown(&restarted, id), [1]);
    assert_eq!(restarted.view.get_route(), CatalogRoute::Sessions);
}

#[test]
fn backoff_is_bounded_and_fences_old_callbacks_across_focus_changes() {
    use RemoteConnectionStatus::{Connecting, Error, Retrying};
    let store = Settings::new();
    let remote = store.add("127.0.0.1");
    let id = remote.id();
    let owner = browser();
    owner.set_identity(Some(KEY.into()));
    owner.replace_saved(store.saved().entries());
    owner.resume_focus();
    let interrupted = begin(&owner, id, 0);
    owner.pause_focus();
    owner.complete_discovery(id, interrupted, connected(&remote, Vec::new()));
    assert_eq!(owner.view.get_connected_hosts().row_count(), 0);
    owner.resume_focus();

    for (retry, seconds) in [1, 2, 4, 8, 16].into_iter().enumerate() {
        owner.schedule(id.into(), retry + 1);
        let connections = owner.connections.borrow();
        let Phase::Waiting { _timer: timer, .. } = &connections.enabled[id].phase else {
            panic!("retry was not scheduled");
        };
        assert_eq!(timer.interval(), Duration::from_secs(seconds));
        drop(connections);
        owner.publish_connections();
        assert_eq!(status(&owner, id), Retrying);
        let attempt = begin(&owner, id, retry + 1);
        owner.complete_discovery(id, interrupted, connected(&remote, Vec::new()));
        assert_eq!(owner.view.get_connected_hosts().row_count(), 0);
        owner.complete_discovery(id, attempt, Err(anyhow::anyhow!("transport closed")));
    }

    assert_eq!(status(&owner, id), Error);
    owner.suspend();
    owner.resume_focus();
    assert_eq!(status(&owner, id), Error);
    owner.manage_sessions();
    owner.view.invoke_retry_connection(id.into());
    assert_eq!(status(&owner, id), Connecting);
    let attempt = begin(&owner, id, 0);
    owner.complete_discovery(
        id,
        attempt,
        Err(AuthorityChanged("SSH host key pin mismatch").into()),
    );
    assert_eq!(status(&owner, id), Error);
    assert_eq!(owner.view.get_connected_hosts().row_count(), 0);

    owner.view.invoke_retry_connection(id.into());
    let attempt = begin(&owner, id, 0);
    owner.complete_discovery(id, attempt, Err(anyhow::anyhow!("transport closed")));
    owner.schedule(id.into(), 1);
    let pending = match owner.connections.borrow().enabled[id].phase {
        Phase::Waiting { attempt, .. } => attempt,
        _ => panic!("retry was not scheduled"),
    };
    owner.fence_disabled(id);
    owner.delay_elapsed(id.into(), pending);
    assert_eq!(status(&owner, id), RemoteConnectionStatus::Off);
    assert!(!owner.connections.borrow().enabled.contains_key(id));
}

#[test]
fn reconnect_and_disable_are_isolated_from_another_hosts_active_pane() {
    use RemoteConnectionStatus::{Connected, Off, Retrying};
    let store = Settings::new();
    let first = store.add("127.0.0.1");
    let second = store.add("127.0.0.2");
    let (a, b) = (first.id(), second.id());
    let owner = browser();
    owner.set_identity(Some(KEY.into()));
    owner.replace_saved(store.saved().entries());
    owner.resume_focus();
    for (remote, daemon) in [(&first, "daemon-a"), (&second, "daemon-b")] {
        let id = remote.id();
        owner.complete_discovery(
            id,
            begin(&owner, id, 0),
            connected(remote, vec![session("kept", "same-label", daemon)]),
        );
    }
    owner.show(Page::Manage);
    owner
        .refreshing
        .replace(Some(Refresh::Sessions(VecDeque::from([a.into()]))));
    owner.complete_session_refresh(a, Err(anyhow::anyhow!("session listing failed")));
    assert_eq!(status(&owner, a), Retrying);
    assert_eq!(status(&owner, b), Connected);
    assert_eq!(owner.view.get_connected_hosts().row_count(), 1);

    owner.remotes.borrow_mut().selected = Some(b.into());
    owner.show(Page::Watching);
    owner.selected_pane.replace(Some("pane-b".into()));
    owner.complete_discovery(
        a,
        begin(&owner, a, 1),
        connected(&first, vec![session("kept", "same-label", "restarted-a")]),
    );
    assert_eq!(shown(&owner, a), [0]);
    assert_eq!(owner.view.get_route(), CatalogRoute::Pane);
    assert!(owner.is_selected_remote(b));

    owner.fence_disabled(a);
    assert_eq!(status(&owner, a), Off);
    assert_eq!(owner.view.get_route(), CatalogRoute::Pane);
    assert_eq!(owner.selected_pane.borrow().as_deref(), Some("pane-b"));
    assert_eq!(shown(&owner, b), [0]);
    owner.suspend();
    assert_eq!(owner.view.get_route(), CatalogRoute::Sessions);
    assert!(owner.selected_pane.borrow().is_none());
    assert_eq!(owner.view.get_connected_hosts().row_count(), 0);
    owner.resume_focus();
    owner.complete_discovery(
        b,
        begin(&owner, b, 0),
        connected(&second, vec![session("kept", "same-label", "daemon-b")]),
    );
    assert_eq!(owner.view.get_route(), CatalogRoute::Sessions);
    assert!(!owner.is_selected_remote(b));
    assert_eq!(shown(&owner, b), [0]);
}

#[test]
fn refused_session_open_keeps_remote_and_preserves_selection() {
    let store = Settings::new();
    let remote = store.add("127.0.0.1");
    let id = remote.id();
    let owner = browser();
    owner.replace_saved(store.saved().entries());
    owner.set_identity(Some(KEY.into()));
    owner.resume_focus();
    owner.complete_discovery(
        id,
        begin(&owner, id, 0),
        connected(&remote, vec![session("kept", "local", "daemon")]),
    );
    owner.cancel_home_lookup();
    let panes = PaneCatalog {
        session: SessionInfo {
            session_id: "kept".into(),
            name: "local".into(),
            daemon_id: "daemon".into(),
            session_instance_id: "instance".into(),
        },
        workspaces: vec![WorkspaceEntry {
            workspace_id: "workspace".into(),
            workspace_name: "Workspace".into(),
            panes: Vec::new(),
        }],
    };
    owner.remotes.borrow_mut().selected = Some(id.into());
    owner.show(Page::Workspaces);
    owner.apply_workspaces(panes, "".into(), true);
    owner.refreshing.replace(Some(Refresh::Workspaces));
    assert!(owner.remotes.borrow().get(id).unwrap().panes.is_some());

    let refused = SessionRefused {
        message: "unsupported remote native wire family: client 12, helper 11. Use matching Bkpr builds locally and on the SSH host.".into(),
        helper_family: Some(std::num::NonZeroU32::new(11).unwrap()),
    };
    let expected = refused.to_string();
    owner.catalog_failed(id, "kept", refused.into());

    assert!(matches!(owner.page.get(), Page::Home));
    assert_eq!(owner.view.get_route(), CatalogRoute::Sessions);
    assert_eq!(owner.view.get_connected_hosts().row_count(), 1);
    assert_eq!(shown(&owner, id), [0]);
    assert_eq!(status(&owner, id), RemoteConnectionStatus::Connected);
    assert!(matches!(
        owner.connections.borrow().enabled[id].phase,
        Phase::Connected
    ));
    assert_eq!(owner.view.get_message().as_str(), "");
    assert_eq!(owner.view.get_catalog_status().as_str(), "");
    assert_eq!(
        owner.view.get_catalog_overview().workspace_ids.row_count(),
        0
    );
    let remotes = owner.remotes.borrow();
    let catalog = remotes.get(id).expect("remote visit kept");
    assert!(remotes.selected.is_none());
    assert!(catalog.panes.is_none());
    assert!(catalog.workspace.is_none());
    assert_eq!(owner.connections.borrow().picks(id), ["kept"]);
    drop(remotes);
    let summary = owner
        .view
        .get_connected_hosts()
        .row_data(0)
        .unwrap()
        .summaries
        .row_data(0)
        .unwrap();
    assert_eq!(summary.status, SummaryStatus::Unavailable);
    assert_eq!(summary.notice.as_str(), expected);
}

#[test]
fn home_summary_refusal_reports_the_refusal_without_retiring_the_remote() {
    let store = Settings::new();
    let remote = store.add("127.0.0.1");
    let id = remote.id();
    let owner = browser();
    owner.replace_saved(store.saved().entries());
    owner.set_identity(Some(KEY.into()));
    owner.resume_focus();
    let entry = session("kept", "local", "daemon");
    owner.complete_discovery(
        id,
        begin(&owner, id, 0),
        connected(&remote, vec![entry.clone()]),
    );
    owner.cancel_home_lookup();
    let endpoint = owner.remotes.borrow().get(id).unwrap().endpoint.clone();
    owner.home_target.replace(Some(id.into()));
    let refused = SessionRefused {
        message: "session startup failed".into(),
        helper_family: None,
    };
    let expected = refused.to_string();
    owner.complete_home_summary(id, &endpoint, &entry, Err(refused.into()));

    assert_eq!(owner.view.get_connected_hosts().row_count(), 1);
    assert_eq!(shown(&owner, id), [0]);
    assert_eq!(status(&owner, id), RemoteConnectionStatus::Connected);
    let summary = owner
        .view
        .get_connected_hosts()
        .row_data(0)
        .unwrap()
        .summaries
        .row_data(0)
        .unwrap();
    assert_eq!(summary.status, SummaryStatus::Unavailable);
    assert_eq!(summary.notice.as_str(), expected);
}

#[test]
fn notification_only_session_refusal_is_visible_on_home() {
    let store = Settings::new();
    let remote = store.add("127.0.0.1");
    let id = remote.id();
    let owner = browser();
    owner.view.set_manual_connection(true);
    owner.view.set_can_connect(true);
    let (endpoint, sessions) =
        connected(&remote, vec![session("kept", "local", "daemon")]).unwrap();
    let panes = PaneCatalog {
        session: SessionInfo {
            session_id: "kept".into(),
            name: "local".into(),
            daemon_id: "daemon".into(),
            session_instance_id: "instance".into(),
        },
        workspaces: vec![WorkspaceEntry {
            workspace_id: "workspace".into(),
            workspace_name: "Workspace".into(),
            panes: Vec::new(),
        }],
    };
    {
        let mut catalog = Catalog::new(id.into(), endpoint, sessions, &[]);
        catalog.notification_only = true;
        let mut remotes = owner.remotes.borrow_mut();
        remotes.connected.push(catalog);
        remotes.selected = Some(id.into());
    }
    owner.show(Page::Workspaces);
    owner.apply_workspaces(panes, "".into(), false);
    owner.refreshing.replace(Some(Refresh::Workspaces));
    let refused = SessionRefused {
        message: "session startup failed".into(),
        helper_family: None,
    };
    let expected = refused.to_string();
    owner.catalog_failed(id, "kept", refused.into());

    assert!(matches!(owner.page.get(), Page::Home));
    assert_eq!(owner.view.get_route(), CatalogRoute::Sessions);
    assert_eq!(owner.view.get_connected_hosts().row_count(), 0);
    assert!(owner.remotes.borrow().get(id).is_none());
    assert!(owner.remotes.borrow().selected.is_none());
    assert_eq!(owner.view.get_notification_notice().as_str(), expected);
}

#[test]
fn authority_failure_still_retires_the_remote() {
    let store = Settings::new();
    let remote = store.add("127.0.0.1");
    let id = remote.id();
    let owner = browser();
    owner.replace_saved(store.saved().entries());
    owner.set_identity(Some(KEY.into()));
    owner.resume_focus();
    owner.complete_discovery(
        id,
        begin(&owner, id, 0),
        connected(&remote, vec![session("kept", "local", "daemon")]),
    );
    owner.cancel_home_lookup();
    owner.remotes.borrow_mut().selected = Some(id.into());
    owner.show(Page::FindingPanes);
    owner.catalog_failed(
        id,
        "kept",
        AuthorityChanged("selected session instance changed").into(),
    );

    assert_eq!(owner.view.get_connected_hosts().row_count(), 0);
    assert_eq!(status(&owner, id), RemoteConnectionStatus::Error);
    assert!(owner.remotes.borrow().get(id).is_none());
    assert!(owner.remotes.borrow().selected.is_none());
}

#[test]
fn replacement_enrollment_and_key_never_adopt_old_intent_or_late_results() {
    use RemoteConnectionStatus::Off;
    let store = Settings::new();
    let remote = store.add("127.0.0.1");
    let id = remote.id();
    let owner = browser();
    owner.resume_focus();
    owner.set_identity(Some(KEY.into()));
    owner.replace_saved(store.saved().entries());
    let stale = begin(&owner, id, 0);
    owner.set_identity(Some("different-key".into()));
    owner.complete_discovery(id, stale, connected(&remote, Vec::new()));
    assert_eq!(status(&owner, id), Off);
    assert!(owner.connections.borrow().picks(id).is_empty());

    owner.set_identity(Some(KEY.into()));
    let stale = begin(&owner, id, 0);
    owner.replace_saved(
        HostProfiles::replace(&store.0, &remote, profile("127.0.0.2"))
            .unwrap()
            .entries(),
    );
    owner.complete_discovery(id, stale, connected(&remote, Vec::new()));
    assert_eq!(status(&owner, id), Off);
    assert!(owner.connections.borrow().picks(id).is_empty());
    assert_eq!(owner.view.get_connected_hosts().row_count(), 0);
}
