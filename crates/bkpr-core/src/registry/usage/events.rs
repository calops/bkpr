//! One-shot allowance transitions derived from successive native usage samples.
//!
//! The first sample of a window is a silent baseline. Only a newer native sample moves
//! it, so a repeated report, a reconnect or a client fetch can't repeat a transition.
use super::super::ci::escape;
use crate::channels::NewEvent;
use bkpr_protocol::HarnessKind;
use bkpr_protocol::channels::{EVENT_USAGE_RESET, EVENT_USAGE_RESET_DUE, EVENT_USAGE_THRESHOLD};
use bkpr_protocol::usage::{AccountUsage, UsageObservation, UsageSource, UsageWindow};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

/// Used fractions reported once per window period.
const LEVELS: [f64; 4] = [0.5, 0.75, 0.95, 1.0];
/// Used fraction from which the agents working on the account are told too.
const AGENT_LEVEL: f64 = 0.95;
/// How long a scheduled reset waits for a sample that confirms it.
const RESET_GRACE_MS: u64 = 60_000;
/// Native reset times of one period differ by less than this between samples.
const RESET_JITTER_MS: u64 = 5 * 60_000;
const MAX_ACCOUNTS: usize = 128;
const MAX_WINDOWS: usize = 128;
const MAX_PENDING: usize = 256;

/// A native provider account, and the organization whose allowance it uses when the
/// harness names one. A local profile or credential is never proof of an account.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::registry) struct Quota {
    provider_id: String,
    account_id: String,
    org: Org,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Org {
    Unnamed,
    Named(String),
    /// One account reported with several, so nothing tells which one an agent uses.
    Mixed,
}

/// Scope that Omp encodes in a window ID (`limitWindowId` in `integration/omp/usage.ts`).
struct OmpScope {
    limit: String,
    org: Option<String>,
    /// No project, model, tier or shared group, and the account's own provider.
    whole_account: bool,
}

impl OmpScope {
    fn parse(provider_id: &str, id: &str) -> Option<Self> {
        if !id.starts_with('[') {
            // Omp adds the scope whenever there is any.
            return Some(Self {
                limit: id.to_owned(),
                org: None,
                whole_account: true,
            });
        }
        let parts: Vec<serde_json::Value> = serde_json::from_str(id).ok()?;
        let [limit, provider, org, project, model, tier, group, _, _, _] = parts.as_slice() else {
            return None;
        };
        Some(Self {
            limit: limit.as_str()?.to_owned(),
            org: org.as_str().map(str::to_owned),
            whole_account: provider == provider_id
                && [project, model, tier, group]
                    .iter()
                    .all(|scope| scope.is_null()),
        })
    }
}

impl Quota {
    /// Nothing without a native account ID.
    fn of(harness: HarnessKind, usage: &AccountUsage) -> Option<Self> {
        let account_id = usage.account.account_id.clone()?;
        let provider_id = usage.account.provider_id.clone();
        let mut org = Org::Unnamed;
        if harness == HarnessKind::Omp
            && let UsageObservation::Available { windows, .. } = &usage.observation
        {
            let mut named = windows
                .iter()
                .filter_map(|window| OmpScope::parse(&provider_id, &window.id)?.org);
            if let Some(first) = named.next() {
                org = if named.all(|other| other == first) {
                    Org::Named(first)
                } else {
                    Org::Mixed
                };
            }
        }
        Some(Self {
            provider_id,
            account_id,
            org,
        })
    }

    /// Whether the launch reports this allowance as the one it currently uses.
    pub(super) fn selected_by(&self, source: &UsageSource) -> bool {
        let selected = source.report.active.iter().any(|selection| {
            selection.provider_id == self.provider_id
                && selection.account_id.as_ref() == Some(&self.account_id)
        });
        let accounts = &source.report.accounts;
        source.live
            && selected
            && accounts
                .iter()
                .any(|usage| Self::of(source.harness, usage).as_ref() == Some(self))
    }

    /// Stable event identity that doesn't publish the native account ID.
    fn event_id(&self, kind: &str, windows: &[String]) -> String {
        let mut digest = Sha256::new();
        let org = match &self.org {
            Org::Named(org) => org.as_str(),
            Org::Unnamed | Org::Mixed => "",
        };
        let account = [self.account_id.as_str(), org];
        for part in account
            .into_iter()
            .chain(windows.iter().map(String::as_str))
        {
            digest.update(part.as_bytes());
            digest.update([0]);
        }
        format!("{kind}:{}:{:x}", self.provider_id, digest.finalize())
    }
}

/// Whom a transition concerns.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::registry) enum Audience {
    /// Only recorded: the Coordinator already heard that this reset was due.
    Nobody,
    Coordinator,
    /// The Coordinator and every agent working on the account.
    Agents,
}

/// What one sample of one account changed, at most one event however many windows did.
#[derive(Debug)]
pub(in crate::registry) struct Notice {
    pub(in crate::registry) quota: Quota,
    pub(in crate::registry) audience: Audience,
    pub(in crate::registry) event: NewEvent,
    /// Workspaces last known to have an agent on the account.
    pub(in crate::registry) workspaces: BTreeSet<String>,
}

struct Window {
    label: String,
    sampled_at_ms: u64,
    /// Highest fraction seen in this period. A lower later sample doesn't rearm a level.
    peak: f64,
    resets_at_ms: Option<u64>,
    /// The Coordinator already heard that this period's reset was due.
    due_reported: bool,
}

/// One usable native measurement.
struct Sample<'a> {
    key: String,
    window: &'a UsageWindow,
    fraction: f64,
    at_ms: u64,
    /// Reported reset, when still ahead of the measurement.
    resets_at_ms: Option<u64>,
}

struct Account {
    provider_name: String,
    label: Option<String>,
    workspaces: BTreeSet<String>,
    windows: BTreeMap<String, Window>,
    sampled_at_ms: u64,
}

/// Bounded baselines, kept while their launches come and go, and the notices that the
/// event worker hasn't taken yet.
///
/// Every admitted report is compared in its admission order, so a short peak isn't lost
/// when a later report arrives before the worker runs.
#[derive(Default)]
pub(in crate::registry) struct Tracker {
    accounts: BTreeMap<Quota, Account>,
    pending: Vec<Notice>,
    overflowing: bool,
}

fn level(fraction: f64) -> Option<usize> {
    // Sums and percentages of the same amount can differ in the last bits.
    LEVELS.iter().rposition(|level| fraction + 1e-9 >= *level)
}

fn percent(fraction: f64) -> u64 {
    (fraction.max(0.0) * 100.0 + 1e-6).floor() as u64
}

fn instant(at_ms: u64) -> Option<String> {
    let at = time::OffsetDateTime::from_unix_timestamp(i64::try_from(at_ms / 1000).ok()?).ok()?;
    Some(format!(
        "{} {:02}:{:02} UTC",
        at.date(),
        at.hour(),
        at.minute()
    ))
}

/// Name of a window known to limit everything done on its account, the same from every
/// harness. Anything else may be narrower, and the backend doesn't know which model, tier
/// or project an agent uses.
fn account_window(harness: HarnessKind, provider_id: &str, id: &str) -> Option<&'static str> {
    match (harness, provider_id) {
        (HarnessKind::Codex, "openai-codex") => match id {
            "codex:primary" => Some("codex:primary"),
            "codex:secondary" => Some("codex:secondary"),
            _ => None,
        },
        (HarnessKind::Omp, _) => {
            let scope = OmpScope::parse(provider_id, id).filter(|scope| scope.whole_account)?;
            match (provider_id, scope.limit.as_str()) {
                ("openai-codex", "openai-codex:primary") => Some("codex:primary"),
                ("openai-codex", "openai-codex:secondary") => Some("codex:secondary"),
                ("anthropic", "anthropic:5h") => Some("anthropic:5h"),
                ("anthropic", "anthropic:7d") => Some("anthropic:7d"),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Identity of a window within its account. It never depends on the other windows of the
/// report. A named slot can change length, which makes it another window.
fn window_key(harness: HarnessKind, provider_id: &str, window: &UsageWindow) -> String {
    match (
        account_window(harness, provider_id, &window.id),
        window.duration_seconds,
    ) {
        (Some(name), Some(seconds)) => format!("{name}/{seconds}"),
        _ => format!("{harness:?}={}", window.id),
    }
}

impl Window {
    /// Whether a newer sample proves a later period than this one. A lower amount alone can
    /// be a correction, and a passed or missing reset time says nothing about the next one.
    fn ended(&self, sample: &Sample<'_>) -> bool {
        let moved = self
            .resets_at_ms
            .zip(sample.resets_at_ms)
            .is_some_and(|(old, new)| new > old.saturating_add(RESET_JITTER_MS));
        let elapsed = self.resets_at_ms.is_some_and(|reset| sample.at_ms >= reset);
        // A reset can also come early, for example when a banked one is used.
        moved && (elapsed || self.started_since(sample))
    }

    /// Whether the sample's period began after the last sample, with less used.
    fn started_since(&self, sample: &Sample<'_>) -> bool {
        sample.fraction < self.peak
            && sample
                .resets_at_ms
                .zip(sample.window.duration_seconds)
                .and_then(|(reset, seconds)| reset.checked_sub(seconds.checked_mul(1000)?))
                .is_some_and(|start| {
                    let latest = sample.at_ms.saturating_add(RESET_JITTER_MS);
                    (self.sampled_at_ms..=latest).contains(&start)
                })
    }
}

impl Tracker {
    /// Compare one admitted report with the previous samples of its accounts.
    pub(in crate::registry) fn observe(&mut self, source: &UsageSource, workspace: Option<&str>) {
        for usage in &source.report.accounts {
            // The baseline stays too, so a later report can still show the same change.
            if self.pending.len() >= MAX_PENDING {
                if !std::mem::replace(&mut self.overflowing, true) {
                    eprintln!("bkprd: usage events are full; skipping new readings");
                }
                return;
            }
            let UsageObservation::Available { windows, .. } = &usage.observation else {
                continue;
            };
            let Some(quota) = Quota::of(source.harness, usage) else {
                continue;
            };
            let fresh: Vec<_> = windows
                .iter()
                // Request rate limits refill continuously; they aren't allowances.
                .filter(|window| !window.id.starts_with("api:"))
                .filter_map(|window| {
                    let sampled_at_ms = usage.window_sample_at_ms(window);
                    // Zero is unknown, and a clock ahead of the receipt proves nothing.
                    if sampled_at_ms == 0 || sampled_at_ms > source.observed_at_ms {
                        return None;
                    }
                    Some(Sample {
                        key: window_key(source.harness, &quota.provider_id, window),
                        window,
                        fraction: window.used_fraction()?,
                        at_ms: sampled_at_ms,
                        resets_at_ms: window.resets_at_ms.filter(|reset| *reset > sampled_at_ms),
                    })
                })
                .collect();
            if fresh.is_empty() {
                continue;
            }
            if self.accounts.len() >= MAX_ACCOUNTS
                && !self.accounts.contains_key(&quota)
                && let Some(oldest) = self
                    .accounts
                    .iter()
                    .min_by_key(|(_, account)| account.sampled_at_ms)
                    .map(|(quota, _)| quota.clone())
            {
                self.accounts.remove(&oldest);
            }
            let selected = quota.selected_by(source);
            let account = self
                .accounts
                .entry(quota.clone())
                .or_insert_with(|| Account {
                    provider_name: usage.account.provider_name.clone(),
                    label: None,
                    workspaces: BTreeSet::new(),
                    windows: BTreeMap::new(),
                    sampled_at_ms: 0,
                });
            account.label.clone_from(&usage.account.account_label);
            if let Some(workspace) = workspace.filter(|_| selected) {
                account.workspaces.insert(workspace.to_owned());
            }
            let change = account.compare(&fresh, |id| {
                quota.org != Org::Mixed
                    && account_window(source.harness, &quota.provider_id, id).is_some()
            });
            if let Some((kind, audience, parts, title, lines)) = change {
                let notice = self.notice(quota, kind, audience, &parts, &title, &lines);
                self.pending.push(notice);
            }
        }
    }

    /// Take what changed since the last call, then the resets that are due.
    pub(in crate::registry) fn take(&mut self, now_ms: u64) -> Vec<Notice> {
        let mut notices = std::mem::take(&mut self.pending);
        self.overflowing = false;
        notices.extend(self.due(now_ms));
        notices
    }

    /// Drop closed workspaces.
    pub(in crate::registry) fn retain_workspaces(&mut self, open: impl Fn(&str) -> bool) {
        for account in self.accounts.values_mut() {
            account.workspaces.retain(|workspace| open(workspace));
        }
    }

    /// Report the scheduled resets that no sample has confirmed in time.
    fn due(&mut self, now_ms: u64) -> Vec<Notice> {
        let mut found = Vec::new();
        for (quota, account) in &mut self.accounts {
            let mut parts = Vec::new();
            let mut lines = Vec::new();
            for (id, window) in &mut account.windows {
                if let Some(due) = window.due()
                    && due <= now_ms
                {
                    window.due_reported = true;
                    let reset = due - RESET_GRACE_MS;
                    parts.push(format!("{id}@{}", reset / RESET_JITTER_MS));
                    lines.push(format!(
                        "{}: reset was due{}, no new reading yet",
                        escape(&window.label),
                        instant(reset).map_or_else(String::new, |at| format!(" at {at}")),
                    ));
                }
            }
            if !lines.is_empty() {
                found.push((quota.clone(), parts, lines));
            }
        }
        found
            .into_iter()
            .map(|(quota, parts, lines)| {
                self.notice(
                    quota,
                    EVENT_USAGE_RESET_DUE,
                    Audience::Coordinator,
                    &parts,
                    "Usage reset due",
                    &lines,
                )
            })
            .collect()
    }

    /// Next time [`Self::due`] has something to report, in Unix milliseconds.
    pub(in crate::registry) fn next_due_ms(&self) -> Option<u64> {
        self.accounts
            .values()
            .flat_map(|account| account.windows.values())
            .filter_map(Window::due)
            .min()
    }

    fn notice(
        &self,
        quota: Quota,
        kind: &'static str,
        audience: Audience,
        parts: &[String],
        title: &str,
        lines: &[String],
    ) -> Notice {
        let account = &self.accounts[&quota];
        let shared = self
            .accounts
            .keys()
            .filter(|other| other.provider_id == quota.provider_id)
            .count()
            > 1;
        let label = account.label.as_ref().filter(|_| shared);
        let mut text = format!("**{title}:** {}", escape(&account.provider_name));
        if let Some(label) = label {
            text.push_str(&format!(" ({})", escape(label)));
        }
        text.push('\n');
        for line in lines {
            text.push_str(&format!("\n- {line}"));
        }
        Notice {
            audience,
            event: NewEvent {
                kind,
                id: quota.event_id(kind, parts),
                url: None,
                text,
            },
            workspaces: account.workspaces.clone(),
            quota,
        }
    }
}

type Change = (&'static str, Audience, Vec<String>, String, Vec<String>);

impl Account {
    fn compare(
        &mut self,
        fresh: &[Sample<'_>],
        whole_account: impl Fn(&str) -> bool,
    ) -> Option<Change> {
        let mut parts = Vec::new();
        let mut lines = Vec::new();
        let mut highest = None;
        let mut audience = Audience::Nobody;
        for sample in fresh {
            let (fraction, sampled_at_ms) = (sample.fraction, sample.at_ms);
            self.sampled_at_ms = self.sampled_at_ms.max(sampled_at_ms);
            let Some(window) = self.windows.get_mut(&sample.key) else {
                self.add(sample);
                continue;
            };
            if sampled_at_ms <= window.sampled_at_ms {
                continue;
            }
            let label = escape(&sample.window.label);
            let used = percent(fraction);
            let ended = window.ended(sample);
            let before = if ended {
                if window.peak > 0.0 {
                    parts.push(format!("{}@{sampled_at_ms}", sample.key));
                    lines.push(format!("{label}: reset, now {used}% used"));
                    if !window.due_reported {
                        audience = audience.max(Audience::Coordinator);
                    }
                }
                window.due_reported = false;
                window.resets_at_ms = sample.resets_at_ms;
                window.peak = fraction;
                None
            } else {
                if window.resets_at_ms.is_none() && window.started_since(sample) {
                    // The old period had no known end, so this isn't a confirmed reset.
                    window.peak = fraction;
                }
                let before = level(window.peak);
                window.resets_at_ms = sample.resets_at_ms.or(window.resets_at_ms);
                window.peak = window.peak.max(fraction);
                before
            };
            window.sampled_at_ms = sampled_at_ms;
            let reached = level(fraction);
            if reached > before
                && let Some(reached) = reached
            {
                highest = highest.max(Some(reached));
                let reset = window.resets_at_ms;
                parts.push(format!(
                    "{}:{reached}@{}",
                    sample.key,
                    reset.map_or(sampled_at_ms, |reset| reset / RESET_JITTER_MS)
                ));
                lines.push(format!(
                    "{label}: {used}% used{}",
                    reset
                        .and_then(instant)
                        .map_or_else(String::new, |at| format!(", resets {at}"))
                ));
                audience = audience.max(
                    if LEVELS[reached] >= AGENT_LEVEL && whole_account(&sample.window.id) {
                        Audience::Agents
                    } else {
                        Audience::Coordinator
                    },
                );
            }
        }
        if lines.is_empty() {
            return None;
        }
        let (kind, title) = highest.map_or_else(
            || (EVENT_USAGE_RESET, "Usage reset".to_owned()),
            |reached| {
                let title = format!("Usage reached {}%", percent(LEVELS[reached]));
                (EVENT_USAGE_THRESHOLD, title)
            },
        );
        Some((kind, audience, parts, title, lines))
    }

    fn add(&mut self, sample: &Sample<'_>) {
        if self.windows.len() >= MAX_WINDOWS
            && let Some(oldest) = self
                .windows
                .iter()
                .min_by_key(|(_, window)| window.sampled_at_ms)
                .map(|(id, _)| id.clone())
        {
            self.windows.remove(&oldest);
        }
        self.windows.insert(
            sample.key.clone(),
            Window {
                label: sample.window.label.clone(),
                sampled_at_ms: sample.at_ms,
                peak: sample.fraction,
                resets_at_ms: sample.resets_at_ms,
                due_reported: false,
            },
        );
    }
}

impl Window {
    fn due(&self) -> Option<u64> {
        (!self.due_reported && self.peak > 0.0)
            .then_some(self.resets_at_ms?)?
            .checked_add(RESET_GRACE_MS)
    }
}

#[cfg(test)]
#[path = "events_tests.rs"]
mod tests;
