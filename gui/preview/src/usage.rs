use crate::{UsageAccountRow, UsageWindowRow};
use bkpr_protocol::usage::{UsageObservation, UsageSnapshot, UsageUnit, UsageWindow};
use chrono::{DateTime, Utc};
use slint::{ModelRc, VecModel};
use std::collections::{HashMap, HashSet};

fn timestamp(ms: u64) -> String {
    i64::try_from(ms)
        .ok()
        .and_then(DateTime::<Utc>::from_timestamp_millis)
        .map_or_else(
            || format!("Unix {ms} ms"),
            |time| time.format("%Y-%m-%d %H:%M:%S UTC").to_string(),
        )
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
        UsageUnit::Currency { code } => format!("{value} {code}"),
        UsageUnit::Other { label } => format!("{value} {label}"),
    }
}

fn window_row(window: &UsageWindow) -> UsageWindowRow {
    let mut amounts = Vec::with_capacity(3);
    for (name, value) in [
        ("used", window.used),
        ("remaining", window.remaining),
        ("limit", window.limit),
    ] {
        if let Some(value) = value {
            amounts.push(format!("{} {name}", amount(value, &window.unit)));
        }
    }
    UsageWindowRow {
        id: window.id.as_str().into(),
        label: if window.label.is_empty() {
            window.id.as_str()
        } else {
            window.label.as_str()
        }
        .into(),
        amounts: if amounts.is_empty() {
            "Usage unknown".into()
        } else {
            amounts.join(" · ").into()
        },
        reset: window.resets_at_ms.map_or_else(
            || "Reset unknown".into(),
            |ms| format!("Resets {}", timestamp(ms)).into(),
        ),
        duration: window
            .duration_seconds
            .map_or_else(Default::default, |seconds| {
                format!("Window: {seconds} seconds").into()
            }),
    }
}

/// Project all source-qualified accounts and windows without merging observations or inferring amounts.
/// Account labels are exposed only for multiple distinct accounts of the same provider.
pub fn usage_accounts(snapshot: &UsageSnapshot) -> ModelRc<UsageAccountRow> {
    let mut identities: HashMap<&str, HashSet<(&str, bool)>> = HashMap::new();
    for source in &snapshot.sources {
        for entry in &source.report.accounts {
            let account = &entry.account;
            identities
                .entry(&account.provider_id)
                .or_default()
                .insert(match &account.account_id {
                    Some(id) => (id, true),
                    None => (&source.launch_id, false),
                });
        }
    }
    let mut rows = Vec::new();
    for source in &snapshot.sources {
        for entry in &source.report.accounts {
            let account = &entry.account;
            let multiple = identities[account.provider_id.as_str()].len() > 1;
            let account_key = match &account.account_id {
                Some(id) => format!("account:{id}"),
                None => format!("source:{}", source.launch_id),
            };
            let label = if !multiple {
                String::new()
            } else {
                account
                    .account_label
                    .as_deref()
                    .filter(|label| !label.is_empty())
                    .or(account.account_id.as_deref())
                    .map_or_else(
                        || format!("Unknown account · {}", source.launch_id),
                        str::to_owned,
                    )
            };
            let origin = if source.live {
                "Live source"
            } else {
                "Stale · source ended"
            };
            let observed = timestamp(entry.observed_at_ms);
            let (status, windows) = match &entry.observation {
                UsageObservation::Available {
                    source_at_ms,
                    windows,
                } => {
                    let native = source_at_ms.map_or_else(String::new, |ms| {
                        format!(" · Provider timestamp {}", timestamp(ms))
                    });
                    let empty = if windows.is_empty() {
                        " · No windows reported"
                    } else {
                        ""
                    };
                    (
                        format!("{origin} · Observed {observed}{native}{empty}"),
                        windows.iter().map(window_row).collect(),
                    )
                }
                UsageObservation::Unavailable { reason } => (
                    format!("Unavailable: {reason} · {origin} · Observed {observed}"),
                    Vec::new(),
                ),
            };
            rows.push(UsageAccountRow {
                provider_id: account.provider_id.as_str().into(),
                account_key: account_key.into(),
                provider: if account.provider_name.is_empty() {
                    &account.provider_id
                } else {
                    &account.provider_name
                }
                .as_str()
                .into(),
                account: label.into(),
                source: format!(
                    "{} · Pane {} · Launch {}",
                    source.harness.display_name(),
                    source.pane_id,
                    source.launch_id
                )
                .into(),
                status: status.into(),
                windows: ModelRc::new(VecModel::from(windows)),
            });
        }
    }
    ModelRc::new(VecModel::from(rows))
}

pub(super) fn fixture_accounts() -> ModelRc<UsageAccountRow> {
    use bkpr_protocol::{
        HarnessKind,
        usage::{AccountUsage, UsageAccount, UsageReport, UsageSource},
    };
    let observed = 1_796_896_800_000;
    let account = |provider: &str, name: &str, id: &str, label: &str, observation| AccountUsage {
        account: UsageAccount {
            provider_id: provider.into(),
            provider_name: name.into(),
            account_id: Some(id.into()),
            account_label: Some(label.into()),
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
    };
    usage_accounts(&UsageSnapshot {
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
                    accounts: vec![account(
                        "openai",
                        "OpenAI",
                        "private-single",
                        "hidden@example.test",
                        UsageObservation::Available {
                            source_at_ms: None,
                            windows: vec![
                                window(
                                    "five-hour",
                                    "Five-hour allowance",
                                    UsageUnit::Fraction {},
                                    Some(0.42),
                                    Some(0.58),
                                    None,
                                    Some(observed + 7_200_000),
                                ),
                                window(
                                    "weekly",
                                    "Weekly allowance",
                                    UsageUnit::Fraction {},
                                    Some(0.18),
                                    None,
                                    None,
                                    Some(observed + 432_000_000),
                                ),
                                window(
                                    "review",
                                    "Code review",
                                    UsageUnit::Requests {},
                                    None,
                                    Some(12.0),
                                    Some(20.0),
                                    None,
                                ),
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
                    accounts: vec![
                        account(
                            "anthropic",
                            "Anthropic",
                            "personal",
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
                                        Some(observed + 86_400_000),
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
                        ),
                        account(
                            "anthropic",
                            "Anthropic",
                            "work",
                            "Work",
                            UsageObservation::Unavailable {
                                reason: "Native harness has not reported limits".into(),
                            },
                        ),
                    ],
                },
            },
        ],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bkpr_protocol::{
        HarnessKind,
        usage::{AccountUsage, UsageAccount, UsageReport, UsageSource},
    };
    use slint::Model;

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
                accounts: vec![AccountUsage {
                    account: UsageAccount {
                        provider_id: "provider".into(),
                        provider_name: "Provider".into(),
                        account_id: account.map(str::to_owned),
                        account_label: Some(label.into()),
                    },
                    observed_at_ms: 0,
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
            resets_at_ms: Some(0),
            duration_seconds: None,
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
        let account = usage_accounts(&snapshot).row_data(0).unwrap();
        assert!(account.account.is_empty());
        assert!(account.status.contains("Observed 1970-01-01 00:00:00 UTC"));
        assert!(!account.status.contains("00:10:00"));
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
        assert_eq!(rows[0].reset, "Resets 1970-01-01 00:00:00 UTC");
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
        assert!(
            usage_accounts(&snapshot)
                .iter()
                .all(|row| row.account.is_empty())
        );
        snapshot.sources.push(source("three", None, "", vec![]));
        snapshot.sources.push(source("four", None, "", vec![]));
        let rows: Vec<_> = usage_accounts(&snapshot).iter().collect();
        assert_eq!(rows[0].account, "private");
        assert_eq!(rows[2].account, "Unknown account · three");
        assert_eq!(rows[3].account, "Unknown account · four");
        assert_ne!(rows[2].account_key, rows[3].account_key);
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
        let account = usage_accounts(&snapshot).row_data(0).unwrap();
        assert_eq!(
            account.windows.row_data(0).unwrap().amounts,
            "2 credits used · -2 credits remaining · 0 credits limit"
        );
    }

    #[test]
    fn unavailable_stale_and_unknown_values_never_become_zero() {
        let mut source = source(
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
        source.live = false;
        let mut snapshot = UsageSnapshot {
            instance_id: "instance".into(),
            revision: 1,
            sources: vec![source],
        };
        let row = usage_accounts(&snapshot).row_data(0).unwrap();
        assert!(row.status.contains("Stale · source ended"));
        assert_eq!(row.windows.row_data(0).unwrap().amounts, "Usage unknown");
        assert_eq!(row.windows.row_data(0).unwrap().reset, "Reset unknown");
        snapshot.sources[0].report.accounts[0].observation = UsageObservation::Unavailable {
            reason: "not reported".into(),
        };
        let row = usage_accounts(&snapshot).row_data(0).unwrap();
        assert!(row.status.starts_with("Unavailable: not reported"));
        assert_eq!(row.windows.row_count(), 0);
    }
}
