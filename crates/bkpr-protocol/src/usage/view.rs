use super::{AccountUsage, UsageObservation, UsageSource, UsageWindow};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// One complete daemon-curated session revision. References never cross revisions.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageView {
    /// Opaque service incarnation; a new value replaces the client baseline.
    pub instance_id: String,
    /// Monotonic revision within this incarnation.
    pub revision: u64,
    /// Original live native payloads, including independent version requirements.
    pub sources: Arc<[Arc<UsageSource>]>,
    /// Exact account anchors in canonical order, for stable per-account presentation.
    pub accounts: Vec<UsageReportRef>,
    /// Source-aligned lists of account indices eligible for focus emphasis.
    pub focus: Vec<Vec<u16>>,
    /// Ordered provider sections. On an equal-cursor reply all lists are empty.
    pub providers: Vec<UsageProvider>,
}

/// An original account observation in this revision.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct UsageReportRef(
    /// Source index in `UsageView::sources`.
    pub u16,
    /// Account index within the source's native report.
    pub u8,
);

/// An original window selected by the daemon without copying its payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageWindowRef(
    /// Exact supplying report.
    pub UsageReportRef,
    /// Window index within the report's available observation.
    pub u8,
);

/// What is known about the identity behind a presentation group.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageGroupKind {
    /// A native provider account ID is known.
    Account,
    /// A Claude local configuration profile is known, not its provider account.
    LocalProfile,
    /// Account identity is not known, even if equivalent reports are displayed together.
    Unverified,
}

impl UsageGroupKind {
    /// Describe the native identity evidence attached to an original observation.
    pub fn from_account(harness: crate::HarnessKind, account: &super::UsageAccount) -> Self {
        if account.account_id.is_some() {
            Self::Account
        } else if account.claude_profile_id(harness).is_some() {
            Self::LocalProfile
        } else {
            Self::Unverified
        }
    }
}

/// One provider section, in the same canonical order for all clients.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageProvider {
    /// More than one exact account anchor needs visual disambiguation.
    pub multiple_accounts: bool,
    /// Compact account/display groups, in canonical order.
    pub summary: Vec<UsageSummary>,
    /// Original observations, organized into ordered detail cohorts.
    pub details: Vec<UsageDetail>,
}

/// A daemon-selected Summary group; display equivalence is not account equality.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageSummary {
    /// Scope of known identity.
    pub kind: UsageGroupKind,
    /// Indices of its exact account anchors in `UsageView::accounts`.
    pub accounts: Vec<u16>,
    /// Every original contributing observation, ordered by reference; no synthetic report is created.
    pub reports: Vec<UsageReportRef>,
    /// Preferred original observation for this group's label and availability.
    pub selected: UsageReportRef,
    /// Exact selected sample for each independently displayed window, ordered by native ID.
    pub windows: Vec<UsageWindowRef>,
    /// Number of distinct reporting launches in this group.
    pub agents: u16,
}

/// Equivalent detail presentation with all original observations still addressable.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageDetail {
    /// Indices of exact account anchors in `UsageView::accounts`.
    pub accounts: Vec<u16>,
    /// Every original observation, in canonical order; first supplies displayed values.
    pub reports: Vec<UsageReportRef>,
    /// Number of distinct reporting launches in this group.
    pub agents: u16,
    /// Oldest window sample time (zero for unknown), or observation time without windows.
    pub oldest_at_ms: u64,
}

impl UsageView {
    /// Validate native inputs and revision-local links before exposing decoded metadata to a renderer.
    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.instance_id.is_empty() && self.revision != 0,
            "usage revision omitted its identity"
        );
        ensure!(
            self.focus.len() == self.sources.len(),
            "usage focus sources do not match revision"
        );
        for source in self.sources.iter() {
            ensure!(source.live, "curated usage contains a retired source");
            source.report.validate()?;
        }
        let report_exists = |UsageReportRef(source, account)| {
            self.sources
                .get(usize::from(source))
                .is_some_and(|source| usize::from(account) < source.report.accounts.len())
        };
        let account_exists = |index: &u16| usize::from(*index) < self.accounts.len();
        ensure!(
            self.accounts.iter().copied().all(report_exists),
            "invalid usage account anchor"
        );
        ensure!(
            self.focus.iter().flatten().all(account_exists),
            "invalid usage focus account"
        );
        for provider in &self.providers {
            ensure!(
                !provider.summary.is_empty() && !provider.details.is_empty(),
                "empty usage provider section"
            );
            for group in &provider.summary {
                ensure!(
                    !group.accounts.is_empty() && group.accounts.iter().all(account_exists),
                    "invalid usage summary accounts"
                );
                ensure!(
                    group.agents != 0
                        && group.reports.windows(2).all(|pair| pair[0] < pair[1])
                        && group.reports.iter().copied().all(report_exists)
                        && group.reports.binary_search(&group.selected).is_ok(),
                    "invalid usage summary reports"
                );
                for &UsageWindowRef(report, index) in &group.windows {
                    ensure!(
                        group.reports.binary_search(&report).is_ok(),
                        "usage window is not from its summary group"
                    );
                    let (_, observation) = self.report(report);
                    ensure!(
                        matches!(&observation.observation, UsageObservation::Available { windows, .. } if usize::from(index) < windows.len()),
                        "invalid usage window reference"
                    );
                }
            }
            for detail in &provider.details {
                ensure!(
                    !detail.accounts.is_empty() && detail.accounts.iter().all(account_exists),
                    "invalid usage detail accounts"
                );
                ensure!(
                    detail.agents != 0
                        && !detail.reports.is_empty()
                        && detail.reports.iter().copied().all(report_exists),
                    "invalid usage detail reports"
                );
            }
        }
        Ok(())
    }

    /// Borrow the exact original account observation and its source. Panics on an invalid reference.
    pub fn report(
        &self,
        UsageReportRef(source, account): UsageReportRef,
    ) -> (&UsageSource, &AccountUsage) {
        let source = &self.sources[usize::from(source)];
        (source, &source.report.accounts[usize::from(account)])
    }

    /// Borrow the exact original window and its provenance. Panics on an invalid reference.
    pub fn window(
        &self,
        UsageWindowRef(reference, window): UsageWindowRef,
    ) -> (&UsageSource, &AccountUsage, &UsageWindow) {
        let (source, account) = self.report(reference);
        let UsageObservation::Available { windows, .. } = &account.observation else {
            unreachable!("usage window reference must point to an available report")
        };
        (source, account, &windows[usize::from(window)])
    }
}
