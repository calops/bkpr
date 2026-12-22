use crate::{
    AppWindow, Brand, UsageAccountRow, UsageLevel, UsageLimitState, UsageRequirementRow,
    UsageWindowRow,
};
use bkpr_protocol::usage::{
    AccountUsage, UsageDetail, UsageGroupKind, UsageObservation, UsageProvider, UsageReportRef,
    UsageSeverity, UsageSource, UsageSummary, UsageThresholds, UsageUnit, UsageView, UsageWindow,
    UsageWindowRef, time::RelativeTime,
};
use slint::{ComponentHandle, Model, ModelRc, Timer, TimerMode, VecModel};
use std::{cell::RefCell, fmt::Write as _, ops::Range, rc::Rc, sync::Arc, time::Duration};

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
        id: window.id.as_str().into(),
        label: if window.label.is_empty() {
            window.id.as_str()
        } else {
            window.label.as_str()
        }
        .into(),
        value: compact_value(window).into(),
        amounts: amounts.join(" · ").into(),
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
        scope: window.notes.join("\n").into(),
        duration: window
            .duration_seconds
            .map_or_else(Default::default, |seconds| {
                format!("Window: {seconds} seconds").into()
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

/// Resident mobile usage rows; time-only refresh preserves account and window model identity.
pub struct UsageProjection {
    accounts: ModelRc<UsageAccountRow>,
    details: ModelRc<UsageAccountRow>,
    requirements: ModelRc<UsageRequirementRow>,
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
    /// One resident row per daemon Summary tile.
    pub fn accounts(&self) -> ModelRc<UsageAccountRow> {
        self.accounts.clone()
    }

    /// Original observations, addressed by each tile's `sources-start` and `sources-count`.
    pub fn details(&self) -> ModelRc<UsageAccountRow> {
        self.details.clone()
    }

    /// Source-qualified native API requirements, including sources without account observations.
    pub fn requirements(&self) -> ModelRc<UsageRequirementRow> {
        self.requirements.clone()
    }

    /// Refresh relative labels and return their next visible deadline.
    ///
    /// With `open`, only that tile's Summary row, or its original observations when `details`
    /// is set, is refreshed; without it, every row of the selected mode is.
    pub fn refresh_time(&mut self, now_ms: u64, details: bool, open: Option<usize>) -> Option<u64> {
        let count = self.clocks[usize::from(details)].accounts.len();
        let visible =
            match open.and_then(|index| self.accounts.row_data(index).map(|row| (index, row))) {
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
            &self.details
        } else {
            &self.accounts
        };
        let mut next = None;
        for index in visible.clone() {
            let times = &clock.accounts[index];
            let mut row = rows.row_data(index).expect("usage account timing row");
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
            if row.status.as_str() != status.as_str() {
                row.status = status.into();
                rows.set_row_data(index, row.clone());
            }
            for (window_index, timing) in times.windows.iter().enumerate() {
                let mut window = row
                    .windows
                    .row_data(window_index)
                    .expect("usage window timing row");
                let age = RelativeTime::observation_age(timing.observed_at_ms, now_ms);
                note_deadline(&mut next, age);
                let age_label = if age.is_unknown() {
                    "Quantity observation age unknown".into()
                } else {
                    format!("Quantity observed {age} ago")
                };
                let mut changed = window.age.as_str() != age_label.as_str();
                if changed {
                    window.age = age_label.into();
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
                if target.as_str() != label.as_str() {
                    *target = label.into();
                    changed = true;
                }
                if changed {
                    row.windows.set_row_data(window_index, window);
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

fn observation_windows(usage: &AccountUsage) -> &[UsageWindow] {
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
        .map_or_else(String::new, |character| character.to_uppercase().collect())
        .into();
    let mut summary = row.provider.to_string();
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
    row.summary = summary.into();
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
            provider_id: account.provider_id.as_str().into(),
            provider: provider.as_str().into(),
            brand: Brand::None,
            monogram: Default::default(),
            account: label.into(),
            accent: -1,
            source: provenance.into(),
            status: Default::default(),
            muted: !source.live,
            windows: ModelRc::new(VecModel::from(window_rows)),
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
                }
                .into(),
                message: format!(
                    "Usage requires {} {} or later\nReported version: {}",
                    source.harness.display_name(),
                    requirement.minimum_version,
                    requirement.actual_version.as_deref().unwrap_or("unknown")
                )
                .into(),
                muted: !source.live,
            })
        })
        .collect::<Vec<_>>();
    let mut projection = UsageProjection {
        accounts: ModelRc::new(VecModel::from(accounts)),
        details: ModelRc::new(VecModel::from(details)),
        requirements: ModelRc::new(VecModel::from(requirements)),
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
    projection.refresh_time(now_ms, false, None);
    projection
}

fn fixture_snapshot(now_ms: u64) -> UsageView {
    use bkpr_protocol::{
        HarnessKind,
        usage::{AccountUsage, UsageAccount, UsageReport, UsageSource, UsageVersionRequirement},
    };
    let observed = now_ms.saturating_sub(600_000);
    let account = |provider: &str,
                   name: &str,
                   id: Option<&str>,
                   local: Option<&str>,
                   label: &str,
                   observation| AccountUsage {
        account: UsageAccount {
            provider_id: provider.into(),
            provider_name: name.into(),
            account_id: id.map(str::to_owned),
            account_label: Some(label.into()),
            local_id: local.map(str::to_owned),
        },
        observed_at_ms: observed,
        observation,
    };
    let window = |id: &str, label: &str, unit, used, remaining, limit, reset| UsageWindow {
        id: id.into(),
        label: label.into(),
        unit,
        used,
        remaining,
        limit,
        resets_at_ms: reset,
        duration_seconds: None,
        notes: Vec::new(),
        limited: None,
        next_expiry_at_ms: None,
        observed_at_ms: None,
    };
    fixture_view(vec![
        UsageSource {
            launch_id: "sample-codex".into(),
            pane_id: "sample-agent".into(),
            harness: HarnessKind::Codex,
            live: true,
            observed_at_ms: observed + 600_000,
            report: UsageReport {
                sequence: 2,
                active: Vec::new(),
                version_requirement: None,
                accounts: vec![account(
                    "openai",
                    "OpenAI",
                    Some("private-single"),
                    None,
                    "hidden@example.test",
                    UsageObservation::Available {
                        source_at_ms: None,
                        windows: vec![
                            UsageWindow {
                                id: "five-hour".into(),
                                label: "Five-hour allowance".into(),
                                unit: UsageUnit::Fraction {},
                                used: Some(0.42),
                                remaining: Some(0.58),
                                limit: None,
                                resets_at_ms: Some(now_ms + 7_200_000),
                                duration_seconds: Some(18_000),
                                notes: vec![
                                    "Applies only to coding models".into(),
                                    "Model set: code-large, code-small, code-review".into(),
                                ],
                                limited: Some(false),
                                next_expiry_at_ms: None,
                                observed_at_ms: Some(observed.saturating_sub(600_000)),
                            },
                            window(
                                "weekly",
                                "Weekly allowance",
                                UsageUnit::Fraction {},
                                Some(0.62),
                                None,
                                None,
                                Some(now_ms + 432_000_000),
                            ),
                            window(
                                "review",
                                "Code review",
                                UsageUnit::Requests {},
                                Some(17.0),
                                Some(3.0),
                                Some(20.0),
                                None,
                            ),
                            UsageWindow {
                                next_expiry_at_ms: Some(now_ms + 172_800_000),
                                notes: vec!["Banked inventory; expiry is not a refill".into()],
                                ..window(
                                    "banked",
                                    "Banked resets",
                                    UsageUnit::Resets {},
                                    None,
                                    Some(5.0),
                                    None,
                                    None,
                                )
                            },
                        ],
                    },
                )],
            },
        },
        UsageSource {
            launch_id: "sample-claude".into(),
            pane_id: "sample-review".into(),
            harness: HarnessKind::Claude,
            live: false,
            observed_at_ms: observed,
            report: UsageReport {
                sequence: 1,
                active: Vec::new(),
                version_requirement: None,
                accounts: vec![account(
                    "anthropic",
                    "Anthropic",
                    None,
                    Some("personal-credential"),
                    "Personal",
                    UsageObservation::Available {
                        source_at_ms: Some(observed - 60_000),
                        windows: vec![
                            window(
                                "sonnet",
                                "Sonnet weekly",
                                UsageUnit::Tokens {},
                                Some(120_000.0),
                                None,
                                Some(500_000.0),
                                Some(now_ms + 86_400_000),
                            ),
                            window(
                                "extra",
                                "Extra usage",
                                UsageUnit::Currency { code: "USD".into() },
                                Some(3.5),
                                None,
                                Some(25.0),
                                None,
                            ),
                        ],
                    },
                )],
            },
        },
        UsageSource {
            launch_id: "sample-claude-work".into(),
            pane_id: "sample-work".into(),
            harness: HarnessKind::Claude,
            live: true,
            observed_at_ms: observed,
            report: UsageReport {
                sequence: 1,
                active: Vec::new(),
                version_requirement: None,
                accounts: vec![account(
                    "anthropic",
                    "Anthropic",
                    None,
                    Some("work-credential"),
                    "Work",
                    UsageObservation::Unavailable {
                        reason: "Native harness has not reported limits".into(),
                    },
                )],
            },
        },
        UsageSource {
            launch_id: "sample-omp-old".into(),
            pane_id: "sample-legacy".into(),
            harness: HarnessKind::Omp,
            live: false,
            observed_at_ms: observed,
            report: UsageReport {
                sequence: 1,
                active: Vec::new(),
                accounts: Vec::new(),
                version_requirement: Some(UsageVersionRequirement {
                    actual_version: None,
                    minimum_version: "2.0.0".into(),
                }),
            },
        },
    ])
}

// The offline preview has one Summary and Details entry per fixture observation.
fn fixture_view(sources: Vec<UsageSource>) -> UsageView {
    let mut view = UsageView {
        instance_id: "offline-fixture".into(),
        revision: 1,
        sources: sources.into_iter().map(Arc::new).collect(),
        ..UsageView::default()
    };
    let mut providers = std::collections::BTreeMap::<_, UsageProvider>::new();
    for (source_index, source) in view.sources.iter().enumerate() {
        for (index, usage) in source.report.accounts.iter().enumerate() {
            let reference = UsageReportRef(source_index as u16, index as u8);
            let account = view.accounts.len() as u16;
            view.accounts.push(reference);
            let section = providers
                .entry(usage.account.provider_id.as_str())
                .or_insert_with(|| UsageProvider {
                    multiple_accounts: false,
                    summary: Vec::new(),
                    details: Vec::new(),
                });
            let kind = if usage.account.claude_profile_id(source.harness).is_some() {
                UsageGroupKind::LocalProfile
            } else if usage.account.account_id.is_some() {
                UsageGroupKind::Account
            } else {
                UsageGroupKind::Unverified
            };
            section.summary.push(UsageSummary {
                kind,
                accounts: vec![account],
                reports: vec![reference],
                selected: reference,
                windows: observation_windows(usage)
                    .iter()
                    .enumerate()
                    .map(|(index, _)| UsageWindowRef(reference, index as u8))
                    .collect(),
                agents: 1,
            });
            section.details.push(UsageDetail {
                accounts: vec![account],
                reports: vec![reference],
                agents: 1,
                oldest_at_ms: usage.observed_at_ms,
            });
            section.multiple_accounts = section.summary.len() > 1;
        }
    }
    view.providers = providers.into_values().collect();
    view
}

struct FixtureUsage {
    view: slint::Weak<AppWindow>,
    projection: RefCell<UsageProjection>,
    timer: Timer,
}

impl FixtureUsage {
    fn refresh(self: &Rc<Self>) {
        self.timer.stop();
        let Some(view) = self.view.upgrade().filter(|view| view.get_usage_visible()) else {
            return;
        };
        let now_ms = display_now_ms();
        let next = self.projection.borrow_mut().refresh_time(
            now_ms,
            view.get_usage_details_shown(),
            usize::try_from(view.get_usage_open()).ok(),
        );
        if !self
            .view
            .upgrade()
            .is_some_and(|view| view.get_usage_visible())
        {
            return;
        }
        if let Some(deadline) = next {
            let weak = Rc::downgrade(self);
            self.timer.start(
                TimerMode::SingleShot,
                Duration::from_millis(deadline.saturating_sub(now_ms).max(1)),
                move || {
                    if let Some(owner) = weak.upgrade() {
                        owner.refresh();
                    }
                },
            );
        }
    }
}

fn display_now_ms() -> u64 {
    web_time::SystemTime::now()
        .duration_since(web_time::SystemTime::UNIX_EPOCH)
        .map_or(0, |time| {
            u64::try_from(time.as_millis()).unwrap_or(u64::MAX)
        })
}

pub(super) fn bind_fixture_usage(view: &AppWindow, thresholds: &UsageThresholds) {
    let now_ms = display_now_ms();
    let projection = usage_projection(&fixture_snapshot(now_ms), now_ms, thresholds);
    let count = view.get_sessions().row_count();
    view.set_usage_accounts(ModelRc::new(VecModel::from(vec![
        projection.accounts();
        count
    ])));
    view.set_usage_details(ModelRc::new(VecModel::from(vec![
        projection.details();
        count
    ])));
    view.set_usage_requirements(ModelRc::new(VecModel::from(vec![
        projection.requirements();
        count
    ])));
    let owner = Rc::new(FixtureUsage {
        view: view.as_weak(),
        projection: RefCell::new(projection),
        timer: Timer::default(),
    });
    view.on_usage_visibility_changed(move |visible| {
        owner.timer.stop();
        if visible {
            let weak = Rc::downgrade(&owner);
            owner
                .timer
                .start(TimerMode::SingleShot, Duration::ZERO, move || {
                    if let Some(owner) = weak.upgrade() {
                        owner.refresh();
                    }
                });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use bkpr_protocol::usage::UsageSnapshot;
    use bkpr_protocol::{
        HarnessKind,
        usage::{
            AccountUsage, UsageAccount, UsageReport, UsageSelection, UsageSource,
            UsageVersionRequirement,
        },
    };
    use slint::Model;

    fn usage_projection(
        snapshot: &UsageSnapshot,
        now_ms: u64,
        thresholds: &UsageThresholds,
    ) -> UsageProjection {
        super::usage_projection(&fixture_view(snapshot.sources.clone()), now_ms, thresholds)
    }

    const NOW_MS: u64 = 120_000;

    fn source(
        launch: &str,
        account: Option<&str>,
        label: &str,
        windows: Vec<UsageWindow>,
    ) -> UsageSource {
        UsageSource {
            launch_id: launch.into(),
            pane_id: format!("pane-{launch}"),
            harness: HarnessKind::Codex,
            observed_at_ms: 600_000,
            live: true,
            report: UsageReport {
                sequence: 1,
                active: Vec::new(),
                version_requirement: None,
                accounts: vec![AccountUsage {
                    account: UsageAccount {
                        provider_id: "provider".into(),
                        provider_name: "Provider".into(),
                        account_id: account.map(str::to_owned),
                        account_label: Some(label.into()),
                        local_id: None,
                    },
                    observed_at_ms: 60_000,
                    observation: UsageObservation::Available {
                        source_at_ms: None,
                        windows,
                    },
                }],
            },
        }
    }

    fn window(id: &str, unit: UsageUnit) -> UsageWindow {
        UsageWindow {
            id: id.into(),
            label: id.into(),
            unit,
            used: Some(0.25),
            remaining: Some(0.75),
            limit: Some(1.0),
            resets_at_ms: Some(1_320_000),
            duration_seconds: None,
            notes: Vec::new(),
            limited: None,
            next_expiry_at_ms: None,
            observed_at_ms: None,
        }
    }

    #[test]
    fn preserves_every_window_measurement_unit_and_reset() {
        let snapshot = UsageSnapshot {
            instance_id: "instance".into(),
            revision: 1,
            sources: vec![source(
                "one",
                Some("private"),
                "private@example.test",
                vec![
                    window("five-hour", UsageUnit::Fraction {}),
                    window("weekly", UsageUnit::Tokens {}),
                    window("model", UsageUnit::Currency { code: "USD".into() }),
                ],
            )],
        };
        let account = usage_projection(&snapshot, NOW_MS, &UsageThresholds::default())
            .accounts()
            .row_data(0)
            .unwrap();
        assert!(account.account.is_empty());
        assert!(account.status.contains("Observed 1m ago"));
        let rows: Vec<_> = account.windows.iter().collect();
        assert_eq!(
            rows.iter()
                .map(|row| row.label.as_str())
                .collect::<Vec<_>>(),
            ["five-hour", "weekly", "model"]
        );
        assert_eq!(rows[0].amounts, "25% used · 75% remaining · 100% limit");
        assert_eq!(
            rows[1].amounts,
            "0.25 tokens used · 0.75 tokens remaining · 1 tokens limit"
        );
        assert_eq!(
            rows[2].amounts,
            "0.25 USD used · 0.75 USD remaining · 1 USD limit"
        );
        assert_eq!(rows[0].reset, "Resets in 20m");
    }

    #[test]
    fn summary_follows_daemon_window_links_and_details_keep_both_originals() {
        let mut first = source(
            "first",
            None,
            "Primary",
            vec![UsageWindow {
                used: Some(0.7),
                remaining: None,
                ..window("daily", UsageUnit::Fraction {})
            }],
        );
        let mut second = source(
            "second",
            None,
            "Primary",
            vec![UsageWindow {
                used: Some(0.1),
                remaining: None,
                ..window("daily", UsageUnit::Fraction {})
            }],
        );
        for source in [&mut first, &mut second] {
            source.harness = HarnessKind::Claude;
            let account = &mut source.report.accounts[0].account;
            account.provider_id = "anthropic".into();
            account.local_id = Some("claude-profile:opaque".into());
        }
        let mut view = fixture_view(vec![first, second]);
        let section = &mut view.providers[0];
        section.summary = vec![UsageSummary {
            kind: UsageGroupKind::LocalProfile,
            accounts: vec![0, 1],
            reports: vec![UsageReportRef(0, 0), UsageReportRef(1, 0)],
            selected: UsageReportRef(0, 0),
            windows: vec![UsageWindowRef(UsageReportRef(1, 0), 0)],
            agents: 2,
        }];
        let projection = super::usage_projection(&view, NOW_MS, &UsageThresholds::default());
        let summary = projection.accounts();
        assert_eq!(summary.row_count(), 1);
        let row = summary.row_data(0).unwrap();
        assert_eq!(row.account, "Local profile");
        assert_eq!(row.windows.row_data(0).unwrap().fraction, 0.1);
        let original: Vec<_> = projection
            .details()
            .iter()
            .map(|row| {
                assert_eq!(row.account, "Local profile");
                assert!(!row.source.contains("claude-profile:"));
                row.windows.row_data(0).unwrap().fraction
            })
            .collect();
        assert_eq!(original, [0.7, 0.1]);
        assert_eq!((row.sources_start, row.sources_count), (0, 2));
        assert_eq!(row.brand, Brand::Claude);
    }

    #[test]
    fn tiles_never_regroup_daemon_sections_and_describe_every_quota() {
        let limited = UsageWindow {
            label: "Code review".into(),
            unit: UsageUnit::Requests {},
            used: Some(17.0),
            remaining: Some(3.0),
            limit: Some(20.0),
            limited: Some(true),
            ..window("review", UsageUnit::Requests {})
        };
        let banked = UsageWindow {
            label: "Banked".into(),
            used: None,
            limit: None,
            remaining: Some(5.0),
            ..window("banked", UsageUnit::Resets {})
        };
        let unknown = UsageWindow {
            used: None,
            remaining: None,
            limit: None,
            ..window("unknown", UsageUnit::Fraction {})
        };
        // Two display-equivalent reports that the daemon kept in separate Summary groups.
        let mut view = fixture_view(vec![
            source(
                "one",
                Some("same"),
                "Same",
                vec![
                    window("daily", UsageUnit::Fraction {}),
                    limited,
                    banked,
                    unknown,
                ],
            ),
            source(
                "two",
                Some("same"),
                "Same",
                vec![window("daily", UsageUnit::Fraction {})],
            ),
        ]);
        view.providers[0].multiple_accounts = true;
        let projection = super::usage_projection(&view, NOW_MS, &UsageThresholds::default());
        let tiles: Vec<_> = projection.accounts().iter().collect();
        assert_eq!(tiles.len(), 2, "the client follows the daemon's groups");
        assert_eq!(
            tiles
                .iter()
                .map(|tile| (tile.accent, tile.sources_start, tile.sources_count))
                .collect::<Vec<_>>(),
            [(0, 0, 1), (1, 1, 1)]
        );
        assert_eq!(projection.details().row_count(), 2);
        let tile = &tiles[0];
        assert_eq!((tile.brand, tile.monogram.as_str()), (Brand::None, "P"));
        let values: Vec<_> = tile.windows.iter().map(|window| window.value).collect();
        assert_eq!(
            values,
            ["25%", "17 / 20 requests", "5 resets left", "Unknown"]
        );
        let sections: Vec<_> = tile
            .windows
            .iter()
            .map(|window| window.counted.then_some(window.sections))
            .collect();
        assert_eq!(
            sections,
            [None, None, Some(5), None],
            "only exact reset counts are sectioned"
        );
        assert_eq!(
            tile.summary,
            "Provider, Same. Live source. daily: 25% used · 75% remaining · 100% limit. \
             Code review: 17 requests used · 3 requests remaining · 20 requests limit, \
             limited by provider. Banked: 5 resets remaining. \
             unknown: Usage unknown"
        );
    }

    #[test]
    fn opencode_member_rows_show_workspace_and_launch_but_not_opaque_id() {
        let member = |launch, used| {
            let mut meter = window("Rolling", UsageUnit::Fraction {});
            meter.used = Some(used);
            meter.remaining = Some(1.0 - used);
            let mut source = source(launch, None, "Shared workspace", vec![meter]);
            source.harness = HarnessKind::Opencode;
            let account = &mut source.report.accounts[0].account;
            account.provider_id = "opencode-go".into();
            account.local_id = Some("opaque-workspace".into());
            source
        };
        let view = fixture_view(vec![member("one", 0.25), member("two", 0.50)]);
        let projection = super::usage_projection(&view, NOW_MS, &UsageThresholds::default());
        for rows in [projection.accounts(), projection.details()] {
            assert_eq!(rows.row_count(), 2);
            for (row, (launch, fraction)) in rows.iter().zip([("one", 0.25), ("two", 0.50)]) {
                assert_eq!(row.account, "Unverified · Shared workspace");
                assert!(row.source.contains(&format!("Launch {launch}")));
                assert!(!row.source.contains("opaque-workspace"));
                assert_eq!(row.windows.row_data(0).unwrap().fraction, fraction);
            }
        }
    }

    #[test]
    fn quotas_run_shortest_first_with_their_own_clocks() {
        let timed = |id: &str, seconds, observed| UsageWindow {
            duration_seconds: seconds,
            observed_at_ms: Some(observed),
            ..window(id, UsageUnit::Fraction {})
        };
        let banked = UsageWindow {
            used: None,
            limit: None,
            resets_at_ms: None,
            ..window("banked", UsageUnit::Resets {})
        };
        let snapshot = UsageSnapshot {
            instance_id: "instance".into(),
            revision: 1,
            sources: vec![source(
                "one",
                Some("private"),
                "Private",
                vec![
                    banked,
                    timed("week-b", Some(604_800), NOW_MS),
                    timed("unknown", None, NOW_MS),
                    timed("week-a", Some(604_800), NOW_MS),
                    timed("five-hour", Some(18_000), NOW_MS - 60_000),
                    // Only OpenCode Go gives these names a period.
                    timed("rolling", None, NOW_MS),
                ],
            )],
        };
        let mut projection = usage_projection(&snapshot, NOW_MS, &UsageThresholds::default());
        projection.refresh_time(NOW_MS, true, None);
        for rows in [projection.accounts(), projection.details()] {
            let windows: Vec<_> = rows.row_data(0).unwrap().windows.iter().collect();
            let labels: Vec<_> = windows.iter().map(|row| row.label.as_str()).collect();
            assert_eq!(
                labels,
                [
                    "five-hour",
                    "week-b",
                    "week-a",
                    "banked",
                    "unknown",
                    "rolling"
                ]
            );
            assert_eq!(windows[0].age, "Quantity observed 1m ago");
            assert_eq!(windows[3].expiry, "Next expiry unknown");
            assert!(windows[3].reset.is_empty() && windows[4].expiry.is_empty());
        }
    }

    #[test]
    fn opencode_go_periods_order_rows_without_inventing_a_duration() {
        let omp = |id: &str, period: &str| {
            format!(r#"["{id}","opencode-go",null,null,null,null,null,true,"{period}","{period}"]"#)
        };
        let native = ["monthly", "weekly", "rolling"].map(|id| (id.to_owned(), None));
        let omp = [
            (omp("monthly", "monthly"), None),
            (omp("weekly", "7d"), Some(604_800)),
            (omp("rolling-5h", "5h"), Some(18_000)),
        ];
        for reported in [native, omp] {
            let windows = reported
                .iter()
                .map(|(id, seconds)| UsageWindow {
                    duration_seconds: *seconds,
                    ..window(id, UsageUnit::Fraction {})
                })
                .collect();
            let mut source = source("one", None, "Member", windows);
            source.report.accounts[0].account.provider_id = "opencode-go".into();
            let view = fixture_view(vec![source]);
            let projection = super::usage_projection(&view, NOW_MS, &UsageThresholds::default());
            for rows in [projection.accounts(), projection.details()] {
                let rows: Vec<_> = rows.row_data(0).unwrap().windows.iter().collect();
                assert!(
                    rows.iter()
                        .map(|row| row.id.as_str())
                        .eq(reported.iter().rev().map(|(id, _)| id.as_str()))
                );
                assert!(rows[2].duration.is_empty(), "a month has no fixed length");
            }
        }
    }

    #[test]
    fn known_providers_have_marks_and_others_keep_a_monogram() {
        for (id, brand) in [
            ("anthropic", Brand::Claude),
            ("openai", Brand::Openai),
            ("openai-codex", Brand::Openai),
            ("opencode", Brand::Opencode),
            ("opencode-go", Brand::Opencode),
            ("elsewhere", Brand::None),
        ] {
            let mut source = source("one", None, "Member", Vec::new());
            source.report.accounts[0].account.provider_id = id.into();
            let view = fixture_view(vec![source]);
            let projection = super::usage_projection(&view, NOW_MS, &UsageThresholds::default());
            let tile = projection.accounts().row_data(0).unwrap();
            assert_eq!((tile.brand, tile.monogram.as_str()), (brand, "P"), "{id}");
        }
    }

    #[test]
    fn rings_only_tell_apart_several_visible_tiles() {
        let accents = |view: &UsageView| -> Vec<_> {
            super::usage_projection(view, NOW_MS, &UsageThresholds::default())
                .accounts()
                .iter()
                .map(|tile| tile.accent)
                .collect()
        };
        let member = |launch| source(launch, Some(launch), launch, Vec::new());
        let mut view = fixture_view(vec![member("one"), member("two")]);
        assert_eq!(accents(&view), [0, 1]);
        // The daemon still reports several native accounts, collapsed into one group.
        let summary = &mut view.providers[0].summary;
        let folded = summary.pop().unwrap();
        summary[0].accounts.extend(folded.accounts);
        summary[0].reports.extend(folded.reports);
        assert!(view.providers[0].multiple_accounts);
        assert_eq!(accents(&view), [-1]);
    }

    #[test]
    fn only_the_open_tile_schedules_or_reformats_its_clocks() {
        let soon = source(
            "a",
            Some("first"),
            "First",
            vec![UsageWindow {
                resets_at_ms: Some(NOW_MS + 1_000),
                observed_at_ms: Some(NOW_MS),
                ..window("daily", UsageUnit::Fraction {})
            }],
        );
        let later = source(
            "b",
            Some("second"),
            "Second",
            vec![UsageWindow {
                resets_at_ms: None,
                observed_at_ms: Some(NOW_MS),
                ..window("daily", UsageUnit::Fraction {})
            }],
        );
        let view = fixture_view(vec![soon, later]);
        let mut projection = super::usage_projection(&view, NOW_MS, &UsageThresholds::default());
        assert_eq!(projection.accounts().row_count(), 2);
        assert_eq!(
            projection.refresh_time(NOW_MS, false, Some(1)),
            Some(NOW_MS + 60_000)
        );
        assert_eq!(
            projection.refresh_time(NOW_MS, true, Some(1)),
            Some(NOW_MS + 60_000)
        );
        let hidden = projection.accounts().row_data(0).unwrap().windows;
        projection.refresh_time(NOW_MS + 2_000, false, Some(1));
        assert_eq!(hidden.row_data(0).unwrap().reset, "Resets in <1m");
        assert_eq!(
            projection.refresh_time(NOW_MS + 2_000, false, Some(0)),
            Some(NOW_MS + 60_000)
        );
        assert_eq!(
            hidden.row_data(0).unwrap().reset,
            "Reset due · awaiting update"
        );
    }

    #[test]
    fn hidden_details_do_not_schedule_or_reformat_when_summary_is_visible() {
        let older = source(
            "a",
            Some("account"),
            "Account",
            vec![UsageWindow {
                resets_at_ms: Some(NOW_MS + 1_000),
                observed_at_ms: Some(NOW_MS - 2_000),
                ..window("daily", UsageUnit::Fraction {})
            }],
        );
        let newer = source(
            "b",
            Some("account"),
            "Account",
            vec![UsageWindow {
                resets_at_ms: None,
                observed_at_ms: Some(NOW_MS - 1_000),
                ..window("daily", UsageUnit::Fraction {})
            }],
        );
        let mut view = fixture_view(vec![older, newer]);
        let newer = view.providers[0].summary.remove(1);
        let group = &mut view.providers[0].summary[0];
        group.reports.extend(newer.reports);
        group.selected = newer.selected;
        group.windows = newer.windows;
        let mut projection = super::usage_projection(&view, NOW_MS, &UsageThresholds::default());
        assert_eq!(projection.accounts().row_count(), 1);
        let details = projection.details().row_data(0).unwrap().windows;
        assert_eq!(
            projection.refresh_time(NOW_MS, false, None),
            Some(NOW_MS + 59_000)
        );
        assert_eq!(
            projection.refresh_time(NOW_MS, true, None),
            Some(NOW_MS + 1_000)
        );
        assert_eq!(details.row_data(0).unwrap().reset, "Resets in <1m");
        projection.refresh_time(NOW_MS + 2_000, false, None);
        assert_eq!(details.row_data(0).unwrap().reset, "Resets in <1m");
        projection.refresh_time(NOW_MS + 2_000, true, None);
        assert_eq!(
            details.row_data(0).unwrap().reset,
            "Reset due · awaiting update"
        );
    }

    #[test]
    fn repeated_errors_keep_original_identity_and_same_launch_omp_rows_stay_distinguishable() {
        let mut first = source("a", Some("known"), "Shared", vec![]);
        first.report.accounts[0].observation = UsageObservation::Unavailable {
            reason: "Retry".into(),
        };
        let mut second = source("b", None, "Shared", vec![]);
        second.harness = HarnessKind::Omp;
        second.report.accounts[0].observation = first.report.accounts[0].observation.clone();
        let mut other = second.report.accounts[0].clone();
        second.report.accounts[0].account.local_id = Some("17".into());
        other.account.local_id = Some("18".into());
        second.report.accounts.push(other);
        let mut view = fixture_view(vec![first, second]);
        let details = &mut view.providers[0].details;
        details[0]
            .reports
            .extend([UsageReportRef(1, 0), UsageReportRef(1, 1)]);
        details.truncate(1);
        let projection = super::usage_projection(&view, NOW_MS, &UsageThresholds::default());
        let labels: Vec<_> = projection
            .details()
            .iter()
            .map(|row| row.account.to_string())
            .collect();
        assert_eq!(
            labels,
            [
                "Shared",
                "Unverified · Shared · Credential 17",
                "Unverified · Shared · Credential 18"
            ]
        );
    }

    #[test]
    fn zero_capacity_and_native_overage_are_not_normalized_away() {
        let snapshot = UsageSnapshot {
            instance_id: "instance".into(),
            revision: 1,
            sources: vec![source(
                "one",
                None,
                "",
                vec![UsageWindow {
                    used: Some(2.0),
                    remaining: Some(-2.0),
                    limit: Some(0.0),
                    ..window("overage", UsageUnit::Credits {})
                }],
            )],
        };
        let account = usage_projection(&snapshot, NOW_MS, &UsageThresholds::default())
            .accounts()
            .row_data(0)
            .unwrap();
        assert_eq!(
            account.windows.row_data(0).unwrap().amounts,
            "2 credits used · -2 credits remaining · 0 credits limit"
        );
        assert!(!account.windows.row_data(0).unwrap().show_gauge);
    }

    #[test]
    fn time_deadlines_update_resident_rows_without_refilling_due_windows() {
        let snapshot = UsageSnapshot {
            instance_id: "instance".into(),
            revision: 1,
            sources: vec![source(
                "one",
                None,
                "",
                vec![window("five-hour", UsageUnit::Fraction {})],
            )],
        };
        let mut projection = usage_projection(&snapshot, NOW_MS, &UsageThresholds::default());
        let accounts = projection.accounts();
        let windows = accounts.row_data(0).unwrap().windows;
        let original_amounts = windows.row_data(0).unwrap().amounts;
        let deadline = projection.refresh_time(NOW_MS, false, None).unwrap();
        projection.refresh_time(deadline - 1, false, None);
        assert_eq!(windows.row_data(0).unwrap().reset, "Resets in 20m");
        projection.refresh_time(deadline, false, None);
        assert_eq!(windows.row_data(0).unwrap().reset, "Resets in 19m");
        projection.refresh_time(1_320_000, false, None);
        assert_eq!(
            windows.row_data(0).unwrap().reset,
            "Reset due · awaiting update"
        );
        assert_eq!(windows.row_data(0).unwrap().amounts, original_amounts);
        assert_eq!(windows.row_data(0).unwrap().fraction, 0.25);
        assert!(
            accounts
                .row_data(0)
                .unwrap()
                .status
                .contains("Observed 21m ago")
        );
        projection.refresh_time(60_000, false, None);
        assert_eq!(windows.row_data(0).unwrap().reset, "Resets in 21m");
    }

    #[test]
    fn unknown_and_future_observation_clocks_do_not_use_report_receipt_time() {
        let mut source = source("one", None, "", vec![]);
        let entry = &mut source.report.accounts[0];
        entry.observed_at_ms = 0;
        entry.observation = UsageObservation::Available {
            source_at_ms: Some(NOW_MS + 1),
            windows: vec![],
        };
        let snapshot = UsageSnapshot {
            instance_id: "instance".into(),
            revision: 1,
            sources: vec![source],
        };
        let mut projection = usage_projection(&snapshot, NOW_MS, &UsageThresholds::default());
        let accounts = projection.accounts();
        assert!(
            accounts
                .row_data(0)
                .unwrap()
                .status
                .contains("Observation age unknown")
        );
        assert!(
            accounts
                .row_data(0)
                .unwrap()
                .status
                .contains("Provider age unknown")
        );
        projection.refresh_time(NOW_MS + 1, false, None);
        let status = accounts.row_data(0).unwrap().status;
        assert!(status.contains("Observation age unknown"));
        assert!(status.contains("Provider data <1m old"));
    }

    #[test]
    fn caller_thresholds_color_used_fraction_independently_of_native_restrictions() {
        let snapshot = UsageSnapshot {
            instance_id: "instance".into(),
            revision: 1,
            sources: vec![source(
                "one",
                None,
                "",
                vec![
                    UsageWindow {
                        limited: Some(true),
                        ..window("normal", UsageUnit::Fraction {})
                    },
                    UsageWindow {
                        used: Some(0.5),
                        remaining: None,
                        ..window("warning", UsageUnit::Fraction {})
                    },
                    UsageWindow {
                        used: Some(0.8),
                        remaining: None,
                        limited: Some(false),
                        ..window("critical", UsageUnit::Fraction {})
                    },
                    UsageWindow {
                        used: None,
                        remaining: Some(25.0),
                        limit: Some(100.0),
                        ..window("remaining-only", UsageUnit::Requests {})
                    },
                ],
            )],
        };
        let account = usage_projection(&snapshot, NOW_MS, &UsageThresholds::default())
            .accounts()
            .row_data(0)
            .unwrap();
        let rows: Vec<_> = account.windows.iter().collect();
        assert_eq!(
            rows.iter().map(|row| row.level).collect::<Vec<_>>(),
            [
                UsageLevel::Normal,
                UsageLevel::Warning,
                UsageLevel::Danger,
                UsageLevel::Warning
            ]
        );
        assert_eq!(
            rows.iter().map(|row| row.native_limit).collect::<Vec<_>>(),
            [
                UsageLimitState::Limited,
                UsageLimitState::Unknown,
                UsageLimitState::NotLimited,
                UsageLimitState::Unknown
            ]
        );
        assert_eq!(rows[3].fraction, 0.75);
        let policy = UsageThresholds::new(0.7, 0.9).unwrap();
        let account = usage_projection(&snapshot, NOW_MS, &policy)
            .accounts()
            .row_data(0)
            .unwrap();
        assert_eq!(
            account
                .windows
                .iter()
                .map(|row| row.level)
                .collect::<Vec<_>>(),
            [
                UsageLevel::Normal,
                UsageLevel::Normal,
                UsageLevel::Warning,
                UsageLevel::Warning
            ]
        );
    }

    #[test]
    fn capacity_reset_and_restriction_only_windows_never_fabricate_consumption() {
        let snapshot = UsageSnapshot {
            instance_id: "instance".into(),
            revision: 1,
            sources: vec![source(
                "one",
                None,
                "",
                vec![
                    UsageWindow {
                        used: None,
                        remaining: None,
                        limit: Some(100.0),
                        ..window("capacity", UsageUnit::Requests {})
                    },
                    UsageWindow {
                        used: None,
                        remaining: None,
                        limit: None,
                        ..window("reset-only", UsageUnit::Requests {})
                    },
                    UsageWindow {
                        used: None,
                        remaining: None,
                        limit: None,
                        resets_at_ms: None,
                        limited: Some(true),
                        notes: vec!["Applies only to coding models".into()],
                        ..window("restriction-only", UsageUnit::Requests {})
                    },
                ],
            )],
        };
        let account = usage_projection(&snapshot, NOW_MS, &UsageThresholds::default())
            .accounts()
            .row_data(0)
            .unwrap();
        let rows: Vec<_> = account.windows.iter().collect();
        assert!(
            rows.iter()
                .all(|row| !row.show_gauge && row.level == UsageLevel::Unknown)
        );
        assert_eq!(rows[0].amounts, "Usage unknown · 100 requests limit");
        assert_eq!(rows[0].native_limit, UsageLimitState::Unknown);
        assert_eq!(rows[1].amounts, "Usage unknown");
        assert_eq!(rows[1].reset, "Resets in 20m");
        assert_eq!(rows[2].amounts, "Usage unknown");
        assert_eq!(rows[2].reset, "Reset unknown");
        assert_eq!(rows[2].native_limit, UsageLimitState::Limited);
    }

    #[test]
    fn unavailable_and_unknown_values_never_become_zero() {
        let source = source(
            "one",
            None,
            "",
            vec![UsageWindow {
                used: None,
                remaining: None,
                limit: None,
                resets_at_ms: None,
                ..window("unknown", UsageUnit::Requests {})
            }],
        );
        let mut snapshot = UsageSnapshot {
            instance_id: "instance".into(),
            revision: 1,
            sources: vec![source],
        };
        let row = usage_projection(&snapshot, NOW_MS, &UsageThresholds::default())
            .accounts()
            .row_data(0)
            .unwrap();
        assert_eq!(row.windows.row_data(0).unwrap().amounts, "Usage unknown");
        assert_eq!(row.windows.row_data(0).unwrap().reset, "Reset unknown");
        snapshot.sources[0].report.accounts[0].observation = UsageObservation::Unavailable {
            reason: "not reported".into(),
        };
        let row = usage_projection(&snapshot, NOW_MS, &UsageThresholds::default())
            .accounts()
            .row_data(0)
            .unwrap();
        assert!(row.status.starts_with("Unavailable: not reported"));
        assert_eq!(row.windows.row_count(), 0);
    }

    #[test]
    fn unfocused_overview_never_infers_focus_from_a_publishers_selection() {
        let mut source = source(
            "one",
            Some("first"),
            "First",
            vec![window("five-hour", UsageUnit::Fraction {})],
        );
        let mut second = source.report.accounts[0].clone();
        second.account.account_id = Some("second".into());
        second.account.account_label = Some("Second".into());
        let mut other = second.clone();
        other.account.provider_id = "other".into();
        other.account.provider_name = "Other".into();
        source.report.accounts.extend([second, other]);
        let mut snapshot = UsageSnapshot {
            instance_id: "instance".into(),
            revision: 1,
            sources: vec![source],
        };
        let muted = |snapshot: &UsageSnapshot| {
            usage_projection(snapshot, NOW_MS, &UsageThresholds::default())
                .accounts()
                .iter()
                .map(|row| row.muted)
                .collect::<Vec<_>>()
        };
        assert_eq!(muted(&snapshot), [false, false, false]);
        snapshot.sources[0].report.active.push(UsageSelection {
            provider_id: "provider".into(),
            account_id: None,
            local_id: None,
        });
        assert_eq!(muted(&snapshot), [false, false, false]);
        snapshot.sources[0].report.active[0].account_id = Some("first".into());
        assert_eq!(muted(&snapshot), [false, false, false]);
        snapshot.sources[0].live = false;
        assert_eq!(muted(&snapshot), [true, true, true]);
    }

    #[test]
    fn native_version_requirements_survive_without_accounts_and_never_parse_reasons() {
        let mut origin = source("one", None, "", vec![]);
        origin.report.accounts.clear();
        origin.report.version_requirement = Some(UsageVersionRequirement {
            actual_version: None,
            minimum_version: "2.0.0".into(),
        });
        let mut snapshot = UsageSnapshot {
            instance_id: "instance".into(),
            revision: 1,
            sources: vec![origin],
        };
        let mut projection = usage_projection(&snapshot, NOW_MS, &UsageThresholds::default());
        assert_eq!(projection.accounts().row_count(), 0);
        assert!(projection.refresh_time(NOW_MS, false, None).is_none());
        let warning = projection.requirements().row_data(0).unwrap();
        assert!(warning.source.contains("Launch one"));
        assert!(warning.message.contains("Reported version: unknown"));
        snapshot.sources[0]
            .report
            .version_requirement
            .as_mut()
            .unwrap()
            .actual_version = Some("1.0.0".into());
        let projection = usage_projection(&snapshot, NOW_MS, &UsageThresholds::default());
        let warning = projection.requirements().row_data(0).unwrap();
        assert!(warning.message.contains("Reported version: 1.0.0"));
        snapshot.sources[0].live = false;
        let closed = usage_projection(&snapshot, NOW_MS, &UsageThresholds::default());
        let warning = closed.requirements().row_data(0).unwrap();
        assert!(warning.muted);
        assert!(warning.source.starts_with("Stale · source ended"));
        assert!(warning.message.contains("Reported version: 1.0.0"));
        snapshot.sources[0].report.version_requirement = None;
        let mut unrelated = source("two", None, "", vec![]);
        unrelated.report.accounts[0].observation = UsageObservation::Unavailable {
            reason: "Usage requires version 3.0.0 or later".into(),
        };
        snapshot.sources.push(unrelated);
        assert_eq!(
            usage_projection(&snapshot, NOW_MS, &UsageThresholds::default())
                .requirements()
                .row_count(),
            0
        );
    }

    #[test]
    fn ended_sources_preserve_independent_windows_identity_and_stale_state() {
        let current = source(
            "current",
            Some("private"),
            "private@example.test",
            vec![window("current", UsageUnit::Fraction {})],
        );
        let mut closed = source(
            "closed",
            Some("other-private"),
            "other@example.test",
            vec![window("closed", UsageUnit::Fraction {})],
        );
        closed.live = false;
        closed.report.version_requirement = Some(UsageVersionRequirement {
            actual_version: None,
            minimum_version: "2.0.0".into(),
        });
        let mut snapshot = UsageSnapshot {
            instance_id: "instance".into(),
            revision: 1,
            sources: vec![current, closed],
        };
        let projection = usage_projection(&snapshot, NOW_MS, &UsageThresholds::default());
        let rows: Vec<_> = projection.accounts().iter().collect();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].account, "private@example.test");
        assert_eq!(rows[1].account, "other@example.test");
        assert_eq!(rows[0].windows.row_data(0).unwrap().label, "current");
        assert_eq!(rows[1].windows.row_data(0).unwrap().label, "closed");
        assert!(!rows[0].muted);
        assert!(rows[1].muted);
        assert!(rows[1].status.contains("Stale · source ended"));
        assert_eq!(
            rows[1].windows.row_data(0).unwrap().amounts,
            "25% used · 75% remaining · 100% limit"
        );
        assert!(projection.requirements().row_data(0).unwrap().muted);
        snapshot.sources[0].live = false;
        let projection = usage_projection(&snapshot, NOW_MS, &UsageThresholds::default());
        assert_eq!(projection.accounts().row_count(), 2);
        assert!(projection.accounts().iter().all(|row| row.muted));
        assert_eq!(projection.requirements().row_count(), 1);
    }

    #[test]
    fn banked_inventory_keeps_positive_zero_and_unknown_counts_when_expiry_elapses() {
        let snapshot = UsageSnapshot {
            instance_id: "instance".into(),
            revision: 1,
            sources: vec![source(
                "one",
                None,
                "Inventory",
                vec![
                    UsageWindow {
                        used: None,
                        remaining: Some(5.0),
                        limit: None,
                        resets_at_ms: None,
                        next_expiry_at_ms: Some(NOW_MS + 30_000),
                        ..window("positive", UsageUnit::Resets {})
                    },
                    UsageWindow {
                        used: None,
                        remaining: Some(0.0),
                        limit: None,
                        resets_at_ms: None,
                        ..window("zero", UsageUnit::Resets {})
                    },
                    UsageWindow {
                        used: None,
                        remaining: None,
                        limit: None,
                        resets_at_ms: None,
                        ..window("unknown", UsageUnit::Resets {})
                    },
                ],
            )],
        };
        for source in &snapshot.sources {
            source.report.validate().unwrap();
        }
        let mut projection = usage_projection(&snapshot, NOW_MS, &UsageThresholds::default());
        let windows = projection.accounts().row_data(0).unwrap().windows;
        assert_eq!(windows.row_data(0).unwrap().amounts, "5 resets remaining");
        assert_eq!(windows.row_data(0).unwrap().expiry, "Next expiry in <1m");
        assert_eq!(windows.row_data(1).unwrap().amounts, "0 resets remaining");
        assert_eq!(windows.row_data(1).unwrap().expiry, "Next expiry unknown");
        assert_eq!(windows.row_data(2).unwrap().amounts, "Usage unknown");
        assert_eq!(windows.row_data(2).unwrap().expiry, "Next expiry unknown");
        assert!(
            windows
                .iter()
                .all(|row| row.reset.is_empty() && !row.show_gauge)
        );
        projection.refresh_time(NOW_MS + 30_000, false, None);
        assert_eq!(
            windows.row_data(0).unwrap().expiry,
            "Next expiry elapsed · awaiting update"
        );
        assert_eq!(windows.row_data(0).unwrap().amounts, "5 resets remaining");
        assert_eq!(windows.row_data(1).unwrap().amounts, "0 resets remaining");
        assert_eq!(windows.row_data(2).unwrap().amounts, "Usage unknown");
    }

    #[test]
    fn expiry_and_refill_advance_independently_on_resident_rows() {
        let snapshot = UsageSnapshot {
            instance_id: "instance".into(),
            revision: 1,
            sources: vec![source(
                "one",
                None,
                "Inventory",
                vec![
                    UsageWindow {
                        resets_at_ms: Some(NOW_MS + 600_000),
                        ..window("quota", UsageUnit::Fraction {})
                    },
                    UsageWindow {
                        used: None,
                        remaining: Some(5.0),
                        limit: None,
                        resets_at_ms: None,
                        next_expiry_at_ms: Some(NOW_MS + 30_000),
                        ..window("banked", UsageUnit::Resets {})
                    },
                ],
            )],
        };
        for source in &snapshot.sources {
            source.report.validate().unwrap();
        }
        let mut projection = usage_projection(&snapshot, NOW_MS, &UsageThresholds::default());
        let windows = projection.accounts().row_data(0).unwrap().windows;
        assert_eq!(windows.row_data(0).unwrap().reset, "Resets in 10m");
        assert!(windows.row_data(0).unwrap().expiry.is_empty());
        assert!(windows.row_data(1).unwrap().reset.is_empty());
        assert_eq!(windows.row_data(1).unwrap().expiry, "Next expiry in <1m");
        projection.refresh_time(NOW_MS + 30_000, false, None);
        assert_eq!(windows.row_data(0).unwrap().reset, "Resets in 9m");
        assert_eq!(
            windows.row_data(1).unwrap().expiry,
            "Next expiry elapsed · awaiting update"
        );
        assert_eq!(windows.row_data(1).unwrap().amounts, "5 resets remaining");
        projection.refresh_time(NOW_MS + 600_000, false, None);
        assert_eq!(
            windows.row_data(0).unwrap().reset,
            "Reset due · awaiting update"
        );
        assert_eq!(
            windows.row_data(0).unwrap().amounts,
            "25% used · 75% remaining · 100% limit"
        );
        assert_eq!(windows.row_data(1).unwrap().amounts, "5 resets remaining");
        assert_eq!(
            windows.row_data(1).unwrap().expiry,
            "Next expiry elapsed · awaiting update"
        );
    }

    #[test]
    fn quantity_samples_keep_their_own_age_through_younger_account_and_clock_updates() {
        let now = 3_600_000;
        let mut snapshot = UsageSnapshot {
            instance_id: "instance".into(),
            revision: 1,
            sources: vec![source(
                "one",
                None,
                "Inventory",
                vec![
                    UsageWindow {
                        observed_at_ms: Some(now - 600_000),
                        resets_at_ms: Some(now + 600_000),
                        ..window("quantity", UsageUnit::Fraction {})
                    },
                    UsageWindow {
                        observed_at_ms: Some(now - 60_000),
                        ..window("daily", UsageUnit::Fraction {})
                    },
                    UsageWindow {
                        used: None,
                        remaining: Some(5.0),
                        limit: None,
                        resets_at_ms: None,
                        observed_at_ms: Some(now - 1_200_000),
                        next_expiry_at_ms: Some(now + 30_000),
                        ..window("banked", UsageUnit::Resets {})
                    },
                    UsageWindow {
                        observed_at_ms: Some(0),
                        ..window("unknown", UsageUnit::Requests {})
                    },
                    UsageWindow {
                        observed_at_ms: Some(now + 60_000),
                        ..window("future", UsageUnit::Tokens {})
                    },
                    window("legacy", UsageUnit::Credits {}),
                ],
            )],
        };
        snapshot.sources[0].report.accounts[0].observed_at_ms = now - 60_000;
        snapshot.sources[0].report.validate().unwrap();
        let mut projection = usage_projection(&snapshot, now, &UsageThresholds::default());
        let windows = projection.accounts().row_data(0).unwrap().windows;
        assert_eq!(
            windows.row_data(0).unwrap().age,
            "Quantity observed 10m ago"
        );
        assert_eq!(windows.row_data(1).unwrap().age, "Quantity observed 1m ago");
        assert_eq!(
            windows.row_data(2).unwrap().age,
            "Quantity observed 20m ago"
        );
        assert_eq!(
            windows.row_data(3).unwrap().age,
            "Quantity observation age unknown"
        );
        assert_eq!(
            windows.row_data(4).unwrap().age,
            "Quantity observation age unknown"
        );
        assert_eq!(windows.row_data(5).unwrap().age, "Quantity observed 1m ago");
        projection.refresh_time(now + 30_000, false, None);
        assert_eq!(
            windows.row_data(0).unwrap().age,
            "Quantity observed 10m ago"
        );
        assert_eq!(windows.row_data(0).unwrap().reset, "Resets in 9m");
        assert_eq!(
            windows.row_data(2).unwrap().age,
            "Quantity observed 20m ago"
        );
        assert_eq!(windows.row_data(2).unwrap().amounts, "5 resets remaining");
        assert_eq!(
            windows.row_data(2).unwrap().expiry,
            "Next expiry elapsed · awaiting update"
        );
        assert_eq!(
            windows.row_data(3).unwrap().age,
            "Quantity observation age unknown"
        );
        assert_eq!(
            windows.row_data(4).unwrap().age,
            "Quantity observation age unknown"
        );
        snapshot.revision += 1;
        snapshot.sources[0].report.accounts[0].observed_at_ms = now;
        let newer = usage_projection(&snapshot, now, &UsageThresholds::default());
        let newer = newer.accounts().row_data(0).unwrap().windows;
        assert_eq!(newer.row_data(0).unwrap().age, "Quantity observed 10m ago");
        assert_eq!(newer.row_data(2).unwrap().age, "Quantity observed 20m ago");
        assert_eq!(
            newer.row_data(3).unwrap().age,
            "Quantity observation age unknown"
        );
        assert_eq!(newer.row_data(5).unwrap().age, "Quantity observed <1m ago");
    }
}
