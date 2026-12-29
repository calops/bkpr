//! Managed harness availability and launch, resolved entirely on the owning host.
use super::*;
use bkpr_protocol::harness_executable::{is_executable, resolve_on_path};
use bkpr_protocol::{ManagedHarnessCatalog, ManagedLaunchRejection, SpawnDefaults};

/// A managed launch refused before any process started; its source says why.
#[derive(Debug)]
pub(crate) struct ManagedLaunchRefused(pub(crate) ManagedLaunchRejection);
impl std::fmt::Display for ManagedLaunchRefused {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("the agent was not started")
    }
}
impl std::error::Error for ManagedLaunchRefused {}

/// The host inputs shared by the catalog and the launch.
struct Host {
    environment: crate::harness::SpawnEnvironment,
    defaults: SpawnDefaults,
    bkpr: [fs::Metadata; 1],
}
impl Host {
    /// Filesystem lookup only; callers hold no registry lock.
    fn resolve(&self, kind: HarnessKind) -> Result<PathBuf> {
        resolve_on_path(
            kind.as_str(),
            &self.environment.path,
            &self.defaults.cwd,
            &self.bkpr,
        )
    }
}

impl Registry {
    fn managed_host(&self) -> Result<Host> {
        let environment = self
            .inner
            .spawn_environment
            .lock()
            .unwrap()
            .clone()
            .context("managed harnesses are not configured")?;
        let defaults = self
            .inner
            .spawn_defaults
            .get()
            .cloned()
            .context("the session has no spawn defaults")?;
        let bkpr = fs::metadata(&environment.executable)
            .context("the host's bkpr executable is unavailable")?;
        ensure!(
            is_executable(&environment.executable, &bkpr),
            "the host's bkpr is not executable"
        );
        Ok(Host {
            environment,
            defaults,
            bkpr: [bkpr],
        })
    }
    pub(super) fn managed_harnesses(&self) -> Result<Value> {
        let host = self.managed_host()?;
        Ok(serde_json::to_value(ManagedHarnessCatalog {
            managed_harnesses: HarnessKind::MANAGED
                .into_iter()
                .filter(|kind| host.resolve(*kind).is_ok())
                .collect(),
        })?)
    }
    pub(super) fn launch_managed_window(
        &self,
        workspace_id: String,
        expected_revision: u64,
        kind: HarnessKind,
        size: Size,
    ) -> Result<Value> {
        let refused =
            |reason| move |error: anyhow::Error| error.context(ManagedLaunchRefused(reason));
        let host = self
            .managed_host()
            .map_err(refused(ManagedLaunchRejection::NotStarted))?;
        ensure!(
            kind.is_managed(),
            anyhow::anyhow!("{} has no managed integration", kind.as_str()).context(
                ManagedLaunchRefused(ManagedLaunchRejection::HarnessUnavailable)
            )
        );
        host.resolve(kind)
            .map_err(refused(ManagedLaunchRejection::HarnessUnavailable))?;
        let executable = host
            .environment
            .executable
            .to_str()
            .context("configured bkpr executable is not UTF-8")
            .map_err(refused(ManagedLaunchRejection::NotStarted))?;
        let mut started = false;
        self.spawn_batch(
            SpawnTarget::CreateWindow {
                workspace_id,
                window_id: Uuid::new_v4().to_string(),
                expected_revision,
                name: None,
            },
            vec![PaneSpawnEntry {
                reference: "pane".into(),
                spec: PaneSpawnSpec {
                    argv: vec![executable.into(), "run".into(), kind.as_str().into()],
                    cwd: host.defaults.cwd,
                    home: host.defaults.home,
                    isolated_environment: host.defaults.isolated_environment,
                    title: None,
                    size,
                },
            }],
            None,
            None,
            false,
            None,
            &mut started,
        )
        .map_err(|error| {
            if started {
                return error;
            }
            let reason = if error.is::<WorkspaceConflict>() || error.is::<RegistryBusy>() {
                ManagedLaunchRejection::WorkspaceChanged
            } else {
                ManagedLaunchRejection::NotStarted
            };
            refused(reason)(error)
        })
    }
}
