//! Ephemeral launch authority carried through native command admission.
use crate::harness_process;
use crate::harness_process::Process;
use anyhow::{Context, Result, ensure};
use bkpr_unix::ExitWitness;
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, Ordering},
};

#[derive(Clone, Default)]
pub(crate) struct ControlLease(Arc<Authority>);
struct Authority {
    active: AtomicBool,
    owners: OnceLock<std::result::Result<Owners, String>>,
}
impl Default for Authority {
    fn default() -> Self {
        Self {
            active: AtomicBool::new(true),
            owners: OnceLock::new(),
        }
    }
}
struct Owners {
    source: ProcessLifetime,
    pane: Option<ProcessLifetime>,
}
impl ControlLease {
    pub(crate) fn bind(&self, source: &Process, pane: &Process) -> Result<()> {
        ensure!(self.is_valid(), "control launch already ended");
        let owners = self.0.owners.get_or_init(|| {
            (|| -> Result<Owners> {
                let source_owner = ProcessLifetime::observe(source)?;
                let pane_owner = if source.pid == pane.pid && source.identity == pane.identity {
                    None
                } else {
                    Some(ProcessLifetime::observe(pane)?)
                };
                Ok(Owners {
                    source: source_owner,
                    pane: pane_owner,
                })
            })()
            .map_err(|error| format!("{error:#}"))
        });
        owners
            .as_ref()
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        self.ensure_active()
    }
    /// An in-memory fence for registry critical sections, not a liveness proof.
    pub(crate) fn is_valid(&self) -> bool {
        self.0.active.load(Ordering::Acquire)
    }
    pub(crate) fn revoke(&self) {
        self.0.active.store(false, Ordering::Release);
    }
    pub(crate) fn same_authority(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
    /// Like the native client-owner check, this polls retained kernel lifetime
    /// descriptors without walking procfs, ancestry, or any registry state.
    pub(crate) fn ensure_active(&self) -> Result<()> {
        ensure!(
            self.is_valid(),
            "control launch ended before input acceptance"
        );
        let owners = self
            .0
            .owners
            .get()
            .context("control lease has not been bound")?
            .as_ref()
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        if !owners.source.is_alive() || owners.pane.as_ref().is_some_and(|pane| !pane.is_alive()) {
            self.revoke();
        }
        ensure!(
            self.is_valid(),
            "control launch exited or ended before input acceptance"
        );
        Ok(())
    }
}

/// Retains the exit of one process, checked by birth. Open it off the registry locks;
/// liveness checks only poll the retained descriptor.
pub(crate) struct ProcessLifetime(ExitWitness);
impl ProcessLifetime {
    /// Retain a kernel exit witness for the expected process birth.
    pub(crate) fn observe(expected: &Process) -> Result<Self> {
        let exit = ExitWitness::observe(expected.pid).context("observing control launch exit")?;
        let current = harness_process::process(expected.pid)?.context("control launch exited")?;
        ensure!(
            current.identity == expected.identity,
            "control launch birth changed"
        );
        ensure!(
            exit.is_alive(),
            "control launch exited during authorization"
        );
        Ok(Self(exit))
    }
    /// Check whether the original process is still alive without process scans.
    pub(crate) fn is_alive(&self) -> bool {
        self.0.is_alive()
    }
}
