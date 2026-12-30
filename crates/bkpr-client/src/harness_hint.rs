//! Once-per-launch guidance for recognized harnesses running outside managed launches.
use bkpr_protocol::{HarnessKind, PaneInfo, PaneStatus};
use std::{
    collections::{HashSet, VecDeque},
    time::Duration,
};

/// Visible lifetime of a hint card; dismissal suppresses the launch, while expiry
/// only suppresses launches that reached complete presentation.
pub(crate) const HINT_LIFETIME: Duration = Duration::from_secs(12);
const MAX_RETIRED_LAUNCHES: usize = 256;

/// Identity of one recognized harness execution within a pane.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct LaunchKey {
    pane_id: String,
    pid: u32,
    birth: String,
}

/// Launch hint prepared before user-visible text is formatted.
pub(crate) struct Hint {
    /// Launch identity used to show the hint at most once.
    pub(crate) key: LaunchKey,
    kind: HarnessKind,
    launch_selector: Option<String>,
    durable_integration: Option<bool>,
}

impl Hint {
    /// Format guidance naming the applicable commands; the shared toast boundary
    /// bounds and sanitizes it before presentation.
    pub(crate) fn message(&self) -> String {
        let command = self
            .launch_selector
            .as_deref()
            .unwrap_or(self.kind.as_str());
        let name = self.kind.display_name();
        if self.durable_integration == Some(false) {
            format!(
                "{name} is running outside a managed launch. Run 'bkpr run {command}'; install: 'bkpr install {}'.",
                self.kind.as_str()
            )
        } else {
            format!(
                "{name} is running outside a managed launch. Run 'bkpr run {command}' to connect."
            )
        }
    }

    /// Format minimal wording for viewports where full guidance cannot fit; the
    /// shared toast boundary bounds and sanitizes it before presentation.
    pub(crate) fn compact_message(&self) -> String {
        let command = self
            .launch_selector
            .as_deref()
            .unwrap_or(self.kind.as_str());
        format!("bkpr run {command}")
    }
}

/// Derive a hint for a managed harness recognized without an associated launch.
pub(crate) fn for_pane(pane: &PaneInfo) -> Option<Hint> {
    if pane.status != PaneStatus::Running {
        return None;
    }
    let harness = pane.harness.as_ref()?;
    if !harness.integration_resolved || !harness.kind.is_managed() || harness.managed.is_some() {
        return None;
    }
    Some(Hint {
        key: LaunchKey {
            pane_id: pane.id.clone(),
            pid: harness.pid,
            birth: harness.birth.clone(),
        },
        kind: harness.kind,
        launch_selector: harness.launch_selector.clone(),
        durable_integration: harness.durable_integration,
    })
}

/// Per-session first-presentation memory. Active launches are retained; retired launches are bounded.
#[derive(Default)]
pub(crate) struct Seen {
    active: HashSet<LaunchKey>,
    retired: VecDeque<LaunchKey>,
}

impl Seen {
    /// Whether this launch has already received a retained hint.
    pub(crate) fn contains(&self, key: &LaunchKey) -> bool {
        self.active.contains(key) || self.retired.contains(key)
    }

    /// Move no-longer-live launches to bounded retired memory and restore returning live keys.
    pub(crate) fn reconcile(&mut self, live: &HashSet<LaunchKey>) {
        let mut returning = Vec::new();
        self.retired.retain(|key| {
            if live.contains(key) {
                returning.push(key.clone());
                false
            } else {
                true
            }
        });
        for key in returning {
            self.active.insert(key);
        }
        let mut retired = Vec::new();
        self.active.retain(|key| {
            if live.contains(key) {
                true
            } else {
                retired.push(key.clone());
                false
            }
        });
        for key in retired {
            if self.retired.contains(&key) {
                continue;
            }
            if self.retired.len() == MAX_RETIRED_LAUNCHES {
                self.retired.pop_front();
            }
            self.retired.push_back(key);
        }
    }

    /// Record one launch once its hint reached complete presentation or was explicitly
    /// dismissed, including dismissal before presentation.
    pub(crate) fn mark_presented(&mut self, key: LaunchKey) {
        if let Some(index) = self.retired.iter().position(|existing| existing == &key) {
            self.retired.remove(index);
        }
        self.active.insert(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bkpr_protocol::{HarnessInfo, HarnessKind};
    use std::path::PathBuf;

    fn pane(kind: HarnessKind, pid: u32, birth: &str) -> PaneInfo {
        PaneInfo {
            id: "pane-a".into(),
            workspace_id: Some("workspace".into()),
            window_id: Some("window".into()),
            title: "shell".into(),
            status: PaneStatus::Running,
            exit_code: None,
            cwd: "/work".into(),
            foreground_cwd: Some("/work".into()),
            harness: Some(HarnessInfo {
                kind,
                pid,
                birth: birth.into(),
                cwd: "/work".into(),
                managed: None,
                launch_selector: None,
                durable_integration: Some(false),
                integration_resolved: true,
            }),
            harness_status: None,
            harness_status_changed_at_ms: None,
            project: None,
            home: PathBuf::from("/home/fixture"),
            isolated_environment: true,
        }
    }

    #[test]
    fn managed_unmanaged_launches_name_run_and_missing_install_guidance() {
        let missing = for_pane(&pane(HarnessKind::Claude, 41, "birth-a")).unwrap();
        let missing = missing.message();
        assert!(missing.contains("bkpr run claude"));
        assert!(missing.contains("bkpr install claude"));

        let mut installed = pane(HarnessKind::Omp, 42, "birth-b");
        installed.harness.as_mut().unwrap().durable_integration = Some(true);
        installed.harness.as_mut().unwrap().launch_selector = Some("omp".into());
        let hint = for_pane(&installed).unwrap();
        assert_eq!(hint.compact_message(), "bkpr run omp");
        let present = hint.message();
        assert!(present.contains("bkpr run omp"));
        assert!(!present.contains("bkpr install"));

        let mut alias = pane(HarnessKind::Opencode, 43, "birth-c");
        alias.harness.as_mut().unwrap().launch_selector = Some("opencode2".into());
        alias.harness.as_mut().unwrap().durable_integration = None;
        let alias = for_pane(&alias).unwrap().message();
        assert!(alias.contains("bkpr run opencode2"));
        assert!(!alias.contains("bkpr install"));
    }

    #[test]
    fn only_running_unmanaged_managed_kinds_get_a_hint() {
        let mut managed = pane(HarnessKind::Claude, 41, "birth");
        managed.harness.as_mut().unwrap().managed = Some(bkpr_protocol::ManagedHarness {
            launch_id: "launch".into(),
            conversation: None,
            error: None,
            first_prompt_submitted_at_ms: None,
            model: None,
        });
        assert!(for_pane(&managed).is_none());

        assert!(for_pane(&pane(HarnessKind::Cursor, 41, "birth")).is_none());

        let mut stopped = pane(HarnessKind::Claude, 41, "birth");
        stopped.status = PaneStatus::Exited;
        assert!(for_pane(&stopped).is_none());

        let mut pending = pane(HarnessKind::Claude, 41, "pending");
        pending.harness.as_mut().unwrap().durable_integration = None;
        pending.harness.as_mut().unwrap().integration_resolved = false;
        assert!(for_pane(&pending).is_none());
        pending.harness.as_mut().unwrap().integration_resolved = true;
        let settled = for_pane(&pending).unwrap().message();
        assert!(settled.contains("bkpr run claude"));
        assert!(!settled.contains("bkpr install"));
    }

    #[test]
    fn active_launches_are_retained_while_retired_memory_is_bounded() {
        let mut seen = Seen::default();
        let key = for_pane(&pane(HarnessKind::Claude, 41, "birth"))
            .unwrap()
            .key;
        let mut live = HashSet::from([key.clone()]);
        seen.reconcile(&live);
        assert!(!seen.contains(&key));
        seen.mark_presented(key.clone());
        assert!(seen.contains(&key));
        let absent = HashSet::new();
        seen.reconcile(&absent);
        assert!(seen.retired.contains(&key));
        live.insert(key.clone());
        seen.reconcile(&live);
        assert!(seen.active.contains(&key));
        assert!(!seen.retired.contains(&key));

        for index in 0..MAX_RETIRED_LAUNCHES + 10 {
            let retired = LaunchKey {
                pane_id: "pane".into(),
                pid: index as u32 + 1000,
                birth: format!("b-{index}"),
            };
            seen.mark_presented(retired.clone());
            live.clear();
            live.insert(key.clone());
            seen.reconcile(&live);
            assert!(seen.contains(&key), "live launch was forgotten");
        }
        assert_eq!(seen.retired.len(), MAX_RETIRED_LAUNCHES);
        assert_eq!(seen.active, HashSet::from([key]));
    }
}
