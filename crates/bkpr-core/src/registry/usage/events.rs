//! One-shot allowance transitions derived from successive native usage samples.
//!
//! The first sample of a window is a silent baseline. Only a newer native sample moves
//! it, so a repeated report, a reconnect or a client fetch can't repeat a transition.
use super::super::ci::escape;
use crate::channels::NewEvent;
use bkpr_protocol::HarnessKind;
use bkpr_protocol::channels::{EVENT_USAGE_RESET, EVENT_USAGE_RESET_DUE, EVENT_USAGE_THRESHOLD};
use bkpr_protocol::usage::{
    AccountUsage, UsageGroupKind, UsageObservation, UsageSelection, UsageSource, UsageUnit,
    UsageWindow,
};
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

/// An allowance whose identity holds across launches: a native provider account, or the
/// Claude configuration directory that holds its login.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::registry) struct Quota {
    provider_id: String,
    kind: QuotaKind,
    id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum QuotaKind {
    Account,
    ClaudeProfile,
}

impl Quota {
    /// Nothing when only this launch could tell which account it is.
    fn of(harness: HarnessKind, usage: &AccountUsage) -> Option<Self> {
        let account = &usage.account;
        let (kind, id) = match UsageGroupKind::from_account(harness, account) {
            UsageGroupKind::Account => (QuotaKind::Account, account.account_id.as_ref()?),
            UsageGroupKind::LocalProfile => (QuotaKind::ClaudeProfile, account.local_id.as_ref()?),
            UsageGroupKind::Unverified => return None,
        };
        Some(Self {
            provider_id: account.provider_id.clone(),
            kind,
            id: id.clone(),
        })
    }

    /// Whether the launch reports this allowance as the one it currently uses.
    pub(super) fn selected_by(&self, source: &UsageSource) -> bool {
        let selected = |selection: &UsageSelection| {
            selection.provider_id == self.provider_id
                && match self.kind {
                    QuotaKind::Account => selection.account_id.as_ref() == Some(&self.id),
                    QuotaKind::ClaudeProfile => {
                        source.harness == HarnessKind::Claude
                            && selection.account_id.is_none()
                            && selection.local_id.as_ref() == Some(&self.id)
                    }
                }
        };
        source.live && source.report.active.iter().any(selected)
    }

    /// Stable event identity that doesn't publish the native account ID.
    fn event_id(&self, kind: &str, windows: &[String]) -> String {
        let mut digest = Sha256::new();
        for part in std::iter::once(&self.id).chain(windows) {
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

/// Bounded baselines, kept while their launches come and go.
#[derive(Default)]
pub(in crate::registry) struct Tracker(BTreeMap<Quota, Account>);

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

/// Whether a window limits everything done on its account. The backend doesn't know which
/// model, tier or project an agent uses, so a narrower window can't select agents.
fn covers_account(harness: HarnessKind, window: &UsageWindow) -> bool {
    let id = window.id.as_str();
    match harness {
        HarnessKind::Claude => matches!(id, "five_hour" | "seven_day" | "spend_limit"),
        HarnessKind::Codex => id.starts_with("codex:"),
        HarnessKind::Omp => {
            let scoped = |note: &String| {
                ["Model: ", "Tier: ", "Project: ", "Shared quota: "]
                    .iter()
                    .any(|scope| note.starts_with(scope))
            };
            !window.notes.iter().any(scoped)
                && (!id.starts_with("unified:") || matches!(id, "unified:5h" | "unified:7d"))
        }
        _ => false,
    }
}

/// Identity of a window within its account. Harnesses name the same account-wide window
/// differently, so its length identifies it unless the report has two of that length.
fn window_key(harness: HarnessKind, windows: &[UsageWindow], window: &UsageWindow) -> String {
    let length = |window: &UsageWindow| {
        (covers_account(harness, window) && window.unit == UsageUnit::Fraction {})
            .then_some(window.duration_seconds)
            .flatten()
    };
    match length(window) {
        Some(seconds)
            if windows
                .iter()
                .filter(|other| length(other) == Some(seconds))
                .count()
                == 1 =>
        {
            format!("{seconds}s")
        }
        _ => format!("={}", window.id),
    }
}

impl Window {
    /// Whether a newer sample belongs to a later period than this one.
    fn ended(&self, fraction: f64, resets_at_ms: Option<u64>, sampled_at_ms: u64) -> bool {
        let moved = self
            .resets_at_ms
            .zip(resets_at_ms)
            .is_some_and(|(old, new)| new > old.saturating_add(RESET_JITTER_MS));
        let elapsed = self
            .resets_at_ms
            .is_some_and(|reset| sampled_at_ms >= reset);
        let dropped = fraction < self.peak;
        // A reset can also come early, for example when a banked one is used.
        (elapsed && (dropped || moved)) || (moved && dropped && level(fraction).is_none())
    }
}

impl Tracker {
    /// Compare one admitted report with the previous samples of its accounts.
    pub(in crate::registry) fn observe(
        &mut self,
        source: &UsageSource,
        workspace: Option<&str>,
    ) -> Vec<Notice> {
        let mut notices = Vec::new();
        for usage in &source.report.accounts {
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
                        key: window_key(source.harness, windows, window),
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
            if self.0.len() >= MAX_ACCOUNTS
                && !self.0.contains_key(&quota)
                && let Some(oldest) = self
                    .0
                    .iter()
                    .min_by_key(|(_, account)| account.sampled_at_ms)
                    .map(|(quota, _)| quota.clone())
            {
                self.0.remove(&oldest);
            }
            let selected = quota.selected_by(source);
            let account = self.0.entry(quota.clone()).or_insert_with(|| Account {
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
            let change = account.compare(source, &fresh);
            if let Some((kind, audience, parts, title, lines)) = change {
                notices.push(self.notice(quota, kind, audience, &parts, &title, &lines));
            }
        }
        notices
    }

    /// Drop closed workspaces.
    pub(in crate::registry) fn retain_workspaces(&mut self, open: impl Fn(&str) -> bool) {
        for account in self.0.values_mut() {
            account.workspaces.retain(|workspace| open(workspace));
        }
    }

    /// Report the scheduled resets that no sample has confirmed in time.
    pub(in crate::registry) fn due(&mut self, now_ms: u64) -> Vec<Notice> {
        let mut found = Vec::new();
        for (quota, account) in &mut self.0 {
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
        self.0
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
        let account = &self.0[&quota];
        let shared = self
            .0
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
    fn compare(&mut self, source: &UsageSource, fresh: &[Sample<'_>]) -> Option<Change> {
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
            window.sampled_at_ms = sampled_at_ms;
            let label = escape(&sample.window.label);
            let used = percent(fraction);
            let ended = window.ended(fraction, sample.resets_at_ms, sampled_at_ms);
            let before = if ended {
                if level(window.peak).is_some() {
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
                if window.resets_at_ms.is_none()
                    && sample.resets_at_ms.is_some()
                    && fraction < window.peak
                {
                    // Its period is known only now, so the old peak may be from an earlier one.
                    window.peak = fraction;
                }
                let before = level(window.peak);
                window.resets_at_ms = sample.resets_at_ms.or(window.resets_at_ms);
                window.peak = window.peak.max(fraction);
                before
            };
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
                    if LEVELS[reached] >= AGENT_LEVEL
                        && covers_account(source.harness, sample.window)
                    {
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
        (!self.due_reported && level(self.peak).is_some())
            .then_some(self.resets_at_ms?)?
            .checked_add(RESET_GRACE_MS)
    }
}

#[cfg(test)]
#[path = "events_tests.rs"]
mod tests;
