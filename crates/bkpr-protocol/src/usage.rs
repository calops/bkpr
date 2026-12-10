//! Passive provider-account allowances, independent of harness status and terminal content.
use serde::{Deserialize, Serialize};

/// Maximum account observations accepted from one live harness launch.
pub const MAX_ACCOUNTS: usize = 32;
/// Maximum independent allowance windows accepted per account.
pub const MAX_WINDOWS: usize = 64;
/// Maximum wait for a usage revision change.
pub const MAX_WAIT_MS: u32 = 5000;

/// Native provider/account identity. Unknown accounts stay source-qualified.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageAccount {
    /// Stable provider identifier, shared across harnesses identifying the same provider.
    pub provider_id: String,
    /// User-facing provider name.
    pub provider_name: String,
    /// Opaque native account identity, never an access token or cookie.
    pub account_id: Option<String>,
    /// Optional user-facing label; clients omit it unless accounts need disambiguation.
    pub account_label: Option<String>,
    /// Opaque native observation identity, scoped to this launch and provider; never a secret.
    #[serde(default)]
    pub local_id: Option<String>,
}

/// One independently measured native allowance window or bucket.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageWindow {
    /// Stable window identity within this provider account.
    pub id: String,
    /// Native label such as five-hour, weekly or model-specific allowance.
    pub label: String,
    /// Reported measurement unit, independent of the window name.
    pub unit: UsageUnit,
    /// Used amount, absent when not reported.
    pub used: Option<f64>,
    /// Remaining amount, including native overage/debt; absent when not reported.
    pub remaining: Option<f64>,
    /// Total allowance, absent when not reported.
    pub limit: Option<f64>,
    /// Native reset instant in Unix milliseconds, absent when unknown.
    pub resets_at_ms: Option<u64>,
    /// Native window duration, absent for non-temporal buckets.
    pub duration_seconds: Option<u64>,
}

/// Native usage unit; no variant implies a reset period.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum UsageUnit {
    /// Relative allowance, with amounts expressed from zero to one.
    Fraction {},
    /// Token count.
    Tokens {},
    /// Request count.
    Requests {},
    /// Credit count.
    Credits {},
    /// Monetary allowance.
    Currency {
        /// Native currency identifier.
        code: String,
    },
    /// Other reported unit, retained without interpreting its scale.
    Other {
        /// User-facing native unit.
        label: String,
    },
}

/// Native report state; unavailable never implies zero usage.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum UsageObservation {
    /// Native allowances, including every independently reported bucket.
    Available {
        /// Native source timestamp in Unix milliseconds, if supplied.
        source_at_ms: Option<u64>,
        /// Independent allowances.
        windows: Vec<UsageWindow>,
    },
    /// Native source cannot currently supply allowance data.
    Unavailable {
        /// Safe explanation without credentials or raw response bodies.
        reason: String,
    },
}

/// Account observation belonging to one full native source snapshot.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountUsage {
    /// Exact provider/account identity.
    pub account: UsageAccount,
    /// Collector receipt time in Unix milliseconds; selection changes preserve it.
    pub observed_at_ms: u64,
    /// Known usage or honest unavailability.
    pub observation: UsageObservation,
}

/// Effective native provider/account selection, independent of semantic harness status.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageSelection {
    /// Native provider identity.
    pub provider_id: String,
    /// Native account identity, if known.
    pub account_id: Option<String>,
    /// Exact native source-local identity when the account isn't known.
    #[serde(default)]
    pub local_id: Option<String>,
}

/// Full launch-local snapshot. Omitted accounts withdraw previous source observations.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageReport {
    /// Strictly increasing sequence for this managed launch.
    pub sequence: u64,
    /// All currently observed provider accounts.
    pub accounts: Vec<AccountUsage>,
    /// Effective native selections; empty means unknown, not all providers selected.
    pub active: Vec<UsageSelection>,
}

/// Backend-qualified native source. No field constitutes authority or a credential.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageSource {
    /// Exact managed launch identity.
    pub launch_id: String,
    /// Owning pane identity.
    pub pane_id: String,
    /// Harness providing the observations.
    pub harness: crate::HarnessKind,
    /// Backend receipt time in Unix milliseconds, never a frontend fetch time.
    pub observed_at_ms: u64,
    /// True only while the reporting launch remains live and admitted.
    pub live: bool,
    /// Last admitted full report.
    pub report: UsageReport,
}

/// Session-scoped usage view. Clients group exact identities, never labels.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageSnapshot {
    /// Opaque service incarnation; a new value replaces the client baseline.
    pub instance_id: String,
    /// Monotonic revision within this incarnation.
    pub revision: u64,
    /// Bounded native observations and their independently qualified sources.
    pub sources: Vec<UsageSource>,
}

/// Exact baseline for a session usage subscription.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageCursor {
    /// Opaque backend service incarnation.
    pub instance_id: String,
    /// Last received revision.
    pub revision: u64,
}

impl UsageReport {
    /// Reject oversized, ambiguous or non-finite reports before publication.
    pub fn validate(&self) -> anyhow::Result<()> {
        use anyhow::ensure;
        use std::collections::HashSet;
        let text = |s: &str| !s.is_empty() && s.len() <= 256 && !s.chars().any(char::is_control);
        ensure!(self.sequence != 0, "usage sequence must be nonzero");
        ensure!(
            self.accounts.len() <= MAX_ACCOUNTS && self.active.len() <= MAX_ACCOUNTS,
            "too many usage accounts"
        );
        let mut accounts = HashSet::new();
        for item in &self.accounts {
            let a = &item.account;
            ensure!(
                text(&a.provider_id)
                    && text(&a.provider_name)
                    && a.account_id.as_deref().is_none_or(text)
                    && a.account_label.as_deref().is_none_or(text)
                    && a.local_id.as_deref().is_none_or(text),
                "invalid usage account"
            );
            ensure!(
                accounts.insert((&a.provider_id, &a.account_id, &a.local_id)),
                "duplicate usage account"
            );
            match &item.observation {
                UsageObservation::Unavailable { reason } => {
                    ensure!(text(reason), "invalid usage unavailable reason")
                }
                UsageObservation::Available { windows, .. } => {
                    ensure!(windows.len() <= MAX_WINDOWS, "too many usage windows");
                    let mut ids = HashSet::new();
                    for w in windows {
                        ensure!(
                            text(&w.id) && text(&w.label) && ids.insert(&w.id),
                            "invalid or duplicate usage window"
                        );
                        ensure!(
                            w.used.is_some() || w.remaining.is_some(),
                            "usage window has no measurement"
                        );
                        for n in [w.used, w.remaining, w.limit].into_iter().flatten() {
                            ensure!(n.is_finite(), "invalid usage amount");
                        }
                        ensure!(
                            w.used.is_none_or(|n| n >= 0.0) && w.limit.is_none_or(|n| n >= 0.0),
                            "negative usage or capacity"
                        );
                        ensure!(
                            w.duration_seconds != Some(0),
                            "usage window duration must be positive"
                        );
                        match &w.unit {
                            UsageUnit::Currency { code } => {
                                ensure!(text(code), "invalid usage currency")
                            }
                            UsageUnit::Other { label } => {
                                ensure!(text(label), "invalid usage unit")
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        let mut selected = HashSet::new();
        for a in &self.active {
            ensure!(
                text(&a.provider_id)
                    && a.account_id.as_deref().is_none_or(text)
                    && a.local_id.as_deref().is_none_or(text),
                "invalid usage selection"
            );
            ensure!(
                selected.insert((&a.provider_id, &a.account_id, &a.local_id)),
                "duplicate usage selection"
            );
        }
        Ok(())
    }
}

/// Comparable account identity; unknown accounts remain launch- and observation-qualified.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UsageAccountKey<'a> {
    /// Native provider identity.
    pub provider_id: &'a str,
    /// Actual native account identity, when known.
    pub account_id: Option<&'a str>,
    /// Owning launch for an unknown account; absent for globally known accounts.
    pub launch_id: Option<&'a str>,
    /// Native source-local identity for an unknown account.
    pub local_id: Option<&'a str>,
}

fn account_key<'a>(
    provider_id: &'a str,
    account_id: Option<&'a str>,
    local_id: Option<&'a str>,
    launch_id: &'a str,
) -> UsageAccountKey<'a> {
    UsageAccountKey {
        provider_id,
        account_id,
        launch_id: account_id.is_none().then_some(launch_id),
        local_id: if account_id.is_none() { local_id } else { None },
    }
}

impl UsageAccount {
    /// Qualify unknown observations without fabricating a global account identity.
    pub fn key<'a>(&'a self, launch_id: &'a str) -> UsageAccountKey<'a> {
        account_key(
            &self.provider_id,
            self.account_id.as_deref(),
            self.local_id.as_deref(),
            launch_id,
        )
    }
}

impl UsageSelection {
    /// Resolve the selected identity using the same scope as account observations.
    pub fn key<'a>(&'a self, launch_id: &'a str) -> UsageAccountKey<'a> {
        account_key(
            &self.provider_id,
            self.account_id.as_deref(),
            self.local_id.as_deref(),
            launch_id,
        )
    }
}
