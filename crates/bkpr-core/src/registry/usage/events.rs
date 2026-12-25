//! One-shot allowance transitions derived from successive native usage samples.
//!
//! Reports are compared in admission order. The first sample of a window is a silent
//! baseline, and only a later native measurement moves its amount: an older one that
//! arrives late is ignored rather than inserted into the past.
use super::super::ci::escape;
use super::Revision;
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
/// Baselines kept after their last report is gone, for verified accounts and separately
/// for the others. Report admission bounds the live ones.
const MAX_RETIRED_ACCOUNTS: usize = 64;
/// The same for the windows of one account.
const MAX_RETIRED_WINDOWS: usize = 64;
/// Periods that a family remembers without a member in them, over all its windows.
const MAX_PAST_PERIODS: usize = 64;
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
    /// The Coordinator, unless it already heard that each of these resets was due, from any
    /// of the advisories for it.
    Reset(Vec<BTreeSet<u64>>),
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
    /// Period of the family that the amount and the scheduled end belong to. None for a
    /// verified account.
    period: Option<u64>,
    timer: Timer,
    /// Identifies this schedule, so that an advisory for a replaced one can be dropped.
    advisory: u64,
    /// Highest fraction that this period made an event of, by any member of the family.
    announced: f64,
}

/// What a member of a row shows for a window now.
struct Shown {
    /// Its place in the members of the row.
    member: usize,
    length_ms: Option<u64>,
    ends_at_ms: Option<u64>,
    at_ms: u64,
}

/// What the family of a sample already made of the periods it compares.
#[derive(Clone, Default)]
struct Announced {
    /// Highest fraction that the sample's period made an event of.
    used: f64,
    /// Latest measurement of that period. An older one that arrives late is ignored.
    measured_at_ms: u64,
    /// Whether everyone concerned heard that the previous period ended.
    ended: bool,
    /// Advisories for the scheduled end of the previous period.
    due: BTreeSet<u64>,
}

/// Holders that Summary has shown as one group. It owns what they announced, so that
/// neither a member that leaves nor one that catches up repeats it. Dropped with its last
/// member.
struct Family {
    provider_id: String,
    /// Periods of each window.
    windows: BTreeMap<String, Vec<Period>>,
}

/// One period of a window, whoever measured it.
struct Period {
    /// Unique among all families.
    id: u64,
    /// Earliest and latest scheduled end that its members were linked with, never further
    /// apart than the jitter. None if they don't tell one.
    ends: Option<(u64, u64)>,
    /// Windows of different lengths never share a period, nor does one that doesn't tell it
    /// with one that does. Summary doesn't show those as one row either.
    duration_ms: Option<u64>,
    measured_at_ms: u64,
    /// Highest fraction that made an event.
    used: f64,
    /// When that fraction was measured.
    used_at_ms: u64,
    /// Whether it's the only holder's own, because its reading could be in several others
    /// or in none that is known. Nobody else ever joins it.
    local: bool,
    /// Workspaces told that it ended. None when a member moved on silently.
    confirmed: Option<BTreeSet<String>>,
    /// Its advisories and where each one goes. Families that join can have one each.
    due: BTreeMap<u64, BTreeSet<String>>,
    /// Where the launches that reported this window during the period were.
    workspaces: BTreeSet<String>,
}

impl Family {
    fn periods(&self, key: &str) -> &[Period] {
        self.windows.get(key).map_or(&[], Vec::as_slice)
    }

    fn get(&self, key: &str, id: u64) -> Option<&Period> {
        self.periods(key).iter().find(|period| period.id == id)
    }

    fn get_mut(&mut self, key: &str, id: u64) -> Option<&mut Period> {
        let mut periods = self.windows.get_mut(key)?.iter_mut();
        periods.find(|period| period.id == id)
    }

    fn add(&mut self, key: &str, reading: &Shown, local: bool, last_period: &mut u64) -> u64 {
        *last_period += 1;
        let period = Period {
            id: *last_period,
            ends: reading.ends_at_ms.map(|end| (end, end)),
            duration_ms: reading.length_ms,
            measured_at_ms: 0,
            used: 0.0,
            used_at_ms: 0,
            local,
            confirmed: None,
            due: BTreeMap::new(),
            workspaces: BTreeSet::new(),
        };
        if let Some(periods) = self.windows.get_mut(key) {
            periods.push(period);
        } else {
            self.windows.insert(key.to_owned(), vec![period]);
        }
        *last_period
    }

    /// Take the periods of another family. Two become one only if neither could be a third.
    /// Returns the new IDs of those.
    fn absorb(&mut self, other: Self) -> BTreeMap<u64, u64> {
        let mut renamed = BTreeMap::new();
        for (key, periods) in other.windows {
            let known = self.windows.entry(key).or_default();
            let mut pairs = Vec::new();
            for period in &periods {
                let only_match = |period: &Period| {
                    let mut found = known
                        .iter()
                        .chain(&periods)
                        .filter(|other| other.id != period.id && other.joins(period));
                    found.next().filter(|_| found.next().is_none())
                };
                if let Some(same) = only_match(period)
                    && only_match(same).is_some_and(|other| other.id == period.id)
                {
                    pairs.push((period.id, same.id));
                }
            }
            for period in periods {
                let same = pairs.iter().find(|(id, _)| *id == period.id);
                let same = same.and_then(|(_, id)| known.iter_mut().find(|same| same.id == *id));
                if let Some(same) = same {
                    renamed.insert(period.id, same.id);
                    same.absorb(period);
                } else {
                    known.push(period);
                }
            }
        }
        renamed
    }
}

impl Period {
    /// Whether a reading can be in it, together with all of its members.
    fn fits(&self, reading: &Shown) -> bool {
        self.duration_ms == reading.length_ms
            && match (self.ends, reading.ends_at_ms) {
                (Some((first, last)), Some(end)) => {
                    last.max(end) - first.min(end) <= RESET_JITTER_MS
                }
                (Some(_), None) => self.covers(reading.at_ms),
                (None, end) => end.is_none(),
            }
    }

    /// Whether something measured then is inside it, as far as its ends tell.
    fn covers(&self, at_ms: u64) -> bool {
        self.ends
            .is_none_or(|(first, last)| at_ms < last && has_begun(self.duration_ms, first, at_ms))
    }

    /// Whether the ends alone tell that both are the same.
    fn joins(&self, other: &Self) -> bool {
        !self.local
            && !other.local
            && self.duration_ms == other.duration_ms
            && self.ends.is_some()
            && other.ends.is_some()
            && self.is_near(other)
    }

    /// Whether no known ends tell them apart.
    fn is_near(&self, other: &Self) -> bool {
        self.ends.zip(other.ends).is_none_or(|(ends, others)| {
            ends.1.max(others.1) - ends.0.min(others.0) <= RESET_JITTER_MS
        })
    }

    fn widen(&mut self, end: Option<u64>) {
        if let Some(((first, last), end)) = self.ends.zip(end) {
            self.ends = Some((first.min(end), last.max(end)));
        }
    }

    fn absorb(&mut self, other: Self) {
        self.widen(other.ends.map(|(first, _)| first));
        self.widen(other.ends.map(|(_, last)| last));
        self.measured_at_ms = self.measured_at_ms.max(other.measured_at_ms);
        // One without an end can have made its event before this one began.
        if other.used > self.used && (other.ends.is_some() || self.covers(other.used_at_ms)) {
            self.used = other.used;
            self.used_at_ms = other.used_at_ms;
        }
        self.workspaces.extend(other.workspaces);
        self.take_receipts(other.confirmed, other.due);
    }

    fn take_receipts(
        &mut self,
        confirmed: Option<BTreeSet<String>>,
        due: BTreeMap<u64, BTreeSet<String>>,
    ) {
        if let Some(told) = confirmed {
            self.confirmed.get_or_insert_default().extend(told);
        }
        for (advisory, workspaces) in due {
            self.due.entry(advisory).or_default().extend(workspaces);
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
    /// Nothing for a verified account, which has no family.
    family: Announced,
}

struct Account {
    /// None for a verified account.
    family: Option<u64>,
    provider_name: String,
    label: Option<String>,
    /// Period that the current report of each window is in, also if it was measured too
    /// early to change the amount. Decided once per update, and all that relates members.
    links: BTreeMap<String, u64>,
    /// Where a verified account was used. Families know it per window.
    workspaces: BTreeSet<String>,
    windows: BTreeMap<String, Window>,
    sampled_at_ms: u64,
    /// The launch still runs, but its report doesn't identify this holder anymore. That
    /// can be a failed reading, so the baseline waits. Nothing is due meanwhile.
    dormant: bool,
}

/// Bounded baselines, kept while their launches come and go, and the notices that the
/// event worker hasn't taken yet.
#[derive(Default)]
pub(in crate::registry) struct Tracker {
    accounts: BTreeMap<Quota, Account>,
    pending: Vec<Notice>,
    /// Revisions to compare. Each reporting request adds one, then empties the queue.
    updates: VecDeque<RowUpdate>,
    /// Providers of the revision that is being compared now.
    comparing: BTreeSet<String>,
    families: BTreeMap<u64, Family>,
    last_family: u64,
    last_period: u64,
    /// Notices taken but not released yet, which still occupy the queue.
    in_flight: usize,
    last_advisory: u64,
    /// Workspaces whose Coordinator was woken for an advisory.
    advised: BTreeMap<u64, BTreeSet<String>>,
}

/// Whether two windows can have the same length.
fn same_length(left: Option<u64>, right: Option<u64>) -> bool {
    left.zip(right).is_none_or(|(left, right)| left == right)
}

/// Whether the period that ends then can have started by this time.
fn has_begun(length_ms: Option<u64>, end: u64, at_ms: u64) -> bool {
    let start = length_ms.and_then(|length_ms| end.checked_sub(length_ms));
    start.is_none_or(|start| start <= at_ms.saturating_add(CLOCK_SLACK_MS))
}

fn duration_ms(window: &UsageWindow) -> Option<u64> {
    window.duration_seconds?.checked_mul(1000)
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
            family: Announced::default(),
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
        duration_ms(self.window)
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
            period: None,
            timer: Timer::Off,
            advisory: 0,
            announced: sample.family.used,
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
        has_begun(self.duration_ms, end, sample.at_ms)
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
    /// account that can be another login, so it's neither a correction nor an early reset.
    fn displaced(&self, sample: &Sample<'_>) -> bool {
        let Some((old, end)) = self.ends_at_ms.zip(sample.window.resets_at_ms) else {
            return false;
        };
        old.abs_diff(end) > RESET_JITTER_MS
            && self.covers(end, sample)
            && self.start(end).map_or(sample.at_ms < old, |start| {
                start.saturating_add(RESET_JITTER_MS) < old
            })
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
    /// Windows that reached a level.
    levels: Vec<String>,
    /// Windows that were reset, with the period of the family before.
    ended: Vec<(String, u64)>,
}

impl Account {
    fn compare(&mut self, samples: &[Sample<'_>], advisories: &mut u64) -> Option<Change> {
        let mut entries = Vec::new();
        let mut highest = None;
        let mut limited = BTreeSet::new();
        let mut resets = Vec::new();
        let mut levels = Vec::new();
        let mut ended = Vec::new();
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
            if sample.at_ms < sample.family.measured_at_ms {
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
            if self.family.is_some() && window.displaced(sample) {
                *window = Window::baseline(sample, advisories);
                continue;
            }
            let label = escape(&sample.window.label);
            let used = percent(sample.fraction);
            let mut before = level(window.peak);
            if window.ended(sample) {
                if window.peak > 0.0 && !sample.family.ended {
                    let mut advisories = sample.family.due.clone();
                    if advisories.is_empty() {
                        advisories.insert(window.advisory);
                    }
                    resets.push(advisories);
                    ended.extend(window.period.map(|period| (key.clone(), period)));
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
                window.announced = 0.0;
            } else if window.ends_at_ms.is_none() && window.began_since(sample) {
                // The old period had no known end, so this isn't a confirmed reset.
                before = level(sample.fraction);
                window.peak = sample.fraction;
                window.announced = 0.0;
            }
            if sample.family.used > window.announced {
                window.announced = sample.family.used;
            }
            before = before.max(level(window.announced));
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
                window.announced = sample.fraction;
                levels.push(key.clone());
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
            levels,
            ended,
        })
    }

    fn add(&mut self, sample: &Sample<'_>, advisories: &mut u64) {
        self.windows.insert(
            sample.identity.key.clone(),
            Window::baseline(sample, advisories),
        );
    }
}

fn windows(usage: &AccountUsage) -> &[UsageWindow] {
    match &usage.observation {
        UsageObservation::Available { windows, .. } => windows,
        UsageObservation::Unavailable { .. } => &[],
    }
}

fn account_of<'a>(
    accounts: &'a mut BTreeMap<Quota, Account>,
    quota: &Quota,
    usage: &AccountUsage,
) -> &'a mut Account {
    accounts.entry(quota.clone()).or_insert_with(|| Account {
        family: None,
        provider_name: usage.account.provider_name.clone(),
        label: None,
        links: BTreeMap::new(),
        workspaces: BTreeSet::new(),
        windows: BTreeMap::new(),
        sampled_at_ms: 0,
        dormant: false,
    })
}

/// The oldest entries beyond the newest `keep`.
fn oldest<T: Ord>(mut entries: Vec<(u64, T)>, keep: usize) -> impl Iterator<Item = T> {
    entries.sort_unstable();
    let excess = entries.len().saturating_sub(keep);
    entries.into_iter().take(excess).map(|(_, entry)| entry)
}

/// An accepted revision whose groups without a verified account may have changed.
pub(in crate::registry) struct RowUpdate {
    revision: Arc<Revision>,
    /// New report, or none when launches exited.
    source: Option<Arc<UsageSource>>,
    /// Reports that this revision doesn't have anymore.
    previous: Vec<Arc<UsageSource>>,
}

/// Those groups, resolved without holding the tracker.
pub(in crate::registry) struct Rows<'a> {
    update: &'a RowUpdate,
    rows: Vec<Row<'a>>,
    /// Every holder that this revision reports.
    reported: BTreeSet<Quota>,
    /// Holders in the reports that were replaced.
    previous: BTreeSet<Quota>,
    /// Workspace of each pane.
    workspaces: &'a BTreeMap<String, String>,
}

/// One displayed Summary group.
struct Row<'a> {
    /// In order, without duplicates.
    members: Vec<Quota>,
    /// Members whose displayed readings can have changed. When a shared one loses the
    /// report that was shown, these are the readings of another launch.
    changed: Vec<(Quota, &'a AccountUsage, Vec<Sample<'a>>)>,
    /// Every window that its launches report, by ID. That includes readings that aren't
    /// displayed.
    users: BTreeMap<&'a str, Vec<User<'a>>>,
    /// What each member shows for a window.
    shown: BTreeMap<&'a str, Vec<Shown>>,
}

/// A launch that reports a window.
struct User<'a> {
    /// Its holder in the members of the row.
    member: usize,
    window: &'a UsageWindow,
    /// Where it is now.
    workspace: &'a String,
}

/// Whether its exit can show the reading of another launch in the same row.
pub(super) fn shares_a_row(source: &UsageSource) -> bool {
    unverified(source).any(|usage| {
        !matches!(
            Quota::unverified(source, usage).holder,
            Holder::Launch { .. }
        )
    })
}

fn is_unverified(usage: &&AccountUsage) -> bool {
    usage.account.account_id.is_none()
}

fn unverified(source: &UsageSource) -> impl Iterator<Item = &AccountUsage> {
    source.report.accounts.iter().filter(is_unverified)
}

impl RowUpdate {
    /// The revision must be the one that published this source.
    pub(in crate::registry) fn new(
        revision: &Arc<Revision>,
        source: &Arc<UsageSource>,
        previous: Option<Arc<UsageSource>>,
    ) -> Self {
        Self {
            revision: Arc::clone(revision),
            source: Some(Arc::clone(source)),
            previous: previous.into_iter().collect(),
        }
    }

    /// Launches that exited in this order, all of them before the revision.
    pub(in crate::registry) fn exited(
        revision: Arc<Revision>,
        previous: Vec<Arc<UsageSource>>,
    ) -> Self {
        Self {
            revision,
            source: None,
            previous,
        }
    }

    /// Changes to compare one after the other. Every exit can show a reading that the next
    /// one hides again, so each gets the revision between them.
    pub(in crate::registry) fn steps(self) -> impl Iterator<Item = Self> {
        let count = if self.source.is_some() {
            1
        } else {
            self.previous.len()
        };
        (0..count).map(move |index| {
            if self.source.is_some() {
                return Self {
                    revision: Arc::clone(&self.revision),
                    source: self.source.clone(),
                    previous: self.previous.clone(),
                };
            }
            Self {
                revision: self.revision.with(&self.previous[index + 1..]),
                source: None,
                previous: vec![Arc::clone(&self.previous[index])],
            }
        })
    }

    /// Providers whose groups it can change.
    fn providers(&self) -> impl Iterator<Item = &String> {
        self.source
            .iter()
            .chain(&self.previous)
            .flat_map(|source| unverified(source))
            .map(|usage| &usage.account.provider_id)
    }

    /// Resolve its groups the way Summary shows them, given the workspace of each pane.
    pub(in crate::registry) fn rows<'a>(
        &'a self,
        workspaces: &'a BTreeMap<String, String>,
    ) -> Rows<'a> {
        let quotas = |source: &'a Arc<UsageSource>| {
            unverified(source).map(|usage| Quota::unverified(source, usage))
        };
        let previous: BTreeSet<_> = self.previous.iter().flat_map(quotas).collect();
        let current: BTreeSet<_> = self.source.iter().flat_map(quotas).collect();
        let reporter = self.source.as_ref().map(|source| &source.launch_id);
        let mut reported = BTreeSet::new();
        let mut rows = Vec::new();
        // Verified reports have no row, and can only replace holders of their own launch.
        let concerned = !previous.is_empty() || !current.is_empty();
        let summaries = concerned.then(|| self.revision.summaries());
        let displayed = summaries
            .into_iter()
            .flat_map(|summaries| summaries.unverified(&self.revision.sources));
        for row in displayed {
            let holders: Vec<_> = row
                .reports
                .iter()
                .map(|(source, usage)| Quota::unverified(source, usage))
                .collect();
            let mut members = holders.clone();
            members.sort_unstable();
            members.dedup();
            reported.extend(members.iter().cloned());
            let concerned = |quota| previous.contains(quota) || current.contains(quota);
            if !members.iter().any(concerned) {
                continue;
            }
            let mut changed: Vec<(Quota, _, Vec<_>)> = Vec::new();
            for (&(source, usage), quota) in row.reports.iter().zip(&holders) {
                if changed.iter().any(|(other, _, _)| other == quota) {
                    continue;
                }
                let samples = if !matches!(quota.holder, Holder::Launch { .. }) {
                    row.windows
                        .iter()
                        .filter_map(|(source, usage, window)| {
                            Sample::unverified(source, usage, window)
                        })
                        .collect()
                } else if reporter == Some(&source.launch_id) {
                    // Equal members show the same amounts, each measured at its own time.
                    windows(usage)
                        .iter()
                        .filter_map(|window| Sample::unverified(source, usage, window))
                        .collect()
                } else {
                    continue;
                };
                changed.push((quota.clone(), usage, samples));
            }
            let mut users = BTreeMap::<_, Vec<_>>::new();
            for ((source, usage), quota) in row.reports.iter().zip(&holders) {
                let workspace = workspaces.get(&source.pane_id);
                let member = members.binary_search(quota).expect("member of its row");
                for window in windows(usage) {
                    let users = users.entry(window.id.as_str()).or_default();
                    users.extend(workspace.map(|workspace| User {
                        member,
                        window,
                        workspace,
                    }));
                }
            }
            let mut shown = BTreeMap::<_, Vec<_>>::new();
            let mut show = |quota, source: &UsageSource, usage: &AccountUsage, window| {
                let window: &'a UsageWindow = window;
                let at_ms = usage.window_sample_at_ms(window);
                if at_ms != 0 && at_ms <= source.observed_at_ms {
                    let member = members.binary_search(quota).expect("member of its row");
                    shown.entry(window.id.as_str()).or_default().push(Shown {
                        member,
                        length_ms: duration_ms(window),
                        ends_at_ms: window.resets_at_ms,
                        at_ms,
                    });
                }
            };
            for ((source, usage), quota) in row.reports.iter().zip(&holders) {
                if matches!(quota.holder, Holder::Launch { .. }) {
                    for window in windows(usage) {
                        show(quota, source, usage, window);
                    }
                }
            }
            for quota in &members {
                if !matches!(quota.holder, Holder::Launch { .. }) {
                    for (source, usage, window) in &row.windows {
                        show(quota, source, usage, window);
                    }
                }
            }
            rows.push(Row {
                members,
                changed,
                users,
                shown,
            });
        }
        Rows {
            update: self,
            rows,
            reported,
            previous,
            workspaces,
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

    /// Forget the oldest baselines that no report of this revision has anymore.
    pub(in crate::registry) fn retire(&mut self, verified: bool, revision: &Revision) {
        let same_kind = |quota: &Quota| quota.is_verified() == verified;
        let tracked = self.accounts.keys().filter(|quota| same_kind(quota));
        let crowded = tracked.count() > MAX_RETIRED_ACCOUNTS
            || self.accounts.iter().any(|(quota, account)| {
                same_kind(quota) && account.windows.len() > MAX_RETIRED_WINDOWS
            });
        if !crowded {
            return;
        }
        let mut live = BTreeMap::<_, BTreeSet<_>>::new();
        for source in revision.sources.iter() {
            for usage in &source.report.accounts {
                let quota = Quota::of(usage).unwrap_or_else(|| Quota::unverified(source, usage));
                if !same_kind(&quota) {
                    continue;
                }
                let provider_id = &usage.account.provider_id;
                live.entry(quota)
                    .or_default()
                    .extend(windows(usage).iter().map(|window| {
                        if verified {
                            Identity::of(source.harness, provider_id, &window.id).key
                        } else {
                            window.id.clone()
                        }
                    }));
            }
        }
        let retired = self
            .accounts
            .iter()
            .filter(|(quota, _)| same_kind(quota) && !live.contains_key(quota))
            .map(|(quota, account)| (account.sampled_at_ms, quota.clone()));
        for quota in oldest(retired.collect(), MAX_RETIRED_ACCOUNTS) {
            self.accounts.remove(&quota);
        }
        for (quota, account) in &mut self.accounts {
            if !same_kind(quota) || account.windows.len() <= MAX_RETIRED_WINDOWS {
                continue;
            }
            let live = live.get(quota);
            let retired = account
                .windows
                .iter()
                .filter(|(key, _)| live.is_none_or(|live| !live.contains(*key)))
                .map(|(key, window)| (window.sampled_at_ms, key.clone()));
            for key in oldest(retired.collect(), MAX_RETIRED_WINDOWS) {
                account.windows.remove(&key);
            }
        }
    }

    pub(in crate::registry) fn queue_update(&mut self, update: RowUpdate) {
        self.updates.push_back(update);
    }

    pub(in crate::registry) fn queue_exited(
        &mut self,
        exited: Option<(Arc<Revision>, Vec<Arc<UsageSource>>)>,
    ) {
        if let Some((revision, previous)) = exited {
            self.queue_update(RowUpdate::exited(revision, previous));
        }
    }

    /// Start comparing the next update, which counts as unsettled until the next call.
    pub(in crate::registry) fn next_update(&mut self) -> Option<RowUpdate> {
        let update = self.updates.pop_front();
        self.comparing = update
            .iter()
            .flat_map(RowUpdate::providers)
            .cloned()
            .collect();
        update
    }

    /// Compare the Summary groups that a report without a verified account changed.
    pub(in crate::registry) fn observe_rows(&mut self, rows: &Rows<'_>) {
        self.withdraw(rows);
        for row in &rows.rows {
            self.observe_row(row, rows);
        }
        self.retire(false, &rows.update.revision);
        self.prune_families();
    }

    /// Forget the holders that a new report replaces by other ones, for example after a
    /// login that identifies the account. Others that it doesn't mention are kept aside,
    /// since a failed reading can leave out who it's for.
    fn withdraw(&mut self, rows: &Rows<'_>) {
        let Some(source) = &rows.update.source else {
            return;
        };
        let identified: BTreeSet<_> = source
            .report
            .accounts
            .iter()
            .filter(|usage| match &usage.account.account_id {
                Some(_) => !rows
                    .update
                    .previous
                    .iter()
                    .flat_map(|source| &source.report.accounts)
                    .any(|other| Quota::of(other) == Quota::of(usage)),
                None => {
                    let quota = Quota::unverified(source, usage);
                    (usage.account.local_id.is_some() || !windows(usage).is_empty())
                        && !self.accounts.contains_key(&quota)
                        && !rows.previous.contains(&quota)
                }
            })
            .map(|usage| &usage.account.provider_id)
            .collect();
        self.accounts.retain(|quota, account| {
            let of_launch = matches!(
                &quota.holder,
                Holder::Launch { launch_id, .. } if *launch_id == source.launch_id
            );
            if quota.is_verified()
                || rows.reported.contains(quota)
                || !of_launch && !rows.previous.contains(quota)
            {
                return true;
            }
            account.dormant = true;
            !identified.contains(&quota.provider_id)
        });
    }

    /// Common family of a displayed group, joining the ones its members had.
    fn family_of(&mut self, row: &Row<'_>) -> Option<u64> {
        let members = row.members.iter();
        let families: BTreeSet<_> = members
            .filter_map(|quota| self.accounts.get(quota)?.family)
            .collect();
        let mut families = families.into_iter();
        let Some(family) = families.next() else {
            let (quota, ..) = row
                .changed
                .iter()
                .find(|(.., samples)| !samples.is_empty())?;
            self.last_family += 1;
            let family = Family {
                provider_id: quota.provider_id.clone(),
                windows: BTreeMap::new(),
            };
            self.families.insert(self.last_family, family);
            return Some(self.last_family);
        };
        for other in families {
            self.join(family, other);
        }
        Some(family)
    }

    /// Move the members and periods of another family into this one.
    fn join(&mut self, family: u64, other: u64) {
        let joined = self.families.remove(&other).expect("tracked family");
        let known = self.families.get_mut(&family).expect("tracked family");
        let renamed = known.absorb(joined);
        for account in self.accounts.values_mut() {
            if account.family != Some(other) {
                continue;
            }
            account.family = Some(family);
            for window in account.windows.values_mut() {
                let period = window.period.map(|id| *renamed.get(&id).unwrap_or(&id));
                window.period = period;
            }
            for link in account.links.values_mut() {
                *link = *renamed.get(link).unwrap_or(link);
            }
        }
    }

    fn observe_row(&mut self, row: &Row<'_>, rows: &Rows<'_>) {
        for quota in &row.members {
            if let Some(account) = self.accounts.get_mut(quota) {
                account.dormant = false;
            }
        }
        let Some(id) = self.family_of(row) else {
            return;
        };
        for (quota, usage, samples) in &row.changed {
            if !samples.is_empty() {
                account_of(&mut self.accounts, quota, usage).family = Some(id);
            }
        }
        self.link_row(id, row);
        for (quota, usage, samples) in &row.changed {
            if !samples.is_empty() {
                if self.is_full() {
                    // As above, a later reading can still show the same change.
                    crate::diagnostics::record("usage.events", None, "queue full");
                    return;
                }
                self.observe_member(id, quota, usage, samples, rows);
            }
        }
    }

    /// Link what each member shows to a period, before anything is compared. The first of
    /// these that applies: the period it was in, the only one that the row is in, the only
    /// one of the family that it fits, a new one if there's none. Else it's kept local.
    fn link_row(&mut self, id: u64, row: &Row<'_>) {
        for (&key, shown) in &row.shown {
            let mut readings = Vec::new();
            for reading in shown {
                let Some(account) = self.accounts.get(&row.members[reading.member]) else {
                    continue;
                };
                let window = account.windows.get(key);
                let link = account.links.get(key).copied();
                let known = window.and_then(|window| window.duration_ms);
                let length_ms = reading.length_ms.or(known);
                let reading = Shown {
                    length_ms,
                    // The amount can't be in a period that hadn't begun.
                    ends_at_ms: reading
                        .ends_at_ms
                        .filter(|end| has_begun(length_ms, *end, reading.at_ms)),
                    ..*reading
                };
                readings.push((reading, link));
            }
            readings.sort_by_key(|(reading, _)| {
                let end = reading.ends_at_ms;
                (end.is_none(), end, reading.length_ms, reading.member)
            });

            // Without an end, only the row tells that they are the same.
            let family = &self.families[&id];
            // It did show that measurement before, so older ones stay outdated.
            let mut left_at_ms = 0;
            for (_, link) in &mut readings {
                let undated = link.and_then(|link| family.get(key, link));
                if undated.is_some_and(|period| period.ends.is_none())
                    && self.accounts.iter().any(|(quota, account)| {
                        account.family == Some(id)
                            && account.links.get(key) == link.as_ref()
                            && row.members.binary_search(quota).is_err()
                    })
                {
                    let measured_at_ms = undated.map_or(0, |period| period.measured_at_ms);
                    left_at_ms = left_at_ms.max(measured_at_ms);
                    *link = None;
                }
            }

            let family = self.families.get_mut(&id).expect("family of the row");
            // Measurements of the members that stay in each period.
            let mut kept = BTreeMap::<u64, Vec<u64>>::new();
            let mut links = Vec::new();
            let mut others = Vec::new();
            for (reading, link) in readings {
                let period = link.and_then(|link| family.get_mut(key, link));
                match period.filter(|period| !period.local && period.fits(&reading)) {
                    Some(period) => {
                        period.widen(reading.ends_at_ms);
                        kept.entry(period.id).or_default().push(reading.at_ms);
                    }
                    None => others.push((reading, link)),
                }
            }
            let mut linked = self.coalesce(id, key, &kept);
            let family = self.families.get_mut(&id).expect("family of the row");
            let mut same = Vec::new();
            for (reading, held) in others {
                let mut row_links = linked.iter().copied();
                let of_row = row_links.next().filter(|_| row_links.next().is_none());
                let shared = |period: &&Period| !period.local && period.fits(&reading);
                let of_row = of_row
                    .and_then(|link| family.get(key, link))
                    .filter(shared)
                    .map(|period| period.id);
                let mut found = family.periods(key).iter().filter(shared);
                let found = (found.next().map(|period| period.id), found.next().is_some());
                let link = match (of_row, reading.ends_at_ms, found) {
                    (Some(link), ..) | (None, Some(_), (Some(link), false)) => Some(link),
                    (None, Some(_), (None, _)) => {
                        Some(family.add(key, &reading, false, &mut self.last_period))
                    }
                    (None, None, _) if linked.is_empty() => {
                        let link = family.add(key, &reading, false, &mut self.last_period);
                        let period = family.get_mut(key, link).expect("new period");
                        period.measured_at_ms = left_at_ms;
                        Some(link)
                    }
                    _ => None,
                };
                let own = held
                    .and_then(|held| family.get_mut(key, held))
                    .filter(|period| period.local && period.fits(&reading));
                let link = match (link, own) {
                    (Some(link), own) => {
                        // What it was told still counts.
                        let receipts = own.map(|own| {
                            if of_row == Some(link) {
                                same.push((own.id, link));
                            }
                            (own.confirmed.clone(), own.due.clone())
                        });
                        let period = family.get_mut(key, link).expect("linked period");
                        period.widen(reading.ends_at_ms);
                        if let Some((confirmed, due)) = receipts {
                            period.take_receipts(confirmed, due);
                        }
                        linked.insert(link);
                        link
                    }
                    (None, Some(own)) => {
                        own.widen(reading.ends_at_ms);
                        own.id
                    }
                    (None, None) => family.add(key, &reading, true, &mut self.last_period),
                };
                links.push((reading.member, link));
            }
            for (member, link) in links {
                let account = self.accounts.get_mut(&row.members[member]);
                let account = account.expect("tracked member");
                account.links.insert(key.to_owned(), link);
            }
            // The row shows that its own period was this one, so its level counts too.
            for (own, link) in same {
                let family = &self.families[&id];
                let near = family.get(key, own).zip(family.get(key, link));
                if near.is_some_and(|(own, link)| own.is_near(link)) {
                    self.merge(id, key, own, link);
                }
            }

            let family = self.families.get_mut(&id).expect("family of the row");
            for user in row.users.get(key).into_iter().flatten() {
                let account = self.accounts.get(&row.members[user.member]);
                let link = account.and_then(|account| account.links.get(key));
                if let Some(period) = link.and_then(|link| family.get_mut(key, *link))
                    && same_length(period.duration_ms, duration_ms(user.window))
                    && !period.workspaces.contains(user.workspace)
                {
                    period.workspaces.insert(user.workspace.clone());
                }
            }
        }
    }

    /// Join the periods without an end that the members of a row were in, into the only one
    /// of the row that has an end if there's one. With several of those, nothing tells
    /// which. Returns the periods that are left, given the measurements in each.
    fn coalesce(&mut self, id: u64, key: &str, kept: &BTreeMap<u64, Vec<u64>>) -> BTreeSet<u64> {
        let mut linked: BTreeSet<_> = kept.keys().copied().collect();
        let family = &self.families[&id];
        let periods = linked.iter().filter_map(|link| family.get(key, *link));
        let (dated, undated): (Vec<_>, Vec<_>) = periods.partition(|period| period.ends.is_some());
        let mut into: Vec<&Period> = match dated[..] {
            [] => Vec::new(),
            [dated] => vec![dated],
            _ => return linked,
        };
        let mut same = Vec::new();
        for period in undated {
            let target = into.iter().find(|target| {
                target.duration_ms == period.duration_ms
                    && kept[&period.id].iter().all(|at_ms| target.covers(*at_ms))
            });
            if let Some(target) = target {
                same.push((period.id, target.id));
            } else {
                into.push(period);
            }
        }
        for (from, to) in same {
            self.merge(id, key, from, to);
            linked.remove(&from);
        }
        linked
    }

    /// Make one period of two, for everyone in them.
    fn merge(&mut self, id: u64, key: &str, from: u64, to: u64) {
        let family = self.families.get_mut(&id).expect("tracked family");
        let Some(periods) = family.windows.get_mut(key) else {
            return;
        };
        let Some(index) = periods.iter().position(|period| period.id == from) else {
            return;
        };
        let joined = periods.remove(index);
        let kept = periods.iter_mut().find(|period| period.id == to);
        kept.expect("kept period").absorb(joined);
        for account in self.accounts.values_mut() {
            if account.family != Some(id) {
                continue;
            }
            let window = account.windows.get_mut(key);
            let period = window.and_then(|window| window.period.as_mut());
            for known in period.into_iter().chain(account.links.get_mut(key)) {
                if *known == from {
                    *known = to;
                }
            }
        }
    }

    /// Compare what a member reports with the period that it was linked to.
    fn observe_member(
        &mut self,
        id: u64,
        quota: &Quota,
        usage: &AccountUsage,
        samples: &[Sample<'_>],
        rows: &Rows<'_>,
    ) {
        let account = self.accounts.get_mut(quota).expect("tracked member");
        if usage.account.account_label.is_some() {
            account.label.clone_from(&usage.account.account_label);
        }
        let mut samples = samples.to_vec();
        for sample in &mut samples {
            let key = &sample.identity.key;
            let account = self.accounts.get_mut(quota).expect("tracked member");
            let link = account.links.get(key).copied();
            let family = &self.families[&id];
            if let Some(period) = link.and_then(|link| family.get(key, link)) {
                sample.family.used = period.used;
                sample.family.measured_at_ms = period.measured_at_ms;
            }
            let Some(window) = account.windows.get_mut(key) else {
                continue;
            };
            let Some(before) = window.period.and_then(|period| family.get(key, period)) else {
                continue;
            };
            let ended = window.ends_at_ms.is_some_and(|end| sample.at_ms >= end);
            if link != window.period && !(ended && sample.window.resets_at_ms.is_none()) {
                // It takes along what it was told, but doesn't add that to the next one.
                window.announced = window.announced.max(before.used);
            }
            sample.family.due = before.due.keys().copied().collect();
            sample.family.ended = before.confirmed.as_ref().is_some_and(|told| {
                let users = link.map(|link| self.users(id, key, link, rows));
                let mut users = users.iter().flatten().chain(&before.workspaces);
                users.all(|workspace| told.contains(workspace))
            });
        }
        let account = self.accounts.get_mut(quota).expect("tracked member");
        let change = account.compare(&samples, &mut self.last_advisory);
        let family = self.families.get_mut(&id).expect("family of the row");
        for sample in &samples {
            let key = &sample.identity.key;
            let link = account.links.get(key).copied();
            let Some((window, period)) = account
                .windows
                .get_mut(key)
                .zip(link.and_then(|link| family.get_mut(key, link)))
            else {
                continue;
            };
            let accepted = window.sampled_at_ms == sample.at_ms;
            if accepted {
                period.measured_at_ms = period.measured_at_ms.max(sample.at_ms);
            }
            let scheduled = window.ends_at_ms.is_some_and(|end| {
                period.fits(&Shown {
                    member: 0,
                    length_ms: window.duration_ms,
                    ends_at_ms: Some(end),
                    at_ms: sample.at_ms,
                })
            });
            if window.period.is_none() || scheduled || accepted && window.ends_at_ms.is_none() {
                window.period = link;
            }
        }
        let Some(change) = change else {
            return;
        };
        let mut workspaces = BTreeSet::new();
        for key in &change.levels {
            let account = &self.accounts[quota];
            let Some(link) = account.links.get(key).copied() else {
                continue;
            };
            let window = &account.windows[key];
            let (announced, at_ms) = (window.announced, window.sampled_at_ms);
            workspaces.extend(self.users(id, key, link, rows));
            let family = self.families.get_mut(&id).expect("family of the row");
            if let Some(period) = family.get_mut(key, link)
                && announced > period.used
            {
                period.used = announced;
                period.used_at_ms = at_ms;
            }
        }
        for (key, period) in &change.ended {
            let link = self.accounts[quota].links.get(key).copied();
            let mut users = link.map_or_else(BTreeSet::new, |link| self.users(id, key, link, rows));
            let family = self.families.get_mut(&id).expect("family of the row");
            let Some(period) = family.get_mut(key, *period) else {
                continue;
            };
            users.extend(period.workspaces.iter().cloned());
            let told = period.confirmed.get_or_insert_default();
            for workspace in users {
                if told.insert(workspace.clone()) {
                    workspaces.insert(workspace);
                }
            }
        }
        let notice = self.notice(quota.clone(), change, workspaces);
        self.pending.push(notice);
    }

    /// Where the launches are whose current report is linked to this period, in any row.
    fn users(&self, id: u64, key: &str, link: u64, rows: &Rows<'_>) -> BTreeSet<String> {
        let family = &self.families[&id];
        let Some(period) = family.get(key, link) else {
            return BTreeSet::new();
        };
        let mut workspaces = BTreeSet::new();
        for source in rows.update.revision.sources.iter() {
            let uses = unverified(source).any(|usage| {
                usage.account.provider_id == family.provider_id
                    && windows(usage).iter().any(|window| {
                        window.id == key && same_length(period.duration_ms, duration_ms(window))
                    })
                    && self
                        .accounts
                        .get(&Quota::unverified(source, usage))
                        .is_some_and(|account| {
                            account.family == Some(id) && account.links.get(key) == Some(&link)
                        })
            });
            if uses {
                workspaces.extend(rows.workspaces.get(&source.pane_id).cloned());
            }
        }
        workspaces
    }

    /// Drop families without a member, and the oldest periods that no member is in.
    fn prune_families(&mut self) {
        let members: BTreeSet<_> = self
            .accounts
            .values()
            .filter_map(|account| account.family)
            .collect();
        self.families.retain(|id, _| members.contains(id));
        for account in self.accounts.values_mut() {
            let windows = &account.windows;
            account.links.retain(|key, _| windows.contains_key(key));
        }
        for (id, family) in &mut self.families {
            if family.windows.values().map(Vec::len).sum::<usize>() <= MAX_PAST_PERIODS {
                continue;
            }
            // Each window of a member keeps the period it's in and the one of its amount.
            let current: BTreeSet<_> = self
                .accounts
                .values()
                .filter(|account| account.family == Some(*id))
                .flat_map(|account| {
                    let windows = account.windows.values();
                    let links = account.links.values().copied();
                    windows.filter_map(|window| window.period).chain(links)
                })
                .collect();
            let past = family.windows.values().flat_map(|periods| {
                let ids = periods.iter().map(|period| {
                    let end = period.ends.map_or(period.measured_at_ms, |(_, last)| last);
                    (end, period.id)
                });
                ids.filter(|(_, id)| !current.contains(id))
            });
            let dropped: BTreeSet<_> = oldest(past.collect(), MAX_PAST_PERIODS).collect();
            family.windows.retain(|_, periods| {
                periods.retain(|period| !dropped.contains(&period.id));
                !periods.is_empty()
            });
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
            .filter(|(_, account)| !account.dormant)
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
            let workspaces = match account.family {
                Some(id) => {
                    let family = self.families.get_mut(&id).expect("family of a member");
                    let period = window.period.and_then(|id| family.get_mut(&key, id));
                    let Some(period) = period else {
                        continue;
                    };
                    let told = period.due.values().chain(&period.confirmed).flatten();
                    let told: BTreeSet<_> = told.cloned().collect();
                    let untold: BTreeSet<_> =
                        period.workspaces.difference(&told).cloned().collect();
                    let reported = !period.due.is_empty() || period.confirmed.is_some();
                    if reported && untold.is_empty() {
                        continue;
                    }
                    period.due.insert(advisory, untold.clone());
                    untold
                }
                None => account.workspaces.clone(),
            };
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
                levels: Vec::new(),
                ended: Vec::new(),
            };
            notices.push(self.notice(quota, change, workspaces));
        }
        self.in_flight = notices.len();
        notices
    }

    /// Finish with the taken notices and put back those that a destination had no room for.
    /// A queue that stays full leaves baselines and due resets alone, so nothing is lost.
    pub(in crate::registry) fn release(&mut self, mut held: Vec<Notice>) {
        self.in_flight = 0;
        held.retain_mut(|notice| {
            if let Audience::Due(advisory) = notice.audience {
                let workspaces = &mut notice.workspaces;
                workspaces.retain(|workspace| self.is_current(advisory, workspace));
            }
            !notice.workspaces.is_empty()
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
            .filter(|account| !account.dormant)
            .flat_map(|account| account.windows.values())
            .filter_map(Window::reports_at)
            .min()
    }

    /// Drop closed workspaces.
    pub(in crate::registry) fn retain_workspaces(&mut self, open: impl Fn(&str) -> bool) {
        for account in self.accounts.values_mut() {
            account.workspaces.retain(|workspace| open(workspace));
        }
        let windows = self.families.values_mut().map(|family| &mut family.windows);
        for period in windows.flat_map(BTreeMap::values_mut).flatten() {
            period.workspaces.retain(|workspace| open(workspace));
            for told in period.due.values_mut().chain(&mut period.confirmed) {
                told.retain(|workspace| open(workspace));
            }
        }
    }

    /// Whether nothing has rescheduled this reset since it was due, or confirmed it there.
    pub(in crate::registry) fn is_current(&self, advisory: u64, workspace: &str) -> bool {
        if let Some((id, _, key, period)) = self.advisory(advisory) {
            let mut members = self.accounts.values();
            let confirmed = period.confirmed.as_ref();
            return !confirmed.is_some_and(|told| told.contains(workspace))
                && members.any(|account| {
                    account.family == Some(id)
                        && !account.dormant
                        && account.windows.get(key).is_some_and(|window| {
                            window.ends_at_ms.is_some() && window.period == Some(period.id)
                        })
                });
        }
        self.accounts
            .values()
            .filter(|account| account.family.is_none())
            .flat_map(|account| account.windows.values())
            .any(|window| window.advisory == advisory)
    }

    /// Whether an accepted report that isn't compared yet could still change the answer of
    /// [`Self::is_current`].
    pub(in crate::registry) fn is_unsettled(&self, advisory: u64) -> bool {
        self.advisory(advisory).is_some_and(|(_, family, ..)| {
            // Any group of the provider can join this one.
            let mut queued = self.updates.iter().flat_map(RowUpdate::providers);
            self.comparing.contains(&family.provider_id)
                || queued.any(|provider_id| *provider_id == family.provider_id)
        })
    }

    /// The family and period that an advisory was taken for.
    fn advisory(&self, advisory: u64) -> Option<(u64, &Family, &str, &Period)> {
        self.families.iter().find_map(|(id, family)| {
            family.windows.iter().find_map(|(key, periods)| {
                let mut periods = periods.iter();
                let period = periods.find(|period| period.due.contains_key(&advisory))?;
                Some((*id, family, key.as_str(), period))
            })
        })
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
    pub(in crate::registry) fn was_advised(
        &self,
        resets: &[BTreeSet<u64>],
        workspace: &str,
    ) -> bool {
        resets.iter().all(|advisories| {
            let mut told = advisories
                .iter()
                .filter_map(|advisory| self.advised.get(advisory));
            told.any(|workspaces| workspaces.contains(workspace))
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
