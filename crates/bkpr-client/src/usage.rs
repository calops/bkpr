//! Provider/account policy and cached presentation of supplied native usage facts.
use crate::metadata::clean;
use bkpr_protocol::usage::{AccountUsage, UsageSnapshot, UsageSource, UsageUnit, UsageWindow};
use bkpr_tui_framework::{
    Role,
    metric_card::{Layout, Row, Scroll, Viewport},
};
use std::collections::BTreeMap;
use time::OffsetDateTime;

pub(crate) const SURFACE_ID: &str = "ui:usage";

struct DisplayRow {
    label: String,
    value: String,
    fraction: Option<f64>,
    role: Role,
}

impl DisplayRow {
    fn text(label: impl Into<String>, value: impl Into<String>, role: Role) -> Self {
        Self {
            label: label.into(),
            value: value.into(),
            fraction: None,
            role,
        }
    }
    fn row(&self) -> Row<'_> {
        match self.fraction {
            Some(fraction) => Row::Gauge {
                fraction,
                label: &self.label,
                role: self.role,
            },
            None => Row::Text {
                label: &self.label,
                value: &self.value,
                role: self.role,
            },
        }
    }
}

pub(crate) struct State {
    snapshot: Option<UsageSnapshot>,
    focused_launch: Option<String>,
    rows: Vec<DisplayRow>,
    viewport: Viewport,
    pub(crate) focused: bool,
}

impl Default for State {
    fn default() -> Self {
        Self {
            snapshot: None,
            focused_launch: None,
            rows: vec![DisplayRow::text("No usage reported", "", Role::Muted)],
            viewport: Viewport::default(),
            focused: false,
        }
    }
}

impl State {
    pub(crate) fn update(&mut self, snapshot: UsageSnapshot) {
        if self
            .snapshot
            .as_ref()
            .is_some_and(|old| old.instance_id != snapshot.instance_id)
        {
            self.viewport = Viewport::default();
        }
        self.snapshot = Some(snapshot);
        self.rebuild();
    }
    pub(crate) fn unavailable(&mut self, reason: &str) {
        self.snapshot = None;
        self.rows.clear();
        self.rows
            .push(DisplayRow::text("Usage unavailable", "", Role::Muted));
        self.rows
            .push(DisplayRow::text(clean(reason), "", Role::Muted));
    }
    pub(crate) fn focus(&mut self, launch: Option<&str>) {
        if self.focused_launch.as_deref() != launch {
            self.focused_launch = launch.map(str::to_owned);
            self.rebuild();
        }
    }
    pub(crate) fn len(&self) -> usize {
        self.rows.len()
    }
    pub(crate) fn viewport(&self) -> Viewport {
        self.viewport
    }
    pub(crate) fn scroll(&mut self, scroll: Scroll, layout: Layout) {
        self.viewport.scroll(scroll, layout);
    }
    pub(crate) fn rows(&self) -> impl Iterator<Item = Row<'_>> {
        self.rows.iter().map(DisplayRow::row)
    }

    fn rebuild(&mut self) {
        let Some(snapshot) = &self.snapshot else {
            return;
        };
        use bkpr_protocol::usage::UsageObservation;
        type Key<'a> = (&'a str, Option<&'a str>, Option<&'a str>);
        let mut groups = BTreeMap::<Key<'_>, Vec<(&UsageSource, &AccountUsage)>>::new();
        for source in &snapshot.sources {
            for usage in &source.report.accounts {
                let account = &usage.account;
                groups
                    .entry((
                        &account.provider_id,
                        account.account_id.as_deref(),
                        account
                            .account_id
                            .is_none()
                            .then_some(source.launch_id.as_str()),
                    ))
                    .or_default()
                    .push((source, usage));
            }
        }
        let mut provider_counts = BTreeMap::<&str, usize>::new();
        for key in groups.keys() {
            *provider_counts.entry(key.0).or_default() += 1;
        }
        let active = snapshot.sources.iter().find(|source| {
            source.live && Some(source.launch_id.as_str()) == self.focused_launch.as_deref()
        });
        self.rows.clear();
        for (key, observations) in &groups {
            let &(source, usage) = observations
                .iter()
                .max_by_key(|(source, usage)| observation_order(source, usage))
                .expect("nonempty account group");
            let multiple = provider_counts[key.0] > 1;
            let relevant = active.is_some_and(|active| {
                active.report.active.iter().any(|selection| {
                    selection.provider_id == key.0
                        && match key.1 {
                            Some(account) => selection.account_id.as_deref() == Some(account),
                            None => {
                                key.2 == Some(active.launch_id.as_str())
                                    && selection.account_id.is_none()
                            }
                        }
                })
            });
            let role = if relevant && source.live {
                provider_role(key.0)
            } else {
                Role::Muted
            };
            let name = clean(&usage.account.provider_name);
            self.rows.push(DisplayRow::text(
                format!("{} {name}", provider_icon(key.0)),
                "",
                role,
            ));
            if multiple {
                let label = usage
                    .account
                    .account_label
                    .as_deref()
                    .or(usage.account.account_id.as_deref());
                let label = label.map(clean).unwrap_or_else(|| {
                    format!(
                        "Unknown account · {}",
                        source.launch_id.chars().take(8).collect::<String>()
                    )
                });
                self.rows.push(DisplayRow::text(label, "", role));
            }
            let mut windows = BTreeMap::<&str, (&UsageSource, u64, &UsageWindow)>::new();
            for &(source, usage) in observations {
                if let UsageObservation::Available {
                    source_at_ms,
                    windows: reported,
                } = &usage.observation
                {
                    for window in reported {
                        let observed_at = source_at_ms.unwrap_or(usage.observed_at_ms);
                        let entry =
                            windows
                                .entry(&window.id)
                                .or_insert((source, observed_at, window));
                        if (source.live, observed_at, source.launch_id.as_str())
                            > (entry.0.live, entry.1, entry.0.launch_id.as_str())
                        {
                            *entry = (source, observed_at, window);
                        }
                    }
                }
            }
            if windows.is_empty() {
                let message = match &usage.observation {
                    UsageObservation::Unavailable { reason } => clean(reason),
                    UsageObservation::Available { .. } => "No reported windows".into(),
                };
                self.rows.push(DisplayRow::text(message, "", Role::Muted));
                self.rows.push(observed(source, usage.observed_at_ms));
            }
            for (_, (source, source_at, window)) in windows {
                let fraction = used_fraction(window);
                let role = if !relevant || !source.live {
                    Role::Muted
                } else if fraction.is_some_and(|value| value >= 0.95) {
                    Role::Error
                } else if fraction.is_some_and(|value| value >= 0.8) {
                    Role::Warning
                } else {
                    provider_role(key.0)
                };
                self.rows
                    .push(DisplayRow::text(clean(&window.label), amount(window), role));
                let reset = window
                    .resets_at_ms
                    .map(|instant| format!("↻ {}", timestamp(instant)))
                    .unwrap_or_else(|| "Reset unknown".into());
                self.rows.push(DisplayRow {
                    label: reset,
                    value: String::new(),
                    fraction,
                    role,
                });
                self.rows.push(observed(source, source_at));
            }
        }
        if self.rows.is_empty() {
            self.rows
                .push(DisplayRow::text("No usage reported", "", Role::Muted));
        }
    }
}

fn observation_order<'a>(source: &'a UsageSource, usage: &AccountUsage) -> (bool, u64, &'a str) {
    (source.live, usage.observed_at_ms, &source.launch_id)
}

fn observed(source: &UsageSource, observed_at: u64) -> DisplayRow {
    DisplayRow::text(
        if source.live { "Observed" } else { "Stale" },
        timestamp(observed_at),
        Role::Muted,
    )
}

fn timestamp(ms: u64) -> String {
    match OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000) {
        Ok(time) => format!(
            "{:02}-{:02} {:02}:{:02}Z",
            u8::from(time.month()),
            time.day(),
            time.hour(),
            time.minute()
        ),
        Err(_) => "Unknown time".into(),
    }
}

fn used_fraction(window: &UsageWindow) -> Option<f64> {
    let total = window
        .limit
        .or(matches!(window.unit, UsageUnit::Fraction {}).then_some(1.0))?;
    if !total.is_finite() || total <= 0.0 {
        return None;
    }
    let used = window
        .used
        .or_else(|| window.remaining.map(|remaining| total - remaining))?;
    (used.is_finite() && used >= 0.0).then_some(used / total)
}

fn amount(window: &UsageWindow) -> String {
    let fraction = matches!(window.unit, UsageUnit::Fraction {});
    let unit = match &window.unit {
        UsageUnit::Fraction {} => "%",
        UsageUnit::Tokens {} => "tokens",
        UsageUnit::Requests {} => "requests",
        UsageUnit::Credits {} => "credits",
        UsageUnit::Currency { code } => code,
        UsageUnit::Other { label } => label,
    };
    let number = |value: f64| {
        if fraction {
            format!("{:.0}", value * 100.0)
        } else if value.fract() == 0.0 {
            format!("{value:.0}")
        } else {
            format!("{value:.2}")
        }
    };
    let finite = |value: Option<f64>| value.filter(|value| value.is_finite());
    let unit = clean(unit);
    match (
        finite(window.used),
        finite(window.remaining),
        finite(window.limit),
    ) {
        (Some(used), _, Some(limit)) => format!("{}/{} {unit} used", number(used), number(limit)),
        (Some(used), _, None) => format!("{} {unit} used", number(used)),
        (None, Some(left), Some(limit)) => {
            format!("{}/{} {unit} left", number(left), number(limit))
        }
        (None, Some(left), None) => format!("{} {unit} left", number(left)),
        (None, None, Some(limit)) => format!("{} {unit} limit", number(limit)),
        _ => "Unknown usage".into(),
    }
}

fn provider_icon(provider: &str) -> &'static str {
    match provider {
        "anthropic" => "\u{ec82}",
        "openai" | "openai-codex" => "\u{ec81}",
        "google" | "google-gemini-cli" | "google-antigravity" => "\u{f1a0}",
        "github-copilot" | "github" => "\u{ec1e}",
        "amazon-bedrock" | "amazon" => "\u{f270}",
        "azure" | "azure-openai" => "\u{ebd8}",
        _ => "◇",
    }
}

fn provider_role(provider: &str) -> Role {
    match provider {
        "anthropic" => Role::Warning,
        "openai" | "openai-codex" => Role::Success,
        "google" | "google-gemini-cli" | "google-antigravity" => Role::Info,
        "github-copilot" | "github" => Role::BrightAccent,
        _ => Role::Accent,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bkpr_protocol::{HarnessKind, usage::*};

    fn source(launch: &str, account: Option<&str>, labels: &[&str]) -> UsageSource {
        UsageSource {
            launch_id: launch.into(),
            pane_id: launch.into(),
            harness: HarnessKind::Omp,
            observed_at_ms: 1000,
            live: true,
            report: UsageReport {
                sequence: 1,
                active: vec![UsageSelection {
                    provider_id: "anthropic".into(),
                    account_id: account.map(str::to_owned),
                }],
                accounts: vec![AccountUsage {
                    account: UsageAccount {
                        provider_id: "anthropic".into(),
                        provider_name: "Anthropic".into(),
                        account_id: account.map(str::to_owned),
                        account_label: Some("Work".into()),
                    },
                    observed_at_ms: 1000,
                    observation: UsageObservation::Available {
                        source_at_ms: None,
                        windows: labels
                            .iter()
                            .map(|label| UsageWindow {
                                id: (*label).into(),
                                label: (*label).into(),
                                unit: UsageUnit::Fraction {},
                                used: None,
                                remaining: Some(0.25),
                                limit: None,
                                resets_at_ms: Some(0),
                                duration_seconds: None,
                            })
                            .collect(),
                    },
                }],
            },
        }
    }

    #[test]
    fn preserves_arbitrary_windows_and_disambiguates_only_multiple_accounts() {
        let mut state = State::default();
        state.update(UsageSnapshot {
            instance_id: "one".into(),
            revision: 1,
            sources: vec![source(
                "one",
                Some("a"),
                &["5h", "7d", "Opus", "provider bucket"],
            )],
        });
        assert!(!state.rows.iter().any(|row| row.label == "Work"));
        for label in ["5h", "7d", "Opus", "provider bucket"] {
            assert!(
                state
                    .rows
                    .iter()
                    .any(|row| row.label == label && row.value == "25 % left")
            );
        }
        assert!(state.rows.iter().all(|row| row.role == Role::Muted));
        state.focus(Some("one"));
        assert!(
            state
                .rows
                .iter()
                .any(|row| row.label == "5h" && row.role != Role::Muted)
        );
        let mut snapshot = state.snapshot.take().unwrap();
        snapshot.sources.push(source("two", Some("b"), &["weekly"]));
        state.update(snapshot);
        assert_eq!(
            state.rows.iter().filter(|row| row.label == "Work").count(),
            2
        );
    }

    #[test]
    fn unknown_accounts_never_merge_and_retired_sources_never_emphasize() {
        let mut state = State::default();
        let mut retired = source("old", None, &["5h"]);
        retired.live = false;
        state.update(UsageSnapshot {
            instance_id: "one".into(),
            revision: 1,
            sources: vec![source("new", None, &["5h"]), retired],
        });
        state.focus(Some("old"));
        assert_eq!(state.rows.iter().filter(|row| row.label == "5h").count(), 2);
        assert!(state.rows.iter().all(|row| row.role == Role::Muted));
        assert!(state.rows.iter().any(|row| row.label == "Stale"));
    }

    #[test]
    fn selection_only_reports_do_not_freshen_account_data_or_drop_other_windows() {
        let mut first = source("one", Some("a"), &["5h"]);
        let mut second = source("two", Some("a"), &["7d"]);
        first.observed_at_ms = 9_000_000;
        second.observed_at_ms = 1;
        first.report.accounts[0].observed_at_ms = 1_000;
        second.report.accounts[0].observed_at_ms = 2_000;
        let mut state = State::default();
        state.update(UsageSnapshot {
            instance_id: "one".into(),
            revision: 1,
            sources: vec![first, second],
        });
        assert_eq!(
            state
                .rows
                .iter()
                .filter(|row| row.label.contains("Anthropic"))
                .count(),
            1
        );
        assert!(state.rows.iter().any(|row| row.label == "5h"));
        assert!(state.rows.iter().any(|row| row.label == "7d"));
        assert!(
            state
                .rows
                .iter()
                .filter(|row| row.label == "Observed")
                .all(|row| row.value == timestamp(1_000) || row.value == timestamp(2_000))
        );
        state.unavailable("Disconnected");
        assert!(!state.rows.iter().any(|row| row.fraction.is_some()));
    }

    #[test]
    fn native_debt_and_zero_capacity_remain_visible_without_a_fabricated_ratio() {
        let mut window = UsageWindow {
            id: "credits".into(),
            label: "Credits".into(),
            unit: UsageUnit::Credits {},
            used: None,
            remaining: Some(-5.0),
            limit: Some(0.0),
            resets_at_ms: None,
            duration_seconds: None,
        };
        assert_eq!(amount(&window), "-5/0 credits left");
        assert_eq!(used_fraction(&window), None);
        window.limit = Some(10.0);
        assert_eq!(amount(&window), "-5/10 credits left");
        assert_eq!(used_fraction(&window), Some(1.5));
    }
}
