//! Provider usage rows: the daemon's Summary and Details with client-owned severity and clocks.

use bkpr_protocol::usage::{
    AccountUsage, UsageGroupKind, UsageObservation, UsageSeverity, UsageSource, UsageThresholds,
    UsageUnit, UsageView, UsageWindow, time::RelativeTime,
};
use std::{fmt::Write as _, ops::Range};

/// Provider marks a front end bundles; `None` shows the row's monogram.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Brand {
    /// No bundled mark.
    #[default]
    None,
    /// Anthropic Claude.
    Claude,
    /// OpenAI.
    Openai,
    /// OpenCode, whose mark keeps its own colours.
    Opencode,
}

/// Client-owned severity of a quota.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum UsageLevel {
    /// No known share.
    #[default]
    Unknown,
    /// Below the warning threshold.
    Normal,
    /// At or above the warning threshold.
    Warning,
    /// At or above the critical threshold.
    Danger,
}

/// The provider's own statement about a quota.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum UsageLimitState {
    /// The provider did not say.
    #[default]
    Unknown,
    /// The provider refuses further use.
    Limited,
    /// The provider states the quota is open.
    NotLimited,
}

/// One quota of an account.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UsageWindowRow {
    /// Native window ID.
    pub id: String,
    /// Display name.
    pub label: String,
    /// Compact headline amount; `amounts` keeps every native value.
    pub value: String,
    /// Every reported native amount.
    pub amounts: String,
    /// Relative reset sentence, or empty.
    pub reset: String,
    /// Relative expiry sentence of banked resets, or empty.
    pub expiry: String,
    /// Relative age of the quantity.
    pub age: String,
    /// Window length sentence, or empty.
    pub duration: String,
    /// Whether `fraction` is a known share.
    pub show_gauge: bool,
    /// Used share, clamped to `0.0..=1.0`.
    pub fraction: f32,
    /// Whether `sections` is an exact count of whole banked resets.
    pub counted: bool,
    /// Banked resets left.
    pub sections: i32,
    /// Client-owned severity.
    pub level: UsageLevel,
    /// Provider-owned limit state.
    pub native_limit: UsageLimitState,
    /// Provider notes about what the quota covers.
    pub scope: String,
}

/// One account tile, or one original observation behind it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UsageAccountRow {
    /// Native provider ID.
    pub provider_id: String,
    /// Provider display name.
    pub provider: String,
    /// Bundled provider mark.
    pub brand: Brand,
    /// First letter of the provider, for providers without a mark.
    pub monogram: String,
    /// Account label, or empty for a single account.
    pub account: String,
    /// Identity ring among a provider's several tiles, or -1. Never a status.
    pub accent: i32,
    /// Where the observation came from.
    pub source: String,
    /// Origin and relative age sentence.
    pub status: String,
    /// Whether the source has ended.
    pub muted: bool,
    /// Quotas, shortest period first.
    pub windows: Vec<UsageWindowRow>,
    /// Accessible description of the whole tile, including every amount.
    pub summary: String,
    /// First original observation of this tile in [`UsageProjection::details`].
    pub sources_start: i32,
    /// Number of original observations of this tile.
    pub sources_count: i32,
}

/// A harness too old to report usage.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UsageRequirementRow {
    /// Where the report came from.
    pub source: String,
    /// The required and reported versions.
    pub message: String,
    /// Whether the source has ended.
    pub muted: bool,
}

/// A row whose relative labels [`UsageProjection::refresh_time`] changed.
#[derive(Clone, Copy, Debug)]
pub enum UsageChange<'a> {
    /// The account's own `status` changed.
    Account(usize, &'a UsageAccountRow),
    /// One window of the account at the first index changed.
    Window(usize, usize, &'a UsageWindowRow),
}

fn amount(value: f64, unit: &UsageUnit) -> String {
    match unit {
        UsageUnit::Fraction {} => {
            let number = format!("{:.2}", value * 100.0);
            format!("{}%", number.trim_end_matches('0').trim_end_matches('.'))
        }
        UsageUnit::Tokens {} => format!("{value} tokens"),
        UsageUnit::Requests {} => format!("{value} requests"),
        UsageUnit::Credits {} => format!("{value} credits"),
        UsageUnit::Resets {} => format!("{value} resets"),
        UsageUnit::Currency { code } => format!("{value} {code}"),
        UsageUnit::Other { label } => format!("{value} {label}"),
    }
}

/// The headline amount of a detail row; the full native values stay in `amounts`.
fn compact_value(window: &UsageWindow) -> String {
    if let (UsageUnit::Fraction {}, Some(used)) = (&window.unit, window.used_fraction()) {
        return amount(used, &window.unit);
    }
    match (window.used, window.remaining, window.limit) {
        (Some(used), _, Some(limit)) => {
            let limit = amount(limit, &window.unit);
            format!("{used} / {limit}")
        }
        (Some(used), _, None) => amount(used, &window.unit),
        (None, Some(remaining), _) => format!("{} left", amount(remaining, &window.unit)),
        (None, None, _) => "Unknown".into(),
    }
}

/// Whole banked resets left, when the native report counts them exactly.
fn resets_left(window: &UsageWindow) -> Option<i32> {
    match (&window.unit, window.remaining) {
        (UsageUnit::Resets {}, Some(left))
            if left.is_finite()
                && left >= 0.0
                && left.fract() == 0.0
                && left <= f64::from(i32::MAX) =>
        {
            Some(left as i32)
        }
        _ => None,
    }
}

fn window_row(window: &UsageWindow, thresholds: &UsageThresholds) -> UsageWindowRow {
    let mut amounts = Vec::with_capacity(3);
    if window.used.is_none() && window.remaining.is_none() {
        amounts.push("Usage unknown".into());
    }
    for (name, value) in [
        ("used", window.used),
        ("remaining", window.remaining),
        ("limit", window.limit),
    ] {
        if let Some(value) = value {
            amounts.push(format!("{} {name}", amount(value, &window.unit)));
        }
    }
    let fraction = window.used_fraction();
    let level = match thresholds.classify(fraction) {
        Some(UsageSeverity::Normal) => UsageLevel::Normal,
        Some(UsageSeverity::Warning) => UsageLevel::Warning,
        Some(UsageSeverity::Critical) => UsageLevel::Danger,
        None => UsageLevel::Unknown,
    };
    UsageWindowRow {
        id: window.id.clone(),
        label: if window.label.is_empty() {
            window.id.as_str()
        } else {
            window.label.as_str()
        }
        .into(),
        value: compact_value(window),
        amounts: amounts.join(" · "),
        reset: Default::default(),
        expiry: Default::default(),
        age: Default::default(),
        show_gauge: fraction.is_some(),
        fraction: fraction.unwrap_or_default().clamp(0.0, 1.0) as f32,
        counted: resets_left(window).is_some(),
        sections: resets_left(window).unwrap_or_default(),
        level,
        native_limit: match window.limited {
            Some(true) => UsageLimitState::Limited,
            Some(false) => UsageLimitState::NotLimited,
            None => UsageLimitState::Unknown,
        },
        scope: window.notes.join("\n"),
        duration: window
            .duration_seconds
            .map_or_else(Default::default, |seconds| {
                format!("Window: {seconds} seconds")
            }),
    }
}

enum WindowTime {
    Reset(Option<u64>),
    Expiry(Option<u64>),
}

struct WindowTimes {
    clock: WindowTime,
    observed_at_ms: u64,
}

struct AccountTimes {
    prefix: String,
    observed_at_ms: u64,
    source_at_ms: Option<u64>,
    empty_windows: bool,
    windows: Vec<WindowTimes>,
}

/// Resident usage rows and the clocks behind their relative labels.
#[derive(Default)]
pub struct UsageProjection {
    /// One row per daemon Summary tile.
    pub accounts: Vec<UsageAccountRow>,
    /// Original observations, addressed by each tile's `sources_start` and `sources_count`.
    pub details: Vec<UsageAccountRow>,
    /// Native API requirements, including sources without account observations.
    pub requirements: Vec<UsageRequirementRow>,
    clocks: [UsageClocks; 2],
}

#[derive(Default)]
struct UsageClocks {
    accounts: Vec<AccountTimes>,
    rows: Range<usize>,
    projected_at_ms: Option<u64>,
    next_change_at_ms: Option<u64>,
}

impl UsageProjection {
    /// Refresh relative labels and return their next visible deadline.
    ///
    /// With `open`, only that tile's Summary row, or its original observations when `details`
    /// is set, is refreshed; without it, every row of the selected mode is. `changed` receives
    /// every row whose labels moved.
    pub fn refresh_time(
        &mut self,
        now_ms: u64,
        details: bool,
        open: Option<usize>,
        mut changed: impl FnMut(UsageChange<'_>),
    ) -> Option<u64> {
        let count = self.clocks[usize::from(details)].accounts.len();
        let visible = match open.and_then(|index| self.accounts.get(index).map(|row| (index, row)))
        {
            None => 0..count,
            Some((index, _)) if !details => index..index + 1,
            Some((_, row)) => {
                let start = usize::try_from(row.sources_start).unwrap_or(0).min(count);
                let end = start + usize::try_from(row.sources_count).unwrap_or(0);
                start..end.min(count)
            }
        };
        let clock = &mut self.clocks[usize::from(details)];
        if clock.rows == visible
            && clock
                .projected_at_ms
                .is_some_and(|previous| now_ms >= previous)
            && clock
                .next_change_at_ms
                .is_none_or(|deadline| now_ms < deadline)
        {
            return clock.next_change_at_ms;
        }
        let rows = if details {
            &mut self.details
        } else {
            &mut self.accounts
        };
        let mut next = None;
        for index in visible.clone() {
            let times = &clock.accounts[index];
            let row = &mut rows[index];
            let age = RelativeTime::observation_age(times.observed_at_ms, now_ms);
            note_deadline(&mut next, age);
            let mut status = times.prefix.clone();
            if age.is_unknown() {
                status.push_str(" · Observation age unknown");
            } else {
                write!(status, " · Observed {age} ago").unwrap();
            }
            if let Some(source_at_ms) = times.source_at_ms {
                let age = RelativeTime::observation_age(source_at_ms, now_ms);
                note_deadline(&mut next, age);
                if age.is_unknown() {
                    status.push_str(" · Provider age unknown");
                } else {
                    write!(status, " · Provider data {age} old").unwrap();
                }
            }
            if times.empty_windows {
                status.push_str(" · No windows reported");
            }
            if row.status != status {
                row.status = status;
                changed(UsageChange::Account(index, row));
            }
            for (window_index, timing) in times.windows.iter().enumerate() {
                let window = &mut row.windows[window_index];
                let age = RelativeTime::observation_age(timing.observed_at_ms, now_ms);
                note_deadline(&mut next, age);
                let age_label = if age.is_unknown() {
                    "Quantity observation age unknown".into()
                } else {
                    format!("Quantity observed {age} ago")
                };
                let mut moved = window.age != age_label;
                if moved {
                    window.age = age_label;
                }
                let (timestamp, target, unknown, due, prefix) = match &timing.clock {
                    WindowTime::Reset(timestamp) => (
                        timestamp,
                        &mut window.reset,
                        "Reset unknown",
                        "Reset due · awaiting update",
                        "Resets in",
                    ),
                    WindowTime::Expiry(timestamp) => (
                        timestamp,
                        &mut window.expiry,
                        "Next expiry unknown",
                        "Next expiry elapsed · awaiting update",
                        "Next expiry in",
                    ),
                };
                let time = RelativeTime::until_reset(*timestamp, now_ms);
                note_deadline(&mut next, time);
                let label = if time.is_unknown() {
                    unknown.into()
                } else if time.is_due() {
                    due.into()
                } else {
                    format!("{prefix} {time}")
                };
                if *target != label {
                    *target = label;
                    moved = true;
                }
                if moved {
                    changed(UsageChange::Window(index, window_index, window));
                }
            }
        }
        clock.rows = visible;
        clock.projected_at_ms = Some(now_ms);
        clock.next_change_at_ms = next;
        next
    }
}

fn note_deadline(next: &mut Option<u64>, value: RelativeTime) {
    if let Some(deadline) = value.next_change_at_ms {
        *next = Some(next.map_or(deadline, |previous| previous.min(deadline)));
    }
}

fn provenance(source: &UsageSource) -> String {
    format!(
        "{} · Pane {} · Launch {}",
        source.harness.display_name(),
        source.pane_id,
        source.launch_id
    )
}

/// The windows an observation reports; none when it is unavailable.
pub fn observation_windows(usage: &AccountUsage) -> &[UsageWindow] {
    match &usage.observation {
        UsageObservation::Available { windows, .. } => windows,
        UsageObservation::Unavailable { .. } => &[],
    }
}

/// Give a Summary row its tile face: provider mark and the accessible description of every quota.
fn decorate_tile(row: &mut UsageAccountRow, status: &str) {
    row.brand = match row.provider_id.as_str() {
        "anthropic" => Brand::Claude,
        "openai" | "openai-codex" => Brand::Openai,
        "opencode" | "opencode-go" => Brand::Opencode,
        _ => Brand::None,
    };
    row.monogram = row
        .provider
        .chars()
        .find(|character| character.is_alphanumeric())
        .map_or_else(String::new, |character| character.to_uppercase().collect());
    let mut summary = row.provider.clone();
    if !row.account.is_empty() {
        write!(summary, ", {}", row.account).unwrap();
    }
    write!(summary, ". {status}").unwrap();
    for window in row.windows.iter() {
        write!(summary, ". {}: {}", window.label, window.amounts).unwrap();
        match window.native_limit {
            UsageLimitState::Limited => summary.push_str(", limited by provider"),
            UsageLimitState::NotLimited => summary.push_str(", not limited"),
            UsageLimitState::Unknown => {}
        }
    }
    row.summary = summary;
}

/// The period that places a quota among its account's others, shortest first.
///
/// OpenCode Go names its periods without always reporting a duration. The named values only
/// order rows: a billing month has no fixed length, so none is ever displayed.
fn ordering_period(provider_id: &str, window: &UsageWindow) -> Option<u64> {
    const HOUR: u64 = 3_600;
    const DAY: u64 = 24 * HOUR;
    if window.duration_seconds.is_some() || provider_id != "opencode-go" {
        return window.duration_seconds;
    }
    // Omp scopes an ID as a JSON array that starts with the native limit ID.
    let id = window
        .id
        .strip_prefix("[\"")
        .and_then(|scoped| scoped.split_once('"'))
        .map_or(window.id.as_str(), |(id, _)| id);
    match id {
        "rolling" | "rolling-5h" | "5h" => Some(5 * HOUR),
        "weekly" => Some(7 * DAY),
        "monthly" => Some(30 * DAY),
        _ => None,
    }
}

fn display_account<'a>(
    source: &UsageSource,
    usage: &AccountUsage,
    (kind, multiple): (UsageGroupKind, bool),
    provenance: String,
    windows: impl Iterator<Item = (u64, &'a UsageWindow)>,
    thresholds: &UsageThresholds,
) -> (UsageAccountRow, AccountTimes) {
    let account = &usage.account;
    let mut label = if multiple {
        match kind {
            UsageGroupKind::LocalProfile => "Local profile".into(),
            UsageGroupKind::Account => account
                .account_label
                .as_deref()
                .or(account.account_id.as_deref())
                .unwrap_or("Account")
                .into(),
            UsageGroupKind::Unverified => account.account_label.as_deref().map_or_else(
                || "Unknown account".into(),
                |label| format!("Unverified · {label}"),
            ),
        }
    } else {
        String::new()
    };
    if multiple
        && kind == UsageGroupKind::Unverified
        && source.harness == bkpr_protocol::HarnessKind::Omp
        && let Some(local_id) = account.local_id.as_deref()
    {
        write!(label, " · Credential {local_id}").unwrap();
    }
    let mut windows: Vec<_> = windows.collect();
    // Stable, so equal periods and quotas without one keep the daemon's order.
    windows.sort_by_key(|(_, window)| {
        ordering_period(&account.provider_id, window).unwrap_or(u64::MAX)
    });
    let (window_times, window_rows): (Vec<_>, Vec<_>) = windows
        .into_iter()
        .map(|(at_ms, window)| {
            (
                WindowTimes {
                    clock: match window.unit {
                        UsageUnit::Resets {} => WindowTime::Expiry(window.next_expiry_at_ms),
                        _ => WindowTime::Reset(window.resets_at_ms),
                    },
                    observed_at_ms: at_ms,
                },
                window_row(window, thresholds),
            )
        })
        .unzip();
    let origin = if source.live {
        "Live source"
    } else {
        "Stale · source ended"
    };
    let (prefix, source_at_ms, empty_windows) = match &usage.observation {
        UsageObservation::Available { source_at_ms, .. } => {
            (origin.into(), *source_at_ms, window_rows.is_empty())
        }
        UsageObservation::Unavailable { reason } => {
            (format!("Unavailable: {reason} · {origin}"), None, false)
        }
    };
    let observed_at_ms = window_times
        .iter()
        .map(|time| time.observed_at_ms)
        .min()
        .unwrap_or(usage.observed_at_ms);
    let provider = if account.provider_name.is_empty() {
        &account.provider_id
    } else {
        &account.provider_name
    };
    (
        UsageAccountRow {
            provider_id: account.provider_id.clone(),
            provider: provider.clone(),
            brand: Brand::None,
            monogram: Default::default(),
            account: label,
            accent: -1,
            source: provenance,
            status: Default::default(),
            muted: !source.live,
            windows: window_rows,
            summary: Default::default(),
            sources_start: 0,
            sources_count: 0,
        },
        AccountTimes {
            prefix,
            observed_at_ms,
            source_at_ms,
            empty_windows,
            windows: window_times,
        },
    )
}

/// Format the daemon's Summary and original Details with client-owned severity and clocks.
pub fn usage_projection(
    snapshot: &UsageView,
    now_ms: u64,
    thresholds: &UsageThresholds,
) -> UsageProjection {
    let mut accounts = Vec::new();
    let mut times = Vec::new();
    let mut details = Vec::new();
    let mut detail_times = Vec::new();
    for provider in &snapshot.providers {
        let multiple = provider.multiple_accounts;
        for (index, group) in provider.summary.iter().enumerate() {
            let (source, usage) = snapshot.report(group.selected);
            let (mut row, time) = display_account(
                source,
                usage,
                (group.kind, multiple),
                if group.agents == 1 {
                    provenance(source)
                } else {
                    format!("{} agents", group.agents)
                },
                group.windows.iter().map(|&reference| {
                    let (_, usage, window) = snapshot.window(reference);
                    (usage.window_sample_at_ms(window), window)
                }),
                thresholds,
            );
            decorate_tile(&mut row, &time.prefix);
            // Several native accounts can share one tile; a ring only tells tiles apart.
            if provider.summary.len() > 1 {
                row.accent = index as i32;
            }
            // Every original observation that the daemon placed in this Summary group.
            row.sources_start = details.len() as i32;
            row.sources_count = group.reports.len() as i32;
            for &reference in &group.reports {
                let (source, usage) = snapshot.report(reference);
                let kind = UsageGroupKind::from_account(source.harness, &usage.account);
                let (detail, time) = display_account(
                    source,
                    usage,
                    (kind, multiple),
                    provenance(source),
                    observation_windows(usage)
                        .iter()
                        .map(|window| (usage.window_sample_at_ms(window), window)),
                    thresholds,
                );
                details.push(detail);
                detail_times.push(time);
            }
            accounts.push(row);
            times.push(time);
        }
    }
    let requirements = snapshot
        .sources
        .iter()
        .filter_map(|source| {
            let requirement = source.report.version_requirement.as_ref()?;
            Some(UsageRequirementRow {
                source: if source.live {
                    provenance(source)
                } else {
                    format!("Stale · source ended · {}", provenance(source))
                },
                message: format!(
                    "Usage requires {} {} or later\nReported version: {}",
                    source.harness.display_name(),
                    requirement.minimum_version,
                    requirement.actual_version.as_deref().unwrap_or("unknown")
                ),
                muted: !source.live,
            })
        })
        .collect::<Vec<_>>();
    let mut projection = UsageProjection {
        accounts,
        details,
        requirements,
        clocks: [
            UsageClocks {
                accounts: times,
                ..UsageClocks::default()
            },
            UsageClocks {
                accounts: detail_times,
                ..UsageClocks::default()
            },
        ],
    };
    projection.refresh_time(now_ms, false, None, |_| {});
    projection
}
