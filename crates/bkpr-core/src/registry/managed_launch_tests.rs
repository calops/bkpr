use super::*;
use bkpr_protocol::{ManagedHarnessCatalog, ManagedLaunchRejection};
use std::ffi::OsStr;

/// A host with a recording `bkpr` and a private harness directory as its only PATH.
struct Host {
    fixture: Fixture,
    bkpr: PathBuf,
    cwd: PathBuf,
}
impl Host {
    fn new() -> Self {
        let fixture = Fixture::new();
        let root = fixture._root.path().canonicalize().unwrap();
        let cwd = root.join("project");
        fs::create_dir_all(cwd.join("bin")).unwrap();
        let bkpr = root.join("host-bkpr");
        script(&bkpr, "#!/bin/sh\nprintf '%s ' \"$@\" > args\nread -r _\n");
        fixture
            .registry
            .configure_harnesses(&root.join("owned.sock"), &bkpr)
            .unwrap();
        fixture
            .registry
            .configure_spawn_defaults(SpawnDefaults {
                argv: vec!["/bin/sh".into()],
                cwd: cwd.clone(),
                home: root.join("home"),
                isolated_environment: true,
                shell: None,
            })
            .unwrap();
        let host = Self { fixture, bkpr, cwd };
        host.search(OsStr::new("bin"));
        host
    }
    fn search(&self, path: &OsStr) {
        self.fixture
            .registry
            .inner
            .spawn_environment
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .path = path.to_owned();
    }
    fn install(&self, name: &str) -> PathBuf {
        let path = self.cwd.join("bin").join(name);
        script(&path, "#!/bin/sh\necho probed > \"$0.probed\"\n");
        path
    }
    fn catalog(&self) -> Vec<HarnessKind> {
        let value = send(&self.fixture.registry, Operation::ManagedHarnesses);
        serde_json::from_value::<ManagedHarnessCatalog>(value)
            .unwrap()
            .managed_harnesses
    }
    fn launch(&self, workspace: &str, revision: u64, kind: HarnessKind) -> Result<Value> {
        self.fixture
            .registry
            .request(Request::new(Operation::ManagedWindowCreate {
                workspace_id: workspace.into(),
                expected_revision: revision,
                kind,
                size: size(91),
            }))?
            .into_json()
    }
    fn refusal(&self, workspace: &str, revision: u64, kind: HarnessKind) -> ManagedLaunchRejection {
        let before = json!(self.fixture.registry.snapshot().unwrap());
        let error = self.launch(workspace, revision, kind).unwrap_err();
        let reason = error
            .downcast_ref::<ManagedLaunchRefused>()
            .unwrap_or_else(|| panic!("untyped refusal: {error:#}"))
            .0;
        assert_eq!(json!(self.fixture.registry.snapshot().unwrap()), before);
        assert!(!self.cwd.join("args").exists(), "a refused launch ran bkpr");
        reason
    }
}
fn script(path: &Path, text: &str) {
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn catalog_follows_host_installs_without_running_or_substituting_them() {
    let host = Host::new();
    assert_eq!(host.catalog(), []);
    let omp = host.install("omp");
    let claude = host.install("claude");
    // Unmanaged families, aliases, Bkpr itself and nonexecutables are not choices.
    host.install("aider");
    host.install("opencode2");
    std::os::unix::fs::symlink(&host.bkpr, host.cwd.join("bin/codex")).unwrap();
    fs::write(host.cwd.join("bin/pi"), "not executable").unwrap();
    assert_eq!(host.catalog(), [HarnessKind::Claude, HarnessKind::Omp]);
    for probed in ["omp.probed", "claude.probed"] {
        assert!(!host.cwd.join("bin").join(probed).exists());
    }
    fs::remove_file(claude).unwrap();
    assert_eq!(host.catalog(), [HarnessKind::Omp]);
    fs::remove_file(omp).unwrap();
    assert_eq!(host.catalog(), []);
}

#[test]
fn launch_runs_the_exact_harness_with_host_defaults_and_returns_its_pane() {
    let host = Host::new();
    host.install("omp");
    host.install("claude");
    let workspace = create(&host.fixture.registry, "agents");
    let receipt = host.launch(&workspace, 1, HarnessKind::Omp).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while fs::read_to_string(host.cwd.join("args")).unwrap_or_default() != "run omp " {
        assert!(
            Instant::now() < deadline,
            "the managed command never ran exactly"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(receipt["workspace_id"], workspace.as_str());
    let registry = host.fixture.registry.snapshot().unwrap();
    let pane = registry
        .panes
        .iter()
        .find(|pane| receipt["pane_id"] == pane.id.as_str())
        .unwrap();
    assert_eq!(pane.cwd, host.cwd);
    assert_eq!(pane.workspace_id.as_ref(), Some(&workspace));
    assert_eq!(receipt["window_id"].as_str(), pane.window_id.as_deref());
}

#[test]
fn refusals_are_typed_and_start_nothing() {
    use ManagedLaunchRejection::*;
    let host = Host::new();
    let claude = host.install("claude");
    host.install("omp");
    host.install("aider");
    let workspace = create(&host.fixture.registry, "agents");
    assert_eq!(host.catalog(), [HarnessKind::Claude, HarnessKind::Omp]);
    // Chosen from a list that is now stale; the installed Omp is not a fallback.
    fs::remove_file(claude).unwrap();
    assert_eq!(
        host.refusal(&workspace, 1, HarnessKind::Claude),
        HarnessUnavailable
    );
    assert_eq!(
        host.refusal(&workspace, 1, HarnessKind::Aider),
        HarnessUnavailable
    );
    assert_eq!(
        host.refusal(&workspace, 7, HarnessKind::Omp),
        WorkspaceChanged
    );
    assert_eq!(
        host.refusal("missing", 1, HarnessKind::Omp),
        WorkspaceChanged
    );
    let state = &host.fixture.registry.inner.state;
    state
        .lock()
        .unwrap()
        .spawn_workspaces
        .insert(workspace.clone());
    assert_eq!(
        host.refusal(&workspace, 1, HarnessKind::Omp),
        WorkspaceChanged
    );
    state.lock().unwrap().spawn_workspaces.clear();
    // Without its own bkpr the host can't tell what is available.
    let moved = host.bkpr.with_extension("moved");
    fs::rename(&host.bkpr, &moved).unwrap();
    let listing = || {
        host.fixture
            .registry
            .request(Request::new(Operation::ManagedHarnesses))
    };
    assert!(listing().is_err());
    assert_eq!(host.refusal(&workspace, 1, HarnessKind::Omp), NotStarted);
    fs::rename(&moved, &host.bkpr).unwrap();
    fs::set_permissions(&host.bkpr, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(listing().is_err());
    assert_eq!(host.refusal(&workspace, 1, HarnessKind::Omp), NotStarted);
    fs::set_permissions(&host.bkpr, fs::Permissions::from_mode(0o700)).unwrap();
    let unconfigured = Fixture::new();
    let error = unconfigured
        .registry
        .request(Request::new(Operation::ManagedWindowCreate {
            workspace_id: workspace.clone(),
            expected_revision: 1,
            kind: HarnessKind::Omp,
            size: size(80),
        }))
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<ManagedLaunchRefused>().unwrap().0,
        NotStarted
    );
    // A refused attempt leaves the workspace usable at the same revision.
    host.launch(&workspace, 1, HarnessKind::Omp).unwrap();
}

#[test]
fn a_failure_after_exec_is_not_reported_as_unstarted() {
    let host = Host::new();
    host.install("omp");
    let workspace = create(&host.fixture.registry, "agents");
    let registry = Arc::downgrade(&host.fixture.registry.inner);
    *host.fixture.registry.inner.spawn_started.lock().unwrap() = Some(Arc::new(move |_| {
        registry.upgrade().unwrap().state.lock().unwrap().closing = true;
    }));
    let error = host.launch(&workspace, 1, HarnessKind::Omp).unwrap_err();
    host.fixture.registry.inner.state.lock().unwrap().closing = false;
    assert!(error.is::<SessionClosing>(), "{error:#}");
    assert!(error.downcast_ref::<ManagedLaunchRefused>().is_none());
}
