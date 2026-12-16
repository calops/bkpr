//! Once-per-launch guidance for recognized harnesses running outside managed launches.
use bkpr_protocol::{PaneInfo, PaneStatus};
use std::{
    collections::{HashSet, VecDeque},
    time::Duration,
};

/// Visible lifetime of a launch hint; dismissal or expiry never re-enables it.
pub(crate) const HINT_LIFETIME: Duration = Duration::from_secs(12);
const MAX_REMEMBERED_LAUNCHES: usize = 256;

/// Identity of one recognized harness execution within a pane.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct LaunchKey {
    pane_id: String,
    pid: u32,
    birth: String,
}

/// Launch hint ready for presentation through the shared toast component.
pub(crate) struct Hint {
    /// Launch identity used to show the hint at most once.
    pub(crate) key: LaunchKey,
    /// Bounded, control-safe user guidance naming the applicable commands.
    pub(crate) message: String,
}

/// Derive a hint for a managed harness recognized without an associated launch.
pub(crate) fn for_pane(pane: &PaneInfo) -> Option<Hint> {
    if pane.status != PaneStatus::Running {
        return None;
    }
    let harness = pane.harness.as_ref()?;
    let kind = harness.kind;
    if !kind.is_managed() || harness.managed.is_some() {
        return None;
    }
    let command = kind.as_str();
    let name = kind.display_name();
    let message = if harness.durable_integration {
        format!(
            "{name} is running outside a managed launch. Launch it with 'bkpr run {command}' to connect it to Bkpr."
        )
    } else {
        format!(
            "{name} is running outside a managed launch. Launch it with 'bkpr run {command}' to connect it to Bkpr; run 'bkpr install {command}' to install its durable integration."
        )
    };
    Some(Hint {
        key: LaunchKey {
            pane_id: pane.id.clone(),
            pid: harness.pid,
            birth: harness.birth.clone(),
        },
        message,
    })
}

/// Bounded first-presentation memory; later status changes never repeat a launch hint.
#[derive(Default)]
pub(crate) struct Seen {
    order: VecDeque<LaunchKey>,
    keys: HashSet<LaunchKey>,
}

impl Seen {
    /// Record one launch's first presentation, returning whether it should be shown.
    pub(crate) fn first_presentation(&mut self, key: LaunchKey) -> bool {
        if self.keys.contains(&key) {
            return false;
        }
        if self.order.len() == MAX_REMEMBERED_LAUNCHES
            && let Some(oldest) = self.order.pop_front()
        {
            self.keys.remove(&oldest);
        }
        self.keys.insert(key.clone());
        self.order.push_back(key);
        true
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
                durable_integration: false,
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
        assert!(missing.message.contains("bkpr run claude"));
        assert!(missing.message.contains("bkpr install claude"));

        let mut installed = pane(HarnessKind::Omp, 42, "birth-b");
        installed.harness.as_mut().unwrap().durable_integration = true;
        let present = for_pane(&installed).unwrap();
        assert!(present.message.contains("bkpr run omp"));
        assert!(!present.message.contains("bkpr install"));
    }

    #[test]
    fn only_running_unmanaged_managed_kinds_get_a_hint() {
        let mut managed = pane(HarnessKind::Claude, 41, "birth");
        managed.harness.as_mut().unwrap().managed = Some(bkpr_protocol::ManagedHarness {
            launch_id: "launch".into(),
            conversation: None,
            error: None,
            first_prompt_submitted_at_ms: None,
        });
        assert!(for_pane(&managed).is_none());

        assert!(for_pane(&pane(HarnessKind::Cursor, 41, "birth")).is_none());

        let mut stopped = pane(HarnessKind::Claude, 41, "birth");
        stopped.status = PaneStatus::Exited;
        assert!(for_pane(&stopped).is_none());
    }

    #[test]
    fn hint_is_once_per_launch_identity_with_bounded_memory() {
        let mut seen = Seen::default();
        let key = for_pane(&pane(HarnessKind::Claude, 41, "birth"))
            .unwrap()
            .key;
        assert!(seen.first_presentation(key.clone()));
        assert!(!seen.first_presentation(key.clone()));

        let new_launch = for_pane(&pane(HarnessKind::Claude, 41, "reborn"))
            .unwrap()
            .key;
        assert!(seen.first_presentation(new_launch.clone()));
        assert!(!seen.first_presentation(new_launch));

        for index in 0..MAX_REMEMBERED_LAUNCHES {
            let key = LaunchKey {
                pane_id: "pane".into(),
                pid: index as u32 + 1000,
                birth: format!("b-{index}"),
            };
            assert!(seen.first_presentation(key));
        }
        assert_eq!(seen.keys.len(), MAX_REMEMBERED_LAUNCHES);
        assert_eq!(seen.order.len(), MAX_REMEMBERED_LAUNCHES);
    }
}
