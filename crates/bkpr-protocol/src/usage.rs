//! Passive provider-account allowances, independent of harness status and terminal content.
use serde::{Deserialize, Serialize};

pub mod time;

/// Maximum account observations accepted from one live harness launch.
pub const MAX_ACCOUNTS: usize = 32;
/// Maximum independent allowance windows accepted per account.
pub const MAX_WINDOWS: usize = 64;
/// Maximum native scope qualifiers retained on an independent allowance.
pub const MAX_WINDOW_NOTES: usize = 256;
/// Maximum wait for a usage revision change.
pub const MAX_WAIT_MS: u32 = 5000;

/// Local observation ID namespace for opaque Claude config-directory keys.
pub const CLAUDE_PROFILE_PREFIX: &str = "claude-profile:";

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
    /// Safe native scope/model qualifiers; absence does not imply a universal allowance.
    #[serde(default)]
    pub notes: Vec<String>,
    /// Native reported restriction state, independent of the measured fraction.
    #[serde(default)]
    pub limited: Option<bool>,
    /// Next banked reset expiry in Unix milliseconds, absent if the inventory does not establish it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_expiry_at_ms: Option<u64>,
    /// Quantity sample's observation time in Unix milliseconds; zero means unknown.
    /// Absence uses the enclosing account/source timestamp for older reports.
    /// Unrelated bucket, reset-only, selection and receipt changes do not renew it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_at_ms: Option<u64>,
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
    /// Banked quota resets, with the available count in `UsageWindow::remaining`.
    Resets {},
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

/// Native harness API requirement preventing usage collection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageVersionRequirement {
    /// Installed version when the native source can identify it.
    pub actual_version: Option<String>,
    /// Minimum supported native harness version.
    pub minimum_version: String,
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
    /// Observed version/API incompatibility, independent of provider availability.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_requirement: Option<UsageVersionRequirement>,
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
    /// Empty when the request's exact cursor is unchanged; retain the prior source baseline.
    /// Initial, changed or foreign-baseline replies contain the complete source snapshot.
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
        if let Some(requirement) = &self.version_requirement {
            let version =
                |s: &str| !s.trim().is_empty() && s.len() <= 64 && !s.chars().any(char::is_control);
            ensure!(
                version(&requirement.minimum_version)
                    && requirement.actual_version.as_deref().is_none_or(version),
                "invalid usage version requirement"
            );
        }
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
            ensure!(accounts.insert(a.key("")), "duplicate usage account");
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
                            w.notes.len() <= MAX_WINDOW_NOTES
                                && w.notes.iter().all(|note| text(note)),
                            "invalid usage window qualifiers"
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
                            UsageUnit::Resets {} => {
                                ensure!(
                                    w.used.is_none()
                                        && w.limit.is_none()
                                        && w.resets_at_ms.is_none()
                                        && w.duration_seconds.is_none()
                                        && w.remaining.is_none_or(|n| n >= 0.0 && n.fract() == 0.0)
                                        && (w.next_expiry_at_ms.is_none()
                                            || w.remaining.is_some_and(|n| n > 0.0)),
                                    "invalid banked reset inventory"
                                );
                            }
                            _ => {}
                        }
                        ensure!(
                            w.next_expiry_at_ms.is_none() || matches!(w.unit, UsageUnit::Resets {}),
                            "expiry requires a banked reset inventory"
                        );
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
            ensure!(selected.insert(a.key("")), "duplicate usage selection");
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
    /// Return the opaque Claude config-directory key, not an account ID or display label.
    pub fn claude_profile_id(&self, harness: crate::HarnessKind) -> Option<&str> {
        if harness != crate::HarnessKind::Claude
            || self.provider_id != "anthropic"
            || self.account_id.is_some()
        {
            return None;
        }
        self.local_id
            .as_deref()
            .filter(|id| id.starts_with(CLAUDE_PROFILE_PREFIX))
    }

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

/// Caller-owned allowance warning thresholds, expressed as used fractions.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UsageThresholds {
    warning: f64,
    critical: f64,
}

/// Severity of measured usage, independent of presentation colors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsageSeverity {
    /// Below the warning threshold.
    Normal,
    /// At or above warning and below critical.
    Warning,
    /// At or above critical.
    Critical,
}

impl Default for UsageThresholds {
    fn default() -> Self {
        Self {
            warning: 0.5,
            critical: 0.8,
        }
    }
}

impl UsageThresholds {
    /// Construct ordered finite thresholds in zero to one; reject invalid policy.
    pub fn new(warning: f64, critical: f64) -> anyhow::Result<Self> {
        anyhow::ensure!(
            warning.is_finite()
                && critical.is_finite()
                && 0.0 <= warning
                && warning <= critical
                && critical <= 1.0,
            "usage thresholds must satisfy 0 <= warning <= critical <= 1"
        );
        Ok(Self { warning, critical })
    }

    /// Classify a measured used fraction; unknown/non-finite values stay unknown.
    pub fn classify(&self, used_fraction: Option<f64>) -> Option<UsageSeverity> {
        used_fraction.filter(|n| n.is_finite()).map(|n| {
            if n >= self.critical {
                UsageSeverity::Critical
            } else if n >= self.warning {
                UsageSeverity::Warning
            } else {
                UsageSeverity::Normal
            }
        })
    }
}

impl UsageWindow {
    /// Derive the used fraction from native amounts, preserving overages; zero capacity is unknown.
    pub fn used_fraction(&self) -> Option<f64> {
        let fraction = if matches!(self.unit, UsageUnit::Fraction {}) {
            self.used.or_else(|| self.remaining.map(|n| 1.0 - n))
        } else {
            self.limit.filter(|n| *n > 0.0).and_then(|limit| {
                self.used
                    .map(|n| n / limit)
                    .or_else(|| self.remaining.map(|n| 1.0 - n / limit))
            })
        };
        fraction.filter(|n| n.is_finite())
    }
}

/// Borrowed filter that applies only facts known about a native selection.
#[derive(Clone, Copy, Debug)]
pub struct UsageSelectionFilter<'a> {
    launch_id: Option<&'a str>,
    selections: &'a [UsageSelection],
    unambiguous_provider: [bool; MAX_ACCOUNTS],
}

impl UsageSelectionFilter<'_> {
    /// Match an account in this snapshot against an exact selection or an unambiguous provider.
    /// Without a native selection, every account remains relevant.
    pub fn matches(&self, account: UsageAccountKey<'_>) -> bool {
        let Some(launch_id) = self.launch_id else {
            return true;
        };
        self.selections.is_empty()
            || self.selections.iter().zip(&self.unambiguous_provider).any(
                |(selection, &unambiguous_provider)| {
                    if selection.account_id.is_none() && selection.local_id.is_none() {
                        unambiguous_provider && selection.provider_id == account.provider_id
                    } else {
                        selection.key(launch_id) == account
                    }
                },
            )
    }
}

impl UsageSnapshot {
    /// Build one borrowed selection filter; unknown or retired launches don't exclude accounts.
    pub fn selection_filter(&self, launch_id: Option<&str>) -> UsageSelectionFilter<'_> {
        match launch_id.and_then(|id| {
            self.sources
                .iter()
                .find(|source| source.live && source.launch_id == id)
        }) {
            Some(source) => UsageSelectionFilter {
                launch_id: Some(&source.launch_id),
                selections: &source.report.active,
                unambiguous_provider: std::array::from_fn(|index| {
                    let Some(selection) = source.report.active.get(index) else {
                        return false;
                    };
                    if selection.account_id.is_some() || selection.local_id.is_some() {
                        return false;
                    }
                    let mut keys = self.sources.iter().flat_map(|source| {
                        source
                            .report
                            .accounts
                            .iter()
                            .filter(|usage| usage.account.provider_id == selection.provider_id)
                            .map(|usage| usage.account.key(&source.launch_id))
                    });
                    keys.next()
                        .is_some_and(|first| keys.all(|account| account == first))
                }),
            },
            None => UsageSelectionFilter {
                launch_id: None,
                selections: &[],
                unambiguous_provider: [false; MAX_ACCOUNTS],
            },
        }
    }
}

impl UsageSource {
    /// Native OpenCode workspace identity, when reported for a Console or Go observation.
    /// This ID qualifies the observation within this launch; it does not identify a member.
    pub fn opencode_workspace_id<'a>(&self, account: &'a UsageAccount) -> Option<&'a str> {
        if self.harness == crate::HarnessKind::Opencode
            && matches!(account.provider_id.as_str(), "opencode" | "opencode-go")
            && account.account_id.is_none()
        {
            account.local_id.as_deref()
        } else {
            None
        }
    }

    /// Order observations by actual sample time, then publisher liveness and stable source identity.
    pub fn freshness_key(&self, observed_at_ms: u64) -> (u64, bool, &str) {
        (observed_at_ms, self.live, &self.launch_id)
    }
}

#[cfg(test)]
mod selection_tests {
    use super::*;

    #[test]
    fn selection_uses_only_known_constraints_and_observation_age_precedes_liveness() {
        let mut snapshot = UsageSnapshot {
            instance_id: "runtime".into(),
            revision: 1,
            sources: vec![UsageSource {
                launch_id: "launch".into(),
                pane_id: "pane".into(),
                harness: crate::HarnessKind::Omp,
                observed_at_ms: 100,
                live: true,
                report: UsageReport {
                    sequence: 1,
                    accounts: vec![],
                    active: vec![],
                    version_requirement: None,
                },
            }],
        };
        let a = UsageAccountKey {
            provider_id: "p",
            account_id: Some("a"),
            launch_id: None,
            local_id: None,
        };
        let b = UsageAccountKey {
            account_id: Some("b"),
            ..a
        };
        let reported = |account_id: Option<&str>, local_id: Option<&str>| AccountUsage {
            account: UsageAccount {
                provider_id: "p".into(),
                provider_name: "Provider".into(),
                account_id: account_id.map(str::to_owned),
                account_label: None,
                local_id: local_id.map(str::to_owned),
            },
            observed_at_ms: 100,
            observation: UsageObservation::Unavailable {
                reason: "Allowance unavailable".into(),
            },
        };
        snapshot.sources[0].report.accounts = vec![reported(Some("a"), None)];
        let mut duplicate = snapshot.sources[0].clone();
        duplicate.launch_id = "second-launch".into();
        snapshot.sources.push(duplicate);
        let other_provider = UsageAccountKey {
            provider_id: "q",
            ..a
        };
        assert!(snapshot.selection_filter(None).matches(other_provider));
        assert!(
            snapshot
                .selection_filter(Some("launch"))
                .matches(other_provider)
        );
        snapshot.sources[0].report.active.push(UsageSelection {
            provider_id: "p".into(),
            account_id: None,
            local_id: None,
        });
        let filter = snapshot.selection_filter(Some("launch"));
        assert!(filter.matches(a));
        assert!(!filter.matches(other_provider));
        snapshot.sources[1].report.accounts[0] = reported(Some("b"), None);
        let filter = snapshot.selection_filter(Some("launch"));
        assert!(!filter.matches(a) && !filter.matches(b));
        snapshot.sources[0].report.active[0].account_id = Some("a".into());
        let filter = snapshot.selection_filter(Some("launch"));
        assert!(filter.matches(a));
        assert!(!filter.matches(b));
        snapshot.sources[0].report.accounts[0] = reported(None, Some("credential"));
        snapshot.sources[1].report.accounts[0] = reported(None, Some("credential"));
        let selected = &mut snapshot.sources[0].report.active[0];
        selected.account_id = None;
        selected.local_id = Some("credential".into());
        let filter = snapshot.selection_filter(Some("launch"));
        let local = |index: usize| {
            let source = &snapshot.sources[index];
            source.report.accounts[0].account.key(&source.launch_id)
        };
        assert!(filter.matches(local(0)));
        assert!(!filter.matches(local(1)));
        let older = snapshot.sources[0].clone();
        let mut newer = older.clone();
        newer.launch_id = "retired".into();
        newer.live = false;
        assert!(newer.freshness_key(200) > older.freshness_key(100));
        assert!(older.freshness_key(200) > newer.freshness_key(200));
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warning_policy_classifies_boundaries_and_accepts_caller_overrides() {
        let defaults = UsageThresholds::default();
        assert_eq!(defaults.classify(Some(0.499)), Some(UsageSeverity::Normal));
        assert_eq!(defaults.classify(Some(0.5)), Some(UsageSeverity::Warning));
        assert_eq!(defaults.classify(Some(0.8)), Some(UsageSeverity::Critical));
        assert_eq!(defaults.classify(Some(1.2)), Some(UsageSeverity::Critical));
        assert_eq!(defaults.classify(None), None);
        assert_eq!(defaults.classify(Some(f64::NAN)), None);
        let custom = UsageThresholds::new(0.7, 0.9).unwrap();
        assert_eq!(custom.classify(Some(0.5)), Some(UsageSeverity::Normal));
        assert_eq!(custom.classify(Some(0.8)), Some(UsageSeverity::Warning));
        assert!(UsageThresholds::new(0.9, 0.7).is_err());
    }

    #[test]
    fn report_uniqueness_uses_canonical_accounts_not_known_credential_aliases() {
        let account = UsageAccount {
            provider_id: "provider".into(),
            provider_name: "Provider".into(),
            account_id: Some("account-A".into()),
            account_label: None,
            local_id: Some("credential-one".into()),
        };
        let mut report = UsageReport {
            sequence: 1,
            accounts: vec![AccountUsage {
                account: account.clone(),
                observed_at_ms: 10,
                observation: UsageObservation::Unavailable {
                    reason: "Native quota unavailable".into(),
                },
            }],
            active: vec![UsageSelection {
                provider_id: account.provider_id.clone(),
                account_id: account.account_id.clone(),
                local_id: Some("credential-two".into()),
            }],
            version_requirement: None,
        };
        report.validate().unwrap();
        let mut duplicate = report.accounts[0].clone();
        duplicate.account.local_id = Some("credential-two".into());
        report.accounts.push(duplicate);
        assert_eq!(
            report.validate().unwrap_err().to_string(),
            "duplicate usage account"
        );
        report.accounts.pop();
        let mut duplicate = report.active[0].clone();
        duplicate.local_id = Some("credential-three".into());
        report.active.push(duplicate);
        assert_eq!(
            report.validate().unwrap_err().to_string(),
            "duplicate usage selection"
        );
        report.active.pop();

        report.accounts[0].account.account_id = None;
        report.active[0].account_id = None;
        let mut distinct = report.accounts[0].clone();
        distinct.account.local_id = Some("credential-two".into());
        report.accounts.push(distinct);
        report.active.push(UsageSelection {
            provider_id: "provider".into(),
            account_id: None,
            local_id: Some("credential-one".into()),
        });
        report.validate().unwrap();
        assert_ne!(
            report.accounts[0].account.key("one-launch"),
            report.accounts[1].account.key("one-launch")
        );
        assert_ne!(
            report.accounts[0].account.key("one-launch"),
            report.accounts[0].account.key("another-launch")
        );
        report.accounts.push(report.accounts[0].clone());
        assert_eq!(
            report.validate().unwrap_err().to_string(),
            "duplicate usage account"
        );
        report.accounts.pop();
        report.active.push(report.active[0].clone());
        assert_eq!(
            report.validate().unwrap_err().to_string(),
            "duplicate usage selection"
        );
    }
}
