//! One-shot allowance transitions derived from successive native usage samples.
//!
//! Reports are compared in admission order. The first sample of a window is a silent
//! baseline, and only a later native measurement moves its amount: an older one that
//! arrives late is ignored rather than inserted into the past.
use super::super::ci::escape;
use super::{Revision, Service};
use crate::channels::NewEvent;
use bkpr_protocol::HarnessKind;
use bkpr_protocol::channels::{EVENT_USAGE_RESET, EVENT_USAGE_RESET_DUE, EVENT_USAGE_THRESHOLD};
use bkpr_protocol::usage::{AccountUsage, UsageObservation, UsageSource, UsageUnit, UsageWindow};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

/// Used fractions reported once per window period.
const LEVELS: [f64; 4] = [0.5, 0.75, 0.95, 1.0];
/// Used fraction from which the agents working on the account are told too.
const AGENT_LEVEL: f64 = 0.95;
/// How long a scheduled reset waits for a sample that confirms it.
const RESET_GRACE_MS: u64 = 60_000;
/// Native reset times of one period differ by less than this between samples.
const RESET_JITTER_MS: u64 = 5 * 60_000;
/// Provider clocks and rounding can put the start of a period slightly after its first
/// sample.
const CLOCK_SLACK_MS: u64 = 60_000;
/// Of verified accounts, and separately of the others.
const MAX_ACCOUNTS: usize = 64;
const MAX_WINDOWS: usize = 64;
const MAX_PENDING: usize = 256;
const MAX_ADVISED: usize = 1024;
/// Windows listed in one event, so that its text always fits a post.
const MAX_LINES: usize = 8;

/// Whose allowance is tracked. A local profile or credential is never proof of an account.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Holder {
    /// Native provider account.
    Account(String),
    /// Claude configuration profile, one Summary group whatever its logins.
    Profile(String),
    /// Reports that Summary assumes to be of one account.
    Assumed,
    /// Reports of one launch. Summary shows equal ones as one group.
    Launch {
        launch_id: String,
        local_id: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::registry) struct Quota {
    provider_id: String,
    holder: Holder,
}

/// What a window's native ID proves about it, whatever else its report contains.
#[derive(Clone)]
struct Identity {
    /// Same from every harness that is known to report the same window.
    key: String,
    /// Known to limit everything done on its account and organization. Anything else may
    /// be narrower: the backend doesn't know which model, tier or project an agent uses.
    whole_account: bool,
    org: Option<String>,
}

impl Identity {
    fn of(harness: HarnessKind, provider_id: &str, id: &str) -> Self {
        let (name, org) = match (harness, provider_id) {
            (HarnessKind::Codex, "openai-codex") => (codex_window(id, "codex:"), None),
            (HarnessKind::Omp, _) => omp_window(provider_id, id),
            _ => (None, None),
        };
        Self {
            key: match (name, &org) {
                (Some(name), Some(org)) => format!("{name}@{org}"),
                (Some(name), None) => name.to_owned(),
                (None, _) => format!("{harness:?}={id}"),
            },
            whole_account: name.is_some(),
            org,
        }
    }
}

fn codex_window(id: &str, prefix: &str) -> Option<&'static str> {
    match id.strip_prefix(prefix)? {
        "primary" => Some("codex:primary"),
        "secondary" => Some("codex:secondary"),
        _ => None,
    }
}

/// Read the scope that Omp encodes in a window ID (`limitWindowId` in
/// `integration/omp/usage.ts`). It adds one whenever the limit has any.
fn omp_window(provider_id: &str, id: &str) -> (Option<&'static str>, Option<String>) {
    let named = |limit: &str| match provider_id {
        "openai-codex" => codex_window(limit, "openai-codex:"),
        "anthropic" => match limit {
            "anthropic:5h" => Some("anthropic:5h"),
            "anthropic:7d" => Some("anthropic:7d"),
            _ => None,
        },
        _ => None,
    };
    if !id.starts_with('[') {
        return (named(id), None);
    }
    let parts: Vec<serde_json::Value> = serde_json::from_str(id).unwrap_or_default();
    let [limit, provider, org, project, model, tier, group, _, _, _] = parts.as_slice() else {
        return (None, None);
    };
    if provider != provider_id || ![project, model, tier, group].iter().all(|it| it.is_null()) {
        return (None, None);
    }
    (
        limit.as_str().and_then(named),
        org.as_str().map(str::to_owned),
    )
}

impl Quota {
    /// Nothing without a native account ID.
    fn of(usage: &AccountUsage) -> Option<Self> {
        Some(Self {
            provider_id: usage.account.provider_id.clone(),
            holder: Holder::Account(usage.account.account_id.clone()?),
        })
    }

    /// Follow the Summary group of a report without a native account ID.
    fn unverified(source: &UsageSource, usage: &AccountUsage) -> Self {
        let account = &usage.account;
        let holder = if let Some(profile) = account.claude_profile_id(source.harness) {
            Holder::Profile(profile.to_owned())
        } else if account
            .curated_key(source.harness, &source.launch_id)
            .launch_id
            .is_none()
        {
            Holder::Assumed
        } else {
            Holder::Launch {
                launch_id: source.launch_id.clone(),
                local_id: account.local_id.clone(),
            }
        };
        Self {
            provider_id: account.provider_id.clone(),
            holder,
        }
    }

    fn is_verified(&self) -> bool {
        matches!(self.holder, Holder::Account(_))
    }

    fn selected_by(&self, source: &UsageSource) -> bool {
        let Holder::Account(account_id) = &self.holder else {
            return false;
        };
        source.live
            && source.report.active.iter().any(|selection| {
                selection.provider_id == self.provider_id
                    && selection.account_id.as_ref() == Some(account_id)
            })
    }

    fn windows<'a>(&'a self, source: &'a UsageSource) -> impl Iterator<Item = Identity> + 'a {
        source
            .report
            .accounts
            .iter()
            .filter(|usage| Self::of(usage).as_ref() == Some(self))
            .filter_map(|usage| match &usage.observation {
                UsageObservation::Available { windows, .. } => Some(windows),
                UsageObservation::Unavailable { .. } => None,
            })
            .flatten()
            .map(|window| Identity::of(source.harness, &self.provider_id, &window.id))
    }

    /// Whether a launch currently uses this account and reports one of these windows.
    pub(in crate::registry) fn used_by(
        &self,
        source: &UsageSource,
        windows: &BTreeSet<String>,
    ) -> bool {
        self.selected_by(source)
            && self
                .windows(source)
                .any(|window| windows.contains(&window.key))
    }

    /// Whether one of these windows is known to limit everything the launch does now.
    pub(in crate::registry) fn limits(
        &self,
        source: &UsageSource,
        windows: &BTreeSet<String>,
    ) -> bool {
        if !self.selected_by(source) {
            return false;
        }
        let whole: Vec<_> = self
            .windows(source)
            .filter(|window| window.whole_account)
            .collect();
        // With several organizations, nothing tells which one the launch uses.
        whole.iter().all(|window| window.org == whole[0].org)
            && whole.iter().any(|window| windows.contains(&window.key))
    }

    /// Stable event identity, bounded and without the native IDs.
    fn event_id(&self, kind: &str, parts: &[String]) -> String {
        let mut digest = Sha256::new();
        let holder: &[&str] = match &self.holder {
            Holder::Account(id) => &[id],
            Holder::Profile(id) => &["profile", id],
            Holder::Assumed => &["assumed", ""],
            Holder::Launch {
                launch_id,
                local_id,
            } => &["launch", launch_id, local_id.as_deref().unwrap_or_default()],
        };
        let holder = std::iter::once(self.provider_id.as_str()).chain(holder.iter().copied());
        for part in holder.chain(parts.iter().map(String::as_str)) {
            digest.update(part.as_bytes());
            digest.update([0]);
        }
        format!("{kind}:{:x}", digest.finalize())
    }
}

/// Whom a change concerns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::registry) enum Audience {
    Coordinator,
    /// The Coordinator and every agent working under one of these windows.
    Agents(BTreeSet<String>),
    /// The Coordinator, while this advisory is current.
    Due(u64),
    /// The Coordinator, unless it already heard that each of these resets was due.
    Reset(Vec<u64>),
}

/// What one sample of one account changed, at most one event however many windows did.
#[derive(Clone, Debug)]
pub(in crate::registry) struct Notice {
    pub(in crate::registry) quota: Quota,
    pub(in crate::registry) audience: Audience,
    pub(in crate::registry) event: NewEvent,
    /// Windows that changed.
    pub(in crate::registry) windows: BTreeSet<String>,
    /// Destinations besides the workspaces that use these windows now: the one that
    /// reported a level, or every one that used the account for a reset.
    pub(in crate::registry) workspaces: BTreeSet<String>,
    /// Exactly these workspaces, because the group has no verified account to match agents
    /// with, or because the others had room already.
    pub(in crate::registry) held: bool,
}

/// What happens when the scheduled end of a period passes without a confirmation.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Timer {
    /// Nothing: there's no usable end, or it had passed when it was first seen.
    Off,
    Armed,
    /// Nothing while the provider's current schedule can't apply. Armed again when it can.
    Withdrawn,
    /// Nothing more: its advisory was taken.
    Reported,
}

struct Window {
    label: String,
    duration_ms: Option<u64>,
    /// Launch that reported the latest amount.
    launch_id: String,
    sampled_at_ms: u64,
    fraction: f64,
    /// Highest fraction seen in this period. A lower later sample doesn't rearm a level.
    peak: f64,
    /// Scheduled end of the period that the amount belongs to.
    ends_at_ms: Option<u64>,
    timer: Timer,
    /// Identifies this schedule, so that an advisory for a replaced one can be dropped.
    advisory: u64,
    announced: Announced,
}

/// What this period already made an event of, by any member of the group.
#[derive(Clone, Copy, Default)]
struct Announced {
    /// Fraction at the highest level.
    used: f64,
    /// That it replaced the previous period.
    reset: bool,
}

impl Announced {
    fn merge(self, other: Self) -> Self {
        Self {
            used: self.used.max(other.used),
            reset: self.reset || other.reset,
        }
    }
}

/// One usable native measurement.
#[derive(Clone)]
struct Sample<'a> {
    identity: Identity,
    window: &'a UsageWindow,
    launch_id: &'a str,
    fraction: f64,
    at_ms: u64,
    received_at_ms: u64,
    /// What others in its group announced for the same period.
    peers: Announced,
}

struct Account {
    /// Groups that Summary has shown as one keep this in common, zero for verified ones.
    family: u64,
    provider_name: String,
    label: Option<String>,
    workspaces: BTreeSet<String>,
    windows: BTreeMap<String, Window>,
    sampled_at_ms: u64,
}

/// Bounded baselines, kept while their launches come and go, and the notices that the
/// event worker hasn't taken yet.
#[derive(Default)]
pub(in crate::registry) struct Tracker {
    accounts: BTreeMap<Quota, Account>,
    pending: Vec<Notice>,
    /// Revisions to compare. Each reporting request adds one, then empties the queue.
    updates: VecDeque<RowUpdate>,
    last_family: u64,
    /// Notices taken but not released yet, which still occupy the queue.
    in_flight: usize,
    last_advisory: u64,
    /// Workspaces whose Coordinator was woken for an advisory.
    advised: BTreeMap<u64, BTreeSet<String>>,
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

impl<'a> Sample<'a> {
    fn of(
        source: &'a UsageSource,
        usage: &AccountUsage,
        window: &'a UsageWindow,
        identity: Identity,
    ) -> Option<Self> {
        // Request rate limits refill continuously, and banked resets aren't used up.
        if window.id.starts_with("api:") || window.unit == (UsageUnit::Resets {}) {
            return None;
        }
        let at_ms = usage.window_sample_at_ms(window);
        // Zero is unknown, and a clock ahead of the receipt proves nothing.
        if at_ms == 0 || at_ms > source.observed_at_ms {
            return None;
        }
        Some(Self {
            identity,
            window,
            launch_id: &source.launch_id,
            fraction: window.used_fraction()?,
            at_ms,
            received_at_ms: source.observed_at_ms,
            peers: Announced::default(),
        })
    }

    /// Its native ID is all that Summary compares, and nothing tells whom it limits.
    fn unverified(
        source: &'a UsageSource,
        usage: &AccountUsage,
        window: &'a UsageWindow,
    ) -> Option<Self> {
        let identity = Identity {
            key: window.id.clone(),
            whole_account: false,
            org: None,
        };
        Self::of(source, usage, window, identity)
    }

    fn duration_ms(&self) -> Option<u64> {
        self.window.duration_seconds?.checked_mul(1000)
    }

    /// Whether a period that starts then had started when this was measured.
    fn reached(&self, start: u64) -> bool {
        start <= self.at_ms.saturating_add(CLOCK_SLACK_MS)
    }
}

impl Window {
    fn baseline(sample: &Sample<'_>, advisories: &mut u64) -> Self {
        let mut window = Self {
            label: sample.window.label.clone(),
            duration_ms: sample.duration_ms(),
            launch_id: sample.launch_id.to_owned(),
            sampled_at_ms: sample.at_ms,
            fraction: sample.fraction,
            peak: sample.fraction,
            ends_at_ms: None,
            timer: Timer::Off,
            advisory: 0,
            announced: sample.peers,
        };
        if let Some(end) = sample.window.resets_at_ms
            && window.covers(end, sample)
        {
            window.schedule(end, sample.received_at_ms, advisories);
        }
        window
    }

    /// Adopt the scheduled end of the current period.
    fn schedule(&mut self, end: u64, now_ms: u64, advisories: &mut u64) {
        let same = self
            .ends_at_ms
            .is_some_and(|old| old.abs_diff(end) <= RESET_JITTER_MS);
        self.ends_at_ms = Some(end);
        if same {
            if self.timer == Timer::Withdrawn {
                self.timer = Timer::Armed;
            }
        } else {
            let armed = matches!(self.timer, Timer::Armed | Timer::Withdrawn) || end > now_ms;
            self.timer = if armed { Timer::Armed } else { Timer::Off };
            *advisories += 1;
            self.advisory = *advisories;
        }
    }

    /// When the period that ends then began.
    fn start(&self, end: u64) -> Option<u64> {
        end.checked_sub(self.duration_ms?)
    }

    /// Whether the sample can belong to the period that ends then.
    fn covers(&self, end: u64, sample: &Sample<'_>) -> bool {
        self.start(end).is_none_or(|start| sample.reached(start))
    }

    /// The provider replaced the schedule by one that this period can't have. Its known end
    /// stays to recognize the reset, but isn't due anymore unless it has passed.
    fn withdraw(&mut self, now_ms: u64) {
        if self.timer == Timer::Armed && self.ends_at_ms.is_some_and(|old| now_ms < old) {
            self.timer = Timer::Withdrawn;
        }
    }

    /// Adopt a length that comes later than the amount. It can show that the known end
    /// never fitted that amount, which also outdates an advisory for it.
    fn learn_duration(&mut self, duration_ms: Option<u64>, advisories: &mut u64) {
        if self.duration_ms.is_some() || duration_ms.is_none() {
            return;
        }
        self.duration_ms = duration_ms;
        let latest = self.sampled_at_ms.saturating_add(CLOCK_SLACK_MS);
        let start = self.ends_at_ms.and_then(|end| self.start(end));
        if start.is_some_and(|start| start > latest) {
            self.ends_at_ms = None;
            self.timer = Timer::Off;
            *advisories += 1;
            self.advisory = *advisories;
        }
    }

    fn moved(&self, end: u64) -> bool {
        self.ends_at_ms
            .is_some_and(|old| end > old.saturating_add(RESET_JITTER_MS))
    }

    /// Whether a newer sample proves that this period ended. A lower amount alone can be a
    /// correction, and so can a new end that doesn't leave room for another period.
    fn ended(&self, sample: &Sample<'_>) -> bool {
        let Some((old, end)) = self
            .ends_at_ms
            .zip(sample.window.resets_at_ms)
            .filter(|(_, end)| self.moved(*end))
        else {
            return false;
        };
        let start = self.start(end);
        if sample.at_ms >= old {
            return start.map_or(sample.fraction < self.fraction, |start| {
                start.saturating_add(RESET_JITTER_MS) >= old && sample.reached(start)
            });
        }
        // It can also end early, for example when a banked reset is used.
        self.began_since(sample)
    }

    /// Whether the sample shows another period that overlaps this one. Without a verified
    /// account, that can be another login rather than a correction.
    fn displaced(&self, sample: &Sample<'_>) -> bool {
        let Some((old, end)) = self.ends_at_ms.zip(sample.window.resets_at_ms) else {
            return false;
        };
        old.abs_diff(end) > RESET_JITTER_MS
            && self.covers(end, sample)
            && !self.ended(sample)
            && (self.duration_ms.is_some() || sample.at_ms < old)
    }

    /// Whether the sample's period began after the last sample, with less used.
    fn began_since(&self, sample: &Sample<'_>) -> bool {
        let start = sample.window.resets_at_ms.and_then(|end| self.start(end));
        sample.fraction < self.fraction
            && start.is_some_and(|start| start > self.sampled_at_ms && sample.reached(start))
    }

    /// Take a newer schedule for an amount that wasn't measured again.
    fn reschedule(&mut self, end: u64, sample: &Sample<'_>, advisories: &mut u64) {
        let now_ms = sample.received_at_ms;
        let elapsed = self.ends_at_ms.is_some_and(|old| now_ms >= old);
        let next_period = self.moved(end)
            && self
                .start(end)
                .map_or(elapsed, |start| start > self.sampled_at_ms);
        if next_period || !self.covers(end, sample) {
            self.withdraw(now_ms);
        } else {
            self.schedule(end, now_ms, advisories);
        }
    }
}

struct Change {
    kind: &'static str,
    audience: Audience,
    title: String,
    /// Window, event identity and text of each change.
    entries: Vec<(String, String, String)>,
}

impl Account {
    fn compare(&mut self, samples: &[Sample<'_>], advisories: &mut u64) -> Option<Change> {
        let mut entries = Vec::new();
        let mut highest = None;
        let mut limited = BTreeSet::new();
        let mut resets = Vec::new();
        for sample in samples {
            self.sampled_at_ms = self.sampled_at_ms.max(sample.at_ms);
            let key = &sample.identity.key;
            let Some(window) = self.windows.get_mut(key) else {
                self.add(sample, advisories);
                continue;
            };
            let schedule = sample.window.resets_at_ms;
            let now_ms = sample.received_at_ms;
            let duration_ms = sample.duration_ms();
            if sample.at_ms <= window.sampled_at_ms {
                if sample.at_ms == window.sampled_at_ms && sample.launch_id == window.launch_id {
                    window.learn_duration(duration_ms, advisories);
                    if let Some(end) = schedule {
                        window.reschedule(end, sample, advisories);
                    }
                }
                continue;
            }
            if duration_ms.is_some()
                && window.duration_ms.is_some()
                && duration_ms != window.duration_ms
            {
                // The provider gave this slot another length, so nothing compares.
                *window = Window::baseline(sample, advisories);
                continue;
            }
            window.learn_duration(duration_ms, advisories);
            if self.family != 0 && window.displaced(sample) {
                *window = Window::baseline(sample, advisories);
                continue;
            }
            let label = escape(&sample.window.label);
            let used = percent(sample.fraction);
            let mut before = level(window.peak);
            if window.ended(sample) {
                if window.peak > 0.0 && !sample.peers.reset {
                    resets.push(window.advisory);
                    entries.push((
                        key.clone(),
                        format!("{key}@{}", sample.at_ms),
                        format!("{label}: reset, now {used}% used"),
                    ));
                }
                before = None;
                window.peak = sample.fraction;
                window.ends_at_ms = None;
                window.timer = Timer::Off;
                window.announced = Announced {
                    used: 0.0,
                    reset: true,
                };
            } else if window.ends_at_ms.is_none() && window.began_since(sample) {
                // The old period had no known end, so this isn't a confirmed reset.
                before = level(sample.fraction);
                window.peak = sample.fraction;
                window.announced = Announced::default();
            }
            window.announced = window.announced.merge(sample.peers);
            before = before.max(level(window.announced.used));
            let mut shown = true;
            if let Some(end) = schedule {
                if window.covers(end, sample) {
                    window.schedule(end, now_ms, advisories);
                } else {
                    window.withdraw(now_ms);
                    shown = false;
                }
            }
            window.peak = window.peak.max(sample.fraction);
            window.fraction = sample.fraction;
            window.sampled_at_ms = sample.at_ms;
            sample.launch_id.clone_into(&mut window.launch_id);
            window.label.clone_from(&sample.window.label);

            let reached = level(sample.fraction);
            if reached > before
                && let Some(reached) = reached
            {
                highest = highest.max(Some(reached));
                window.announced.used = sample.fraction;
                let end = window.ends_at_ms;
                entries.push((
                    key.clone(),
                    format!(
                        "{key}:{reached}@{}",
                        end.map_or(sample.at_ms, |end| end / RESET_JITTER_MS)
                    ),
                    format!(
                        "{label}: {used}% used{}",
                        end.filter(|end| shown && *end > sample.at_ms)
                            .and_then(instant)
                            .map_or_else(String::new, |at| format!(", resets {at}"))
                    ),
                ));
                if LEVELS[reached] >= AGENT_LEVEL && sample.identity.whole_account {
                    limited.insert(key.clone());
                }
            }
        }
        if entries.is_empty() {
            return None;
        }
        let (kind, title, audience) = match highest {
            Some(reached) => (
                EVENT_USAGE_THRESHOLD,
                format!("Usage reached {}%", percent(LEVELS[reached])),
                if limited.is_empty() {
                    Audience::Coordinator
                } else {
                    Audience::Agents(limited)
                },
            ),
            None => (
                EVENT_USAGE_RESET,
                "Usage reset".to_owned(),
                Audience::Reset(resets),
            ),
        };
        Some(Change {
            kind,
            audience,
            title,
            entries,
        })
    }

    fn add(&mut self, sample: &Sample<'_>, advisories: &mut u64) {
        if self.windows.len() >= MAX_WINDOWS
            && let Some(oldest) = self
                .windows
                .iter()
                .min_by_key(|(_, window)| window.sampled_at_ms)
                .map(|(key, _)| key.clone())
        {
            self.windows.remove(&oldest);
        }
        self.windows.insert(
            sample.identity.key.clone(),
            Window::baseline(sample, advisories),
        );
    }
}

/// Baselines of an account, in place of the oldest one of its kind when there are too many.
fn account_of<'a>(
    accounts: &'a mut BTreeMap<Quota, Account>,
    quota: &Quota,
    usage: &AccountUsage,
) -> &'a mut Account {
    let same_kind = |other: &Quota| other.is_verified() == quota.is_verified();
    if !accounts.contains_key(quota)
        && accounts.keys().filter(|other| same_kind(other)).count() >= MAX_ACCOUNTS
        && let Some(oldest) = accounts
            .iter()
            .filter(|(other, _)| same_kind(other))
            .min_by_key(|(_, account)| account.sampled_at_ms)
            .map(|(quota, _)| quota.clone())
    {
        accounts.remove(&oldest);
    }
    accounts.entry(quota.clone()).or_insert_with(|| Account {
        family: 0,
        provider_name: usage.account.provider_name.clone(),
        label: None,
        workspaces: BTreeSet::new(),
        windows: BTreeMap::new(),
        sampled_at_ms: 0,
    })
}

/// The same window and period of the other members of a family, with their workspaces.
fn peers<'a>(
    accounts: &'a mut BTreeMap<Quota, Account>,
    quota: &'a Quota,
    family: u64,
    key: &'a str,
    end: Option<u64>,
) -> impl Iterator<Item = (&'a Quota, &'a BTreeSet<String>, &'a mut Window)> {
    accounts
        .iter_mut()
        .filter(move |(other, account)| family != 0 && account.family == family && *other != quota)
        .filter_map(move |(other, account)| {
            let window = account.windows.get_mut(key)?;
            let same = window.ends_at_ms?.abs_diff(end?) <= RESET_JITTER_MS;
            same.then_some((other, &account.workspaces, window))
        })
}

/// An accepted revision whose groups without a verified account may have changed.
pub(in crate::registry) struct RowUpdate {
    revision: Arc<Revision>,
    source: Arc<UsageSource>,
    previous: Option<Arc<UsageSource>>,
}

/// Those groups, resolved without holding the tracker.
pub(in crate::registry) struct Rows<'a> {
    rows: Vec<Row<'a>>,
    /// Workspaces of the launches that report now.
    launches: BTreeMap<&'a str, &'a String>,
    /// Groups that the launch no longer reports and nobody else does, for example after
    /// a login that identifies the account.
    withdrawn: Vec<Quota>,
}

/// One displayed Summary group.
struct Row<'a> {
    members: BTreeSet<Quota>,
    /// Members that the new report belongs to, with their readings from it.
    changed: Vec<(Quota, &'a AccountUsage, Vec<Sample<'a>>)>,
    /// Where its launches are now.
    workspaces: BTreeSet<String>,
}

impl RowUpdate {
    /// Must be created before the next report can be published.
    pub(in crate::registry) fn new(
        service: &Service,
        source: &Arc<UsageSource>,
        previous: Option<Arc<UsageSource>>,
    ) -> Option<Self> {
        let unverified = |source: &UsageSource| {
            let mut accounts = source.report.accounts.iter();
            accounts.any(|usage| usage.account.account_id.is_none())
        };
        (unverified(source) || previous.as_deref().is_some_and(unverified)).then(|| Self {
            revision: service.revision(),
            source: Arc::clone(source),
            previous,
        })
    }

    /// Resolve its groups the way Summary shows them, given the workspace of each pane.
    pub(in crate::registry) fn rows<'a>(
        &'a self,
        workspaces: &'a BTreeMap<String, String>,
    ) -> Rows<'a> {
        let launch_id = self.source.launch_id.as_str();
        let mut shown = BTreeSet::new();
        let mut rows = Vec::new();
        for row in self.revision.summaries().unverified(&self.revision.sources) {
            let members: BTreeSet<_> = row
                .reports
                .iter()
                .map(|(source, usage)| Quota::unverified(source, usage))
                .collect();
            shown.extend(members.iter().cloned());
            let mut changed = Vec::new();
            for &(source, usage) in &row.reports {
                let quota = Quota::unverified(source, usage);
                if source.launch_id != launch_id
                    || changed.iter().any(|(other, _, _)| *other == quota)
                {
                    continue;
                }
                let own = matches!(quota.holder, Holder::Launch { .. });
                let samples: Vec<_> = if own {
                    // Equal members show the same amounts, each measured at its own time.
                    match &usage.observation {
                        UsageObservation::Available { windows, .. } => windows
                            .iter()
                            .filter_map(|window| Sample::unverified(source, usage, window))
                            .collect(),
                        UsageObservation::Unavailable { .. } => Vec::new(),
                    }
                } else {
                    row.windows
                        .iter()
                        .filter(|(source, _, _)| source.launch_id == launch_id)
                        .filter_map(|(source, usage, window)| {
                            Sample::unverified(source, usage, window)
                        })
                        .collect()
                };
                if !samples.is_empty() {
                    changed.push((quota, usage, samples));
                }
            }
            if !changed.is_empty() {
                let panes = row.reports.iter().map(|(source, _)| &source.pane_id);
                rows.push(Row {
                    members,
                    changed,
                    workspaces: panes
                        .filter_map(|pane| workspaces.get(pane).cloned())
                        .collect(),
                });
            }
        }
        let withdrawn = self
            .previous
            .iter()
            .flat_map(|previous| {
                let accounts = previous.report.accounts.iter();
                accounts
                    .filter(|usage| usage.account.account_id.is_none())
                    .map(|usage| Quota::unverified(previous, usage))
            })
            .filter(|quota| !shown.contains(quota))
            .collect();
        let sources = self.revision.sources.iter();
        Rows {
            rows,
            launches: sources
                .filter_map(|it| Some((it.launch_id.as_str(), workspaces.get(&it.pane_id)?)))
                .collect(),
            withdrawn,
        }
    }
}

impl Tracker {
    /// Compare one admitted report with the previous samples of its accounts.
    pub(in crate::registry) fn observe(&mut self, source: &UsageSource, workspace: Option<&str>) {
        for usage in &source.report.accounts {
            if self.is_full() {
                // The baseline stays, so a later reading can still show the same change.
                crate::diagnostics::record("usage.events", None, "queue full");
                return;
            }
            let UsageObservation::Available { windows, .. } = &usage.observation else {
                continue;
            };
            let Some(quota) = Quota::of(usage) else {
                continue;
            };
            let samples: Vec<_> = windows
                .iter()
                .filter_map(|window| {
                    let identity = Identity::of(source.harness, &quota.provider_id, &window.id);
                    Sample::of(source, usage, window, identity)
                })
                .collect();
            if samples.is_empty() {
                continue;
            }
            let account = account_of(&mut self.accounts, &quota, usage);
            account.label.clone_from(&usage.account.account_label);
            let reporter = workspace.filter(|_| quota.selected_by(source));
            account.workspaces.extend(reporter.map(str::to_owned));
            if let Some(change) = account.compare(&samples, &mut self.last_advisory) {
                let workspaces = match change.audience {
                    Audience::Reset(_) => account.workspaces.clone(),
                    _ => reporter.map(str::to_owned).into_iter().collect(),
                };
                let notice = self.notice(quota, change, workspaces);
                self.pending.push(notice);
            }
        }
    }

    pub(in crate::registry) fn queue_update(&mut self, update: Option<RowUpdate>) {
        self.updates.extend(update);
    }

    pub(in crate::registry) fn next_update(&mut self) -> Option<RowUpdate> {
        self.updates.pop_front()
    }

    /// Compare the Summary groups that a report without a verified account changed.
    pub(in crate::registry) fn observe_rows(&mut self, rows: &Rows<'_>) {
        for quota in &rows.withdrawn {
            self.accounts.remove(quota);
        }
        for row in &rows.rows {
            self.observe_row(row, &rows.launches);
        }
    }

    fn observe_row(&mut self, row: &Row<'_>, launches: &BTreeMap<&str, &String>) {
        let families: BTreeSet<_> = row
            .members
            .iter()
            .filter_map(|quota| Some(self.accounts.get(quota)?.family))
            .collect();
        let family = families.first().copied().unwrap_or_else(|| {
            self.last_family += 1;
            self.last_family
        });
        if families.len() > 1 {
            for account in self.accounts.values_mut() {
                if families.contains(&account.family) {
                    account.family = family;
                }
            }
        }
        for (quota, usage, samples) in &row.changed {
            if self.is_full() {
                // As above, a later reading can still show the same change.
                crate::diagnostics::record("usage.events", None, "queue full");
                return;
            }
            let label = &usage.account.account_label;
            let account = account_of(&mut self.accounts, quota, usage);
            account.family = family;
            if account.label.is_some() && label.is_some() && account.label != *label {
                // Another login. What it used before proves nothing about this one.
                account.windows.clear();
            }
            if label.is_some() {
                account.label.clone_from(label);
            }
            account.workspaces.extend(row.workspaces.iter().cloned());
            let known: Vec<_> = samples
                .iter()
                .map(|sample| {
                    let window = account.windows.get(&sample.identity.key);
                    (
                        window.and_then(|window| window.ends_at_ms),
                        window.map_or(0, |window| window.advisory),
                    )
                })
                .collect();
            let mut workspaces = row.workspaces.clone();
            let mut samples = samples.clone();
            for (sample, (end, _)) in samples.iter_mut().zip(&known) {
                let end = sample.window.resets_at_ms.or(*end);
                let key = &sample.identity.key;
                for (peer, _, window) in peers(&mut self.accounts, quota, family, key, end) {
                    sample.peers = sample.peers.merge(window.announced);
                    // It won't make its own event for this period, so it shares this one.
                    if let Holder::Launch { launch_id, .. } = &peer.holder {
                        let workspace = launches.get(launch_id.as_str());
                        workspaces.extend(workspace.map(|it| (*it).clone()));
                    }
                }
                if end.is_none() {
                    // Without a period, only what is shown as one group now is the same.
                    for member in row.members.iter().filter(|member| *member != quota) {
                        let account = self.accounts.get(member);
                        if let Some(window) = account.and_then(|it| it.windows.get(key))
                            && window.ends_at_ms.is_none()
                        {
                            sample.peers = sample.peers.merge(window.announced);
                        }
                    }
                }
            }
            let account = self.accounts.get_mut(quota).expect("tracked group");
            let change = account.compare(&samples, &mut self.last_advisory);
            if let Some(Change {
                audience: Audience::Reset(_),
                ..
            }) = change
            {
                workspaces.extend(account.workspaces.iter().cloned());
            }
            for (sample, (old, advisory)) in samples.iter().zip(known) {
                let key = &sample.identity.key;
                let window = &self.accounts[quota].windows.get(key);
                let ended = window.is_some_and(|window| {
                    window.announced.reset && window.sampled_at_ms == sample.at_ms
                }) && old
                    .zip(sample.window.resets_at_ms)
                    .is_some_and(|(old, end)| end > old.saturating_add(RESET_JITTER_MS));
                if !ended {
                    continue;
                }
                // A member that hasn't measured the new period has nothing due anymore.
                for (_, _, window) in peers(&mut self.accounts, quota, family, key, old) {
                    window.timer = Timer::Reported;
                    if window.advisory == advisory {
                        self.last_advisory += 1;
                        window.advisory = self.last_advisory;
                    }
                }
            }
            if let Some(change) = change {
                let notice = self.notice(quota.clone(), change, workspaces);
                self.pending.push(notice);
            }
        }
    }

    fn is_full(&self) -> bool {
        self.pending.len() + self.in_flight >= MAX_PENDING
    }

    /// Take what changed since the last call, then the resets that are due if there's room.
    /// They keep their places in the queue until [`Self::release`].
    pub(in crate::registry) fn take(&mut self, now_ms: u64) -> Vec<Notice> {
        let mut notices = std::mem::take(&mut self.pending);
        let due: Vec<_> = self
            .accounts
            .iter()
            .flat_map(|(quota, account)| {
                let windows = account.windows.iter();
                windows
                    .filter(|(_, window)| window.reports_at().is_some_and(|at| at <= now_ms))
                    .map(|(key, _)| (quota.clone(), key.clone()))
            })
            .collect();
        for (quota, key) in due {
            if notices.len() >= MAX_PENDING {
                break;
            }
            let account = self.accounts.get_mut(&quota).expect("due account");
            let window = account.windows.get_mut(&key).expect("due window");
            let Some(end) = window.ends_at_ms.filter(|_| window.timer == Timer::Armed) else {
                continue;
            };
            window.timer = Timer::Reported;
            let advisory = window.advisory;
            let at = instant(end).map_or_else(String::new, |at| format!(" at {at}"));
            let change = Change {
                kind: EVENT_USAGE_RESET_DUE,
                audience: Audience::Due(advisory),
                title: "Usage reset due".into(),
                entries: vec![(
                    key.clone(),
                    format!("{key}@{}", end / RESET_JITTER_MS),
                    format!(
                        "{}: reset was due{at}, no reading confirms it yet",
                        escape(&window.label)
                    ),
                )],
            };
            let mut workspaces = account.workspaces.clone();
            let family = account.family;
            // One advisory covers the members of a group that share this period.
            for (_, others, window) in peers(&mut self.accounts, &quota, family, &key, Some(end)) {
                window.timer = Timer::Reported;
                window.advisory = advisory;
                workspaces.extend(others.iter().cloned());
            }
            notices.push(self.notice(quota, change, workspaces));
        }
        self.in_flight = notices.len();
        notices
    }

    /// Finish with the taken notices and put back those that a destination had no room for.
    /// A queue that stays full leaves baselines and due resets alone, so nothing is lost.
    pub(in crate::registry) fn release(&mut self, mut held: Vec<Notice>) {
        self.in_flight = 0;
        held.retain(|notice| match notice.audience {
            Audience::Due(advisory) => self.is_current(advisory),
            _ => true,
        });
        self.pending.splice(0..0, held);
    }

    pub(in crate::registry) fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Next time [`Self::take`] has a scheduled reset to report, in Unix milliseconds.
    /// While the queue is full, the retry of the blocked events comes first.
    pub(in crate::registry) fn next_due_ms(&self) -> Option<u64> {
        if self.is_full() {
            return None;
        }
        self.accounts
            .values()
            .flat_map(|account| account.windows.values())
            .filter_map(Window::reports_at)
            .min()
    }

    /// Drop closed workspaces.
    pub(in crate::registry) fn retain_workspaces(&mut self, open: impl Fn(&str) -> bool) {
        for account in self.accounts.values_mut() {
            account.workspaces.retain(|workspace| open(workspace));
        }
    }

    /// Whether nothing has confirmed or rescheduled this reset since it was due.
    pub(in crate::registry) fn is_current(&self, advisory: u64) -> bool {
        self.accounts
            .values()
            .flat_map(|account| account.windows.values())
            .any(|window| window.advisory == advisory)
    }

    /// Remember that a workspace's Coordinator was woken for a scheduled reset.
    pub(in crate::registry) fn advised(&mut self, advisory: u64, workspace: &str) {
        let workspaces = self.advised.entry(advisory).or_default();
        workspaces.insert(workspace.to_owned());
        if self.advised.len() > MAX_ADVISED {
            self.advised.pop_first();
        }
    }

    /// Whether a workspace's Coordinator was woken for each of these scheduled resets.
    pub(in crate::registry) fn was_advised(&self, advisories: &[u64], workspace: &str) -> bool {
        advisories.iter().all(|advisory| {
            self.advised
                .get(advisory)
                .is_some_and(|workspaces| workspaces.contains(workspace))
        })
    }

    fn notice(&self, quota: Quota, change: Change, workspaces: BTreeSet<String>) -> Notice {
        let account = &self.accounts[&quota];
        let shared = self
            .accounts
            .keys()
            .filter(|other| {
                other.provider_id == quota.provider_id && other.is_verified() == quota.is_verified()
            })
            .count()
            > 1;
        let mut text = format!("**{}:** {}", change.title, escape(&account.provider_name));
        if let Some(label) = account.label.as_ref().filter(|_| shared) {
            text.push_str(&format!(" ({})", escape(label)));
        }
        text.push_str(match quota.holder {
            Holder::Account(_) => "",
            Holder::Profile(_) => ", local profile",
            Holder::Assumed | Holder::Launch { .. } => ", unverified account",
        });
        text.push('\n');
        let mut windows = BTreeSet::new();
        let mut parts = Vec::new();
        let count = change.entries.len();
        for (index, (key, part, line)) in change.entries.into_iter().enumerate() {
            if index < MAX_LINES {
                text.push_str(&format!("\n- {line}"));
            }
            windows.insert(key);
            parts.push(part);
        }
        if count > MAX_LINES {
            text.push_str(&format!("\n- and {} more", count - MAX_LINES));
        }
        Notice {
            event: NewEvent {
                kind: change.kind,
                id: quota.event_id(change.kind, &parts),
                url: None,
                text,
            },
            audience: change.audience,
            windows,
            workspaces,
            held: !quota.is_verified(),
            quota,
        }
    }
}

impl Window {
    /// When its scheduled end is reported, if the period had any use.
    fn reports_at(&self) -> Option<u64> {
        self.ends_at_ms
            .filter(|_| self.timer == Timer::Armed && self.peak > 0.0)?
            .checked_add(RESET_GRACE_MS)
    }
}

#[cfg(test)]
#[path = "events_tests.rs"]
mod tests;
