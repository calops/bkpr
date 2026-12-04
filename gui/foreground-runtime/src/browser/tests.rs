use super::*;
use crate::{HostProfile, UserIdentity};
use slint::{
    PlatformError,
    platform::{
        Platform, WindowAdapter, set_platform,
        software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    },
};

struct Headless;

impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer))
    }
}

fn browser() -> Rc<PaneBrowser> {
    // No event-loop proxy: route tests cannot schedule network work.
    set_platform(Box::new(Headless)).unwrap();
    let view = ForegroundPane::new().unwrap();
    let owner = PaneBrowser::bind(&view).unwrap();
    owner.manage_sessions();
    owner
}

fn endpoint(ip: &str) -> Arc<EndpointRequest> {
    let (config, pin) = HostProfile::new(
        &format!("{ip}:2022"),
        "user",
        "/bin/bkpr",
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILM+rvN+ot98qgEN796jTiQfZfG1KaT0PtFDJ/XFSqti",
    )
    .unwrap()
    .endpoint();
    Arc::new(EndpointRequest {
        config,
        pin,
        identity: UserIdentity::ed25519_file("unused".into()),
    })
}

fn session(id: &str, daemon: &str) -> SessionEntry {
    SessionEntry {
        name: id.into(),
        session_id: id.into(),
        running: true,
        daemon_id: Some(daemon.into()),
    }
}

fn outstanding(owner: &PaneBrowser, host: &str) {
    owner.connecting.replace(Some(host.into()));
    owner.publish_activity();
}

fn connect(owner: &PaneBrowser, host: &str, ip: &str, entries: Vec<SessionEntry>) {
    outstanding(owner, host);
    owner.complete_connect(host.into(), Ok((endpoint(ip), entries)));
}

fn attached(owner: &PaneBrowser, host: &str) -> Vec<i32> {
    owner
        .view
        .get_connected_hosts()
        .iter()
        .find(|remote| remote.id == host)
        .unwrap()
        .shown
        .iter()
        .collect()
}

#[test]
fn equal_session_ids_route_and_refresh_only_at_their_owner() {
    let owner = browser();
    let a = session("shared", "daemon-a");
    let b = session("shared", "daemon-b");
    connect(&owner, "a", "127.0.0.1", vec![a.clone()]);
    connect(
        &owner,
        "b",
        "127.0.0.2",
        vec![session("other", "daemon-b"), b],
    );
    owner
        .view
        .invoke_toggle_session("a".into(), "shared".into(), true);
    assert_eq!(attached(&owner, "a"), [0]);
    assert!(attached(&owner, "b").is_empty());
    owner
        .view
        .invoke_toggle_session("b".into(), "shared".into(), true);
    assert_eq!(attached(&owner, "b"), [1]);

    owner.refreshing.replace(Some(Refresh::Sessions {
        hosts: VecDeque::from(["a".into()]),
        cached: false,
    }));
    owner.complete_session_refresh(
        "a",
        Ok(vec![
            session("first", "daemon-a"),
            session("second", "daemon-a"),
            a,
        ]),
    );
    assert_eq!(attached(&owner, "a"), [2]);
    assert_eq!(attached(&owner, "b"), [1]);

    owner.back();
    for (host, address) in [("b", "127.0.0.2"), ("a", "127.0.0.1")] {
        owner
            .view
            .invoke_open_session(host.into(), "shared".into(), "".into());
        assert_eq!(owner.view.get_route(), CatalogRoute::OpeningSession);
        assert!(owner.is_selected_remote(host));
        assert_eq!(owner.view.get_catalog_sessions().host.address, address);
        owner.back();
        assert_eq!(owner.view.get_route(), CatalogRoute::Sessions);
        assert!(owner.view.get_catalog_sessions().host.address.is_empty());
    }
    owner.manage_sessions();
    owner.disconnect_remote("a");
    assert_eq!(owner.view.get_connected_hosts().row_count(), 1);
    assert_eq!(attached(&owner, "b"), [1]);
    owner.back();
    owner
        .view
        .invoke_open_session("a".into(), "shared".into(), "".into());
    assert_eq!(owner.view.get_route(), CatalogRoute::Sessions);
    owner
        .view
        .invoke_open_session("b".into(), "shared".into(), "".into());
    assert_eq!(owner.view.get_catalog_sessions().host.address, "127.0.0.2");
    Rc::into_inner(owner).unwrap().shutdown().unwrap();
}

#[test]
fn failed_connect_and_authority_revocation_leave_the_other_visit_intact() {
    let owner = browser();
    connect(
        &owner,
        "b",
        "127.0.0.2",
        vec![session("shared", "daemon-b")],
    );
    owner.toggle_session("b", "shared", true);
    outstanding(&owner, "a");
    owner.complete_connect("a".into(), Err(anyhow::anyhow!("unreachable")));
    assert_eq!(owner.view.get_connected_hosts().row_count(), 1);
    assert_eq!(attached(&owner, "b"), [0]);
    assert!(owner.view.get_connecting_host().is_empty());

    connect(
        &owner,
        "a",
        "127.0.0.1",
        vec![session("shared", "daemon-a")],
    );
    owner.toggle_session("a", "shared", true);
    owner.back();
    owner.open_session("a", "shared", "".into());
    owner.catalog_failed(AuthorityChanged("host key changed").into());
    assert_eq!(owner.view.get_route(), CatalogRoute::Manage);
    assert_eq!(owner.view.get_connected_hosts().row_count(), 1);
    assert!(owner.view.get_catalog_sessions().host.address.is_empty());
    assert_eq!(attached(&owner, "b"), [0]);
    assert!(owner.view.get_active());
    Rc::into_inner(owner).unwrap().shutdown().unwrap();
}

#[test]
fn back_and_deletion_cancel_only_their_work_and_suspend_forgets_every_visit() {
    let owner = browser();
    connect(&owner, "a", "127.0.0.1", vec![]);
    connect(&owner, "b", "127.0.0.2", vec![session("b", "daemon-b")]);
    owner.toggle_session("b", "b", true);
    outstanding(&owner, "c");
    owner.connect("d".into(), || panic!("a second connect was admitted"));
    assert_eq!(owner.view.get_connecting_host(), "c");
    owner.back();
    owner.complete_connect("c".into(), Ok((endpoint("127.0.0.3"), vec![])));
    assert_eq!(owner.view.get_connected_hosts().row_count(), 2);
    assert!(owner.view.get_connecting_host().is_empty());

    owner.manage_sessions();
    outstanding(&owner, "c");
    owner.invalidate_remote("a");
    assert_eq!(owner.view.get_connecting_host(), "c");
    assert_eq!(attached(&owner, "b"), [0]);
    owner.invalidate_remote("c");
    owner.complete_connect("c".into(), Ok((endpoint("127.0.0.3"), vec![])));
    assert_eq!(owner.view.get_connected_hosts().row_count(), 1);

    connect(&owner, "a", "127.0.0.1", vec![]);
    outstanding(&owner, "c");
    owner.suspend();
    owner.complete_connect("c".into(), Ok((endpoint("127.0.0.3"), vec![])));
    assert_eq!(owner.view.get_connected_hosts().row_count(), 0);
    assert!(owner.view.get_connecting_host().is_empty());
    assert!(!owner.view.get_active());
    Rc::into_inner(owner).unwrap().shutdown().unwrap();
}
