use crate::{
    AppWindow, UsageAccountRow, UsageLevel, UsageLimitState, UsageRequirementRow, UsageWindowRow,
};
use bkpr_protocol::usage::{
    UsageAccountKey, UsageObservation, UsageSeverity, UsageSnapshot, UsageThresholds, UsageUnit,
    UsageWindow, time::RelativeTime,
};
use slint::{ComponentHandle, Model, ModelRc, Timer, TimerMode, VecModel};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    fmt::Write as _,
    rc::Rc,
    time::Duration,
};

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
        amounts: amounts.join(" · ").into(),
        reset: Default::default(),
        expiry: Default::default(),
        age: Default::default(),
        show_gauge: fraction.is_some(),
        fraction: fraction.unwrap_or_default().clamp(0.0, 1.0) as f32,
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
    requirements: ModelRc<UsageRequirementRow>,
    times: Vec<AccountTimes>,
    projected_at_ms: Option<u64>,
    next_change_at_ms: Option<u64>,
}

impl UsageProjection {
    /// Shared resident rows for the usage card.
    pub fn accounts(&self) -> ModelRc<UsageAccountRow> {
        self.accounts.clone()
    }

    /// Source-qualified native API requirements, including sources without account observations.
    pub fn requirements(&self) -> ModelRc<UsageRequirementRow> {
        self.requirements.clone()
    }

    /// Next Unix-millisecond deadline that can change a visible label.
    pub fn next_change_at_ms(&self) -> Option<u64> {
        self.next_change_at_ms
    }

    /// Advance relative labels at their deadline or after a backwards clock correction.
    pub fn refresh_time(&mut self, now_ms: u64) {
        if self
            .projected_at_ms
            .is_some_and(|previous| now_ms >= previous)
            && self
                .next_change_at_ms
                .is_none_or(|deadline| now_ms < deadline)
        {
            return;
        }
        let mut next = None;
        for (index, times) in self.times.iter().enumerate() {
            let mut row = self
                .accounts
                .row_data(index)
                .expect("usage account timing row");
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
                self.accounts.set_row_data(index, row.clone());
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
        self.projected_at_ms = Some(now_ms);
        self.next_change_at_ms = next;
    }
}

fn note_deadline(next: &mut Option<u64>, value: RelativeTime) {
    if let Some(deadline) = value.next_change_at_ms {
        *next = Some(next.map_or(deadline, |previous| previous.min(deadline)));
    }
}

/// Project every native observation with caller-owned severity policy and an explicit display clock.
/// Unknown credentials remain source-local; single-account labels are omitted.
pub fn usage_projection(
    snapshot: &UsageSnapshot,
    now_ms: u64,
    thresholds: &UsageThresholds,
) -> UsageProjection {
    let relevance = snapshot.selection_filter(None);
    let mut identities: HashMap<&str, HashSet<UsageAccountKey<'_>>> = HashMap::new();
    for source in &snapshot.sources {
        for entry in &source.report.accounts {
            identities
                .entry(&entry.account.provider_id)
                .or_default()
                .insert(entry.account.key(&source.launch_id));
        }
    }
    let mut rows = Vec::new();
    let mut times = Vec::new();
    let mut requirements = Vec::new();
    for source in &snapshot.sources {
        let provenance: slint::SharedString = format!(
            "{} · Pane {} · Launch {}",
            source.harness.display_name(),
            source.pane_id,
            source.launch_id
        )
        .into();
        if let Some(requirement) = &source.report.version_requirement {
            requirements.push(UsageRequirementRow {
                source: if source.live {
                    provenance.clone()
                } else {
                    format!("Stale · source ended · {provenance}").into()
                },
                message: format!(
                    "Usage requires {} {} or later\nReported version: {}",
                    source.harness.display_name(),
                    requirement.minimum_version,
                    requirement.actual_version.as_deref().unwrap_or("unknown")
                )
                .into(),
                muted: !source.live,
            });
        }
        for entry in &source.report.accounts {
            let account = &entry.account;
            let multiple = identities[account.provider_id.as_str()].len() > 1;
            let label = if !multiple {
                String::new()
            } else if account.claude_profile_id(source.harness).is_some() {
                String::from("Local profile")
            } else if account.account_id.is_none() {
                let mut label = String::from("Unknown account");
                if let Some(name) = account
                    .account_label
                    .as_deref()
                    .filter(|name| !name.is_empty())
                {
                    label.push_str(" · ");
                    label.push_str(name);
                }
                if let Some(id) = account.local_id.as_deref()
                    && source.opencode_workspace_id(account).is_none()
                {
                    label.push_str(" · Credential ");
                    label.push_str(id);
                }
                label.push_str(" · ");
                label.push_str(&source.launch_id);
                label
            } else {
                account
                    .account_label
                    .as_deref()
                    .filter(|label| !label.is_empty())
                    .or(account.account_id.as_deref())
                    .unwrap_or_default()
                    .to_owned()
            };
            let origin = if source.live {
                "Live source"
            } else {
                "Stale · source ended"
            };
            let (prefix, source_at_ms, empty_windows, windows): (String, _, _, &[UsageWindow]) =
                match &entry.observation {
                    UsageObservation::Available {
                        source_at_ms,
                        windows,
                    } => (origin.into(), *source_at_ms, windows.is_empty(), windows),
                    UsageObservation::Unavailable { reason } => (
                        format!("Unavailable: {reason} · {origin}"),
                        None,
                        false,
                        &[],
                    ),
                };
            let muted = !source.live || !relevance.matches(account.key(&source.launch_id));
            rows.push(UsageAccountRow {
                provider_id: account.provider_id.as_str().into(),
                provider: if account.provider_name.is_empty() {
                    &account.provider_id
                } else {
                    &account.provider_name
                }
                .as_str()
                .into(),
                account: label.into(),
                source: provenance.clone(),
                status: Default::default(),
                muted,
                windows: ModelRc::new(VecModel::from(
                    windows
                        .iter()
                        .map(|window| window_row(window, thresholds))
                        .collect::<Vec<_>>(),
                )),
            });
            times.push(AccountTimes {
                prefix,
                observed_at_ms: entry.observed_at_ms,
                source_at_ms,
                empty_windows,
                windows: windows
                    .iter()
                    .map(|window| WindowTimes {
                        clock: match window.unit {
                            UsageUnit::Resets {} => WindowTime::Expiry(window.next_expiry_at_ms),
                            _ => WindowTime::Reset(window.resets_at_ms),
                        },
                        observed_at_ms: window.observed_at_ms.unwrap_or(entry.observed_at_ms),
                    })
                    .collect(),
            });
        }
    }
    let mut projection = UsageProjection {
        accounts: ModelRc::new(VecModel::from(rows)),
        requirements: ModelRc::new(VecModel::from(requirements)),
        times,
        projected_at_ms: None,
        next_change_at_ms: None,
    };
    projection.refresh_time(now_ms);
    projection
}

fn fixture_snapshot(now_ms: u64) -> UsageSnapshot {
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
    UsageSnapshot {
        instance_id: "offline-fixture".into(),
        revision: 1,
        sources: vec![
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
        ],
    }
}

struct FixtureUsage {
    view: slint::Weak<AppWindow>,
    projection: RefCell<UsageProjection>,
    timer: Timer,
}

impl FixtureUsage {
    fn refresh(self: &Rc<Self>) {
        self.timer.stop();
        if !self
            .view
            .upgrade()
            .is_some_and(|view| view.get_usage_visible())
        {
            return;
        }
        let now_ms = display_now_ms();
        let mut projection = self.projection.borrow_mut();
        projection.refresh_time(now_ms);
        let next = projection.next_change_at_ms();
        drop(projection);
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
    use bkpr_protocol::{
        HarnessKind,
        usage::{
            AccountUsage, UsageAccount, UsageReport, UsageSelection, UsageSource,
            UsageVersionRequirement,
        },
    };
    use slint::Model;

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
    fn unknown_accounts_remain_source_qualified_and_duplicate_known_accounts_stay_private() {
        let mut snapshot = UsageSnapshot {
            instance_id: "instance".into(),
            revision: 1,
            sources: vec![
                source("one", Some("same"), "private", vec![]),
                source("two", Some("same"), "private", vec![]),
            ],
        };
        snapshot.sources[0].report.accounts[0].account.local_id = Some("credential-one".into());
        snapshot.sources[1].report.accounts[0].account.local_id = Some("credential-two".into());
        assert!(
            usage_projection(&snapshot, NOW_MS, &UsageThresholds::default())
                .accounts()
                .iter()
                .all(|row| row.account.is_empty())
        );
        snapshot.sources.push(source("three", None, "", vec![]));
        snapshot.sources.push(source("four", None, "", vec![]));
        let rows: Vec<_> = usage_projection(&snapshot, NOW_MS, &UsageThresholds::default())
            .accounts()
            .iter()
            .collect();
        assert_eq!(rows[0].account, "private");
        assert_eq!(rows[2].account, "Unknown account · three");
        assert_eq!(rows[3].account, "Unknown account · four");
    }

    #[test]
    fn opencode_members_show_workspace_name_and_launch_without_a_credential_label() {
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
        let snapshot = UsageSnapshot {
            instance_id: "instance".into(),
            revision: 1,
            sources: vec![member("one", 0.25), member("two", 0.5)],
        };
        let rows: Vec<_> = usage_projection(&snapshot, NOW_MS, &UsageThresholds::default())
            .accounts()
            .iter()
            .map(|row| (row.account, row.windows.row_data(0).unwrap().amounts))
            .collect();
        assert_eq!(
            rows,
            [
                (
                    "Unknown account · Shared workspace · one".into(),
                    "25% used · 75% remaining · 100% limit".into(),
                ),
                (
                    "Unknown account · Shared workspace · two".into(),
                    "50% used · 50% remaining · 100% limit".into(),
                ),
            ]
        );
    }

    #[test]
    fn claude_profile_labels_exclude_opaque_ids_for_both_live_observations() {
        let profile_id = format!("claude-profile:{}", "b".repeat(64));
        let profile = |launch| {
            let mut profile = source(
                launch,
                None,
                "",
                vec![window("5 hours", UsageUnit::Fraction {})],
            );
            profile.harness = HarnessKind::Claude;
            let account = &mut profile.report.accounts[0].account;
            account.provider_id = "anthropic".into();
            account.provider_name = "Anthropic".into();
            account.local_id = Some(profile_id.clone());
            profile
        };
        let mut unavailable = profile("unavailable");
        unavailable.report.accounts[0].observation = UsageObservation::Unavailable {
            reason: "No native reading".into(),
        };
        let snapshot = UsageSnapshot {
            instance_id: "instance".into(),
            revision: 1,
            sources: vec![profile("measured"), unavailable],
        };
        let rows: Vec<_> = usage_projection(&snapshot, NOW_MS, &UsageThresholds::default())
            .accounts()
            .iter()
            .collect();
        assert_eq!(rows[0].account, "Local profile");
        assert_eq!(rows[1].account, "Local profile");
        assert_eq!(rows[0].windows.row_data(0).unwrap().label, "5 hours");
        assert!(rows[1].status.contains("No native reading"));
    }

    #[test]
    fn same_launch_unknown_credentials_keep_independent_windows_and_honest_labels() {
        let mut source = source(
            "one",
            None,
            "",
            vec![window("first", UsageUnit::Requests {})],
        );
        let mut second = source.report.accounts[0].clone();
        source.report.accounts[0].account.local_id = Some("credential-one".into());
        second.account.local_id = Some("credential-two".into());
        second.observation = UsageObservation::Available {
            source_at_ms: None,
            windows: vec![window("second", UsageUnit::Credits {})],
        };
        source.report.accounts.push(second);
        let mut snapshot = UsageSnapshot {
            instance_id: "instance".into(),
            revision: 1,
            sources: vec![source],
        };
        let rows: Vec<_> = usage_projection(&snapshot, NOW_MS, &UsageThresholds::default())
            .accounts()
            .iter()
            .collect();
        assert_eq!(
            rows[0].account,
            "Unknown account · Credential credential-one · one"
        );
        assert_eq!(
            rows[1].account,
            "Unknown account · Credential credential-two · one"
        );
        assert_eq!(rows[0].windows.row_data(0).unwrap().label, "first");
        assert_eq!(rows[1].windows.row_data(0).unwrap().label, "second");
        snapshot.sources[0].report.active.push(UsageSelection {
            provider_id: "provider".into(),
            account_id: None,
            local_id: Some("credential-two".into()),
        });
        let rows: Vec<_> = usage_projection(&snapshot, NOW_MS, &UsageThresholds::default())
            .accounts()
            .iter()
            .collect();
        assert!(!rows[0].muted);
        assert!(!rows[1].muted);
        assert_eq!(rows[0].windows.row_count(), 1);
        assert_eq!(rows[1].windows.row_count(), 1);
        snapshot.sources[0].report.active.clear();
        snapshot.sources[0].report.accounts.pop();
        assert!(
            usage_projection(&snapshot, NOW_MS, &UsageThresholds::default())
                .accounts()
                .row_data(0)
                .unwrap()
                .account
                .is_empty()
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
        let deadline = projection.next_change_at_ms().unwrap();
        projection.refresh_time(deadline - 1);
        assert_eq!(windows.row_data(0).unwrap().reset, "Resets in 20m");
        projection.refresh_time(deadline);
        assert_eq!(windows.row_data(0).unwrap().reset, "Resets in 19m");
        projection.refresh_time(1_320_000);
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
        projection.refresh_time(60_000);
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
        projection.refresh_time(NOW_MS + 1);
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
        let projection = usage_projection(&snapshot, NOW_MS, &UsageThresholds::default());
        assert_eq!(projection.accounts().row_count(), 0);
        assert!(projection.next_change_at_ms().is_none());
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
        projection.refresh_time(NOW_MS + 30_000);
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
        projection.refresh_time(NOW_MS + 30_000);
        assert_eq!(windows.row_data(0).unwrap().reset, "Resets in 9m");
        assert_eq!(
            windows.row_data(1).unwrap().expiry,
            "Next expiry elapsed · awaiting update"
        );
        assert_eq!(windows.row_data(1).unwrap().amounts, "5 resets remaining");
        projection.refresh_time(NOW_MS + 600_000);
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
        projection.refresh_time(now + 30_000);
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
