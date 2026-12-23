use super::*;

fn window(id: &str, used: Option<f64>, when: Option<u64>) -> UsageWindow {
    UsageWindow {
        id: id.into(),
        label: id.into(),
        unit: UsageUnit::Fraction {},
        used,
        remaining: None,
        limit: None,
        duration_seconds: None,
        resets_at_ms: None,
        next_expiry_at_ms: None,
        notes: Vec::new(),
        limited: None,
        observed_at_ms: when,
    }
}

fn source(
    launch: &str,
    harness: HarnessKind,
    provider: &str,
    (account_id, local_id): (Option<&str>, Option<&str>),
    windows: Vec<UsageWindow>,
) -> UsageSource {
    UsageSource {
        launch_id: launch.into(),
        pane_id: format!("pane-{launch}"),
        harness,
        observed_at_ms: 1_000,
        live: true,
        report: UsageReport {
            sequence: 1,
            accounts: vec![AccountUsage {
                account: UsageAccount {
                    provider_id: provider.into(),
                    provider_name: provider.into(),
                    account_id: account_id.map(str::to_owned),
                    local_id: local_id.map(str::to_owned),
                    account_label: None,
                },
                observed_at_ms: 100,
                observation: UsageObservation::Available {
                    source_at_ms: None,
                    windows,
                },
            }],
            active: Vec::new(),
            version_requirement: None,
        },
    }
}

fn view(sources: impl IntoIterator<Item = UsageSource>) -> UsageView {
    let mut sources: Vec<_> = sources.into_iter().map(Arc::new).collect();
    sources.sort_unstable_by(|a, b| a.launch_id.cmp(&b.launch_id));
    let summaries = summarize(&sources);
    let view = project("one".into(), 1, sources.into(), &summaries);
    view.validate().unwrap();
    view
}

#[test]
fn verified_account_windows_keep_independent_freshness_and_original_sources() {
    for invalid in [Some(0), Some(1_001), None] {
        let first = source(
            "a",
            HarnessKind::Codex,
            "openai",
            (Some("account"), None),
            vec![
                window("day", Some(0.7), Some(300)),
                window("hour", Some(0.2), Some(100)),
            ],
        );
        let second = source(
            "b",
            HarnessKind::Codex,
            "openai",
            (Some("account"), None),
            vec![
                window("day", Some(0.1), invalid),
                window("hour", Some(0.4), Some(400)),
            ],
        );
        let no_quantity = source(
            "c",
            HarnessKind::Codex,
            "openai",
            (Some("account"), None),
            vec![window("hour", None, Some(999))],
        );
        let projection = view([second, no_quantity, first]);
        let provider = &projection.providers[0];
        let summary = &provider.summary[0];
        assert_eq!(summary.kind, UsageGroupKind::Account);
        assert_eq!(summary.reports.len(), 3);
        let winners: Vec<_> = summary
            .windows
            .iter()
            .map(|&reference| {
                let (source, _, window) = projection.window(reference);
                (window.id.as_str(), source.launch_id.as_str(), window.used)
            })
            .collect();
        assert_eq!(winners, [("day", "a", Some(0.7)), ("hour", "b", Some(0.4))]);
        assert_eq!(provider.details.len(), 3);
        assert_eq!(projection.sources[1].report.accounts[0].observed_at_ms, 100);
        assert_eq!(
            windows(&projection.sources[1].report.accounts[0])[0].observed_at_ms,
            invalid
        );
    }
}

#[test]
fn future_sample_keeps_its_display_clock_but_cannot_win_a_fixed_revision() {
    let report = |launch, amount, stamp| {
        source(
            launch,
            HarnessKind::Codex,
            "openai",
            (Some("account"), None),
            vec![window("hour", Some(amount), Some(stamp))],
        )
    };
    let projection = view([report("a", 0.2, 900), report("b", 0.8, 1_200)]);
    let provider = &projection.providers[0];
    assert_eq!(
        projection.window(provider.summary[0].windows[0]).2.used,
        Some(0.2)
    );
    let future = provider
        .details
        .iter()
        .find(|detail| projection.report(detail.reports[0]).0.launch_id == "b")
        .unwrap();
    assert!(time::RelativeTime::observation_age(future.oldest_at_ms, 1_100).is_unknown());
    assert!(!time::RelativeTime::observation_age(future.oldest_at_ms, 1_300).is_unknown());
    assert_eq!(
        projection.window(provider.summary[0].windows[0]).2.used,
        Some(0.2)
    );
}

#[test]
fn equivalent_display_preserves_exact_deadlines_and_distinct_account_anchors() {
    let make = |launch, reset, amount, stamp| {
        let mut first = window("hour", Some(amount), Some(stamp));
        first.resets_at_ms = Some(reset);
        let second = window("week", Some(amount), Some(stamp));
        source(
            launch,
            HarnessKind::Claude,
            "anthropic",
            (None, None),
            if launch == "b" {
                vec![second, first]
            } else {
                vec![first, second]
            },
        )
    };
    let projection = view([
        make("a", 12_001, 0.1, 200),
        make("b", 12_002, 0.1, 300),
        make("c", 12_002, 0.3, 400),
    ]);
    let provider = &projection.providers[0];
    assert_eq!(provider.summary.len(), 2);
    let folded = &provider.summary[0];
    assert_eq!(folded.kind, UsageGroupKind::Unverified);
    assert_eq!(folded.agents, 2);
    assert_eq!(folded.accounts.len(), 2);
    assert_eq!(
        projection.window(folded.windows[0]).2.resets_at_ms,
        Some(12_002)
    );
    assert_eq!(provider.details.len(), 3);
    assert_eq!(
        windows(projection.report(provider.details[0].reports[0]).1)[0].resets_at_ms,
        Some(12_001)
    );
    assert_eq!(projection.focus, [vec![0], vec![1], vec![2]]);
}

#[test]
fn provider_only_focus_does_not_guess_one_of_multiple_verified_accounts() {
    let make = |launch, account_id, local_id| {
        source(
            launch,
            HarnessKind::Omp,
            "provider",
            (account_id, local_id),
            vec![window("hour", Some(0.1), Some(200))],
        )
    };
    let mut first = make("a", Some("a"), None);
    first.report.active = vec![UsageSelection {
        provider_id: "provider".into(),
        account_id: None,
        local_id: None,
    }];
    assert_eq!(view([first.clone()]).focus[0], [0]);
    let second = make("b", Some("b"), None);
    assert!(view([first.clone(), second.clone()]).focus[0].is_empty());
    first.report.active[0].account_id = Some("a".into());
    assert_eq!(view([first, second]).focus, [vec![0], vec![1]]);

    let mut first = make("a", None, Some("7"));
    first.report.active = vec![UsageSelection {
        provider_id: "provider".into(),
        account_id: None,
        local_id: Some("7".into()),
    }];
    let second = make("b", None, Some("7"));
    assert_eq!(view([first, second]).focus, [vec![0], vec![1]]);
}

#[test]
fn measured_open_code_members_and_unattributed_non_go_omp_credentials_do_not_fold() {
    for (harness, provider, id) in [
        (HarnessKind::Opencode, "opencode", Some("workspace")),
        (HarnessKind::Opencode, "opencode-go", Some("workspace")),
        (HarnessKind::Omp, "opencode", Some("7")),
        (HarnessKind::Omp, "anthropic", Some("7")),
        (HarnessKind::Omp, "anthropic", None),
    ] {
        let make = |launch| {
            source(
                launch,
                harness,
                provider,
                (None, id),
                vec![window("hour", Some(0.1), Some(200))],
            )
        };
        let projection = view([make("a"), make("b")]);
        let section = &projection.providers[0];
        assert_eq!(section.summary.len(), 2, "{harness:?}/{provider}");
        assert_eq!(section.details.len(), 2, "{harness:?}/{provider}");
        assert_eq!(projection.focus, [vec![0], vec![1]]);
    }
}

#[test]
fn unattributed_omp_opencode_go_reports_fold_to_one_assumed_account() {
    let make = |launch, local_id, used, sample| {
        source(
            launch,
            HarnessKind::Omp,
            "opencode-go",
            (None, Some(local_id)),
            vec![
                window("rolling-5h", Some(used), Some(sample)),
                window("weekly", Some(used), Some(sample)),
            ],
        )
    };
    let projection = view([
        make("launch-1", "snapshot:1", 0.12, 100),
        make("launch-2", "snapshot:1", 0.13, 200),
        make("launch-3", "snapshot:1", 0.11, 300),
        make("launch-4", "17", 0.14, 400),
        make("launch-5", "snapshot:1", 0.10, 250),
    ]);
    let section = &projection.providers[0];
    assert_eq!(section.summary.len(), 1);
    assert_eq!(section.summary[0].kind, UsageGroupKind::Unverified);
    assert_eq!(section.summary[0].agents, 5);
    assert_eq!(section.summary[0].accounts, [0]);
    assert_eq!(section.summary[0].reports.len(), 5);
    assert_eq!(
        projection.report(section.summary[0].selected).0.launch_id,
        "launch-4"
    );
    let selected: Vec<_> = section.summary[0]
        .windows
        .iter()
        .map(|&reference| {
            let (source, _, window) = projection.window(reference);
            (source.launch_id.as_str(), window.used)
        })
        .collect();
    assert_eq!(
        selected,
        [("launch-4", Some(0.14)), ("launch-4", Some(0.14))]
    );
    assert_eq!(projection.focus, vec![vec![0]; 5]);
    let mut details: Vec<_> = section
        .details
        .iter()
        .map(|detail| {
            assert_eq!(detail.accounts, [0]);
            assert_eq!(detail.reports.len(), 1);
            assert_eq!(detail.agents, 1);
            let (origin, usage) = projection.report(detail.reports[0]);
            let used = match &usage.observation {
                UsageObservation::Available { windows, .. } => windows[0].used,
                UsageObservation::Unavailable { .. } => None,
            };
            (
                origin.launch_id.as_str(),
                usage.account.local_id.as_deref(),
                used,
            )
        })
        .collect();
    details.sort_unstable_by_key(|detail| detail.0);
    assert_eq!(
        details,
        [
            ("launch-1", Some("snapshot:1"), Some(0.12)),
            ("launch-2", Some("snapshot:1"), Some(0.13)),
            ("launch-3", Some("snapshot:1"), Some(0.11)),
            ("launch-4", Some("17"), Some(0.14)),
            ("launch-5", Some("snapshot:1"), Some(0.10)),
        ]
    );

    let verified = source(
        "launch-6",
        HarnessKind::Omp,
        "opencode-go",
        (Some("account-A"), Some("17")),
        vec![window("weekly", Some(0.5), Some(500))],
    );
    let other_verified = source(
        "launch-7",
        HarnessKind::Omp,
        "opencode-go",
        (Some("account-B"), Some("18")),
        vec![window("weekly", Some(0.7), Some(500))],
    );
    let mixed = view([
        make("launch-1", "snapshot:1", 0.12, 100),
        make("launch-2", "snapshot:1", 0.13, 200),
        verified,
        other_verified,
    ]);
    assert_eq!(mixed.providers[0].summary.len(), 3);
    assert_eq!(
        mixed.providers[0]
            .summary
            .iter()
            .filter(|summary| summary.kind == UsageGroupKind::Account)
            .count(),
        2
    );
    assert_eq!(
        mixed.providers[0]
            .summary
            .iter()
            .filter(|summary| summary.kind == UsageGroupKind::Unverified)
            .count(),
        1
    );
}

#[test]
fn omp_opencode_go_assumed_account_focus_maps_provider_and_local_selection() {
    let mut provider_only = source(
        "a",
        HarnessKind::Omp,
        "opencode-go",
        (None, Some("snapshot:1")),
        vec![window("weekly", Some(0.1), Some(200))],
    );
    provider_only.report.active = vec![UsageSelection {
        provider_id: "opencode-go".into(),
        account_id: None,
        local_id: None,
    }];
    let mut local = source(
        "b",
        HarnessKind::Omp,
        "opencode-go",
        (None, Some("snapshot:1")),
        vec![window("weekly", Some(0.2), Some(300))],
    );
    local.report.active = vec![UsageSelection {
        provider_id: "opencode-go".into(),
        account_id: None,
        local_id: Some("snapshot:1".into()),
    }];
    let projection = view([provider_only, local]);
    assert_eq!(projection.providers[0].summary.len(), 1);
    assert_eq!(projection.focus, [vec![0], vec![0]]);

    let mut multiple_reported = source(
        "c",
        HarnessKind::Omp,
        "opencode-go",
        (None, Some("snapshot:1")),
        vec![window("weekly", Some(0.1), Some(200))],
    );
    let mut second = multiple_reported.report.accounts[0].clone();
    second.account.local_id = Some("snapshot:2".into());
    multiple_reported.report.accounts.push(second);
    multiple_reported.report.active = vec![UsageSelection {
        provider_id: "opencode-go".into(),
        account_id: None,
        local_id: None,
    }];
    assert_eq!(view([multiple_reported]).focus, [vec![0]]);

    let mut lost_selection = source(
        "d",
        HarnessKind::Omp,
        "opencode-go",
        (Some("account-A"), Some("17")),
        vec![window("weekly", Some(0.4), Some(200))],
    );
    lost_selection.report.active = vec![UsageSelection {
        provider_id: "opencode-go".into(),
        account_id: None,
        local_id: Some("17".into()),
    }];
    let other = source(
        "e",
        HarnessKind::Omp,
        "opencode-go",
        (None, Some("snapshot:1")),
        vec![window("weekly", Some(0.5), Some(200))],
    );
    assert_eq!(view([lost_selection, other]).focus, [vec![], vec![0]]);
}

#[test]
fn omp_opencode_go_same_source_tie_breaks_report_and_windows_consistently() {
    let mut report = source(
        "a",
        HarnessKind::Omp,
        "opencode-go",
        (None, Some("snapshot:1")),
        vec![window("weekly", Some(0.2), Some(200))],
    );
    let mut another = report.report.accounts[0].clone();
    another.account.local_id = Some("snapshot:2".into());
    if let UsageObservation::Available { windows, .. } = &mut another.observation {
        windows[0].used = Some(0.3);
    }
    report.report.accounts.push(another);
    let projection = view([report]);
    let section = &projection.providers[0];
    assert_eq!(section.summary.len(), 1);
    assert_eq!(
        projection
            .report(section.summary[0].selected)
            .1
            .account
            .local_id
            .as_deref(),
        Some("snapshot:2")
    );
    let (_, _, window) = projection.window(section.summary[0].windows[0]);
    assert_eq!(window.used, Some(0.3));
}

#[test]
fn omp_opencode_go_fallback_keeps_newest_sample_without_stale_resurrection() {
    let service = super::super::Service::default();
    let make = |launch, local_id, used, sample, receipt| {
        let mut report = source(
            launch,
            HarnessKind::Omp,
            "opencode-go",
            (None, Some(local_id)),
            vec![window("weekly", Some(used), Some(sample))],
        );
        report.observed_at_ms = receipt;
        report
    };
    let publish = |report: UsageSource| {
        service
            .publish(super::super::Service::prepare(report).unwrap())
            .unwrap();
    };
    let summary = |projection: &UsageView| {
        let section = &projection.providers[0];
        assert_eq!(section.summary.len(), 1);
        let selected = section.summary[0].selected;
        let (origin, _, window) = projection.window(section.summary[0].windows[0]);
        assert_eq!(projection.report(selected).0.launch_id, origin.launch_id);
        (origin.launch_id.clone(), window.used)
    };
    publish(make("a", "snapshot:1", 0.2, 200, 1000));
    publish(make("b", "snapshot:1", 0.13, 400, 1000));
    let before = service.snapshot(None, 0, &|| true).unwrap();
    assert_eq!(summary(&before), ("b".into(), Some(0.13)));

    let mut stale = make("a", "snapshot:1", 0.99, 100, 2000);
    stale.report.sequence = 2;
    publish(stale);
    let after_stale = service.snapshot(None, 0, &|| true).unwrap();
    assert!(after_stale.revision > before.revision);
    assert_eq!(summary(&after_stale), ("b".into(), Some(0.13)));

    let mut newest = make("b", "snapshot:1", 0.05, 500, 3000);
    newest.report.sequence = 2;
    publish(newest);
    let after_newest = service.snapshot(None, 0, &|| true).unwrap();
    assert!(after_newest.revision > after_stale.revision);
    assert_eq!(summary(&after_newest), ("b".into(), Some(0.05)));

    service.retire("b");
    let after_b = service.snapshot(None, 0, &|| true).unwrap();
    assert_eq!(after_b.sources.len(), 1);
    assert!(after_b.sources.iter().all(|source| source.launch_id == "a"));
    assert_eq!(summary(&after_b), ("a".into(), Some(0.99)));
    service.retire("a");
    let empty = service.snapshot(None, 0, &|| true).unwrap();
    assert!(empty.sources.is_empty() && empty.providers.is_empty());
}

#[test]
fn claude_profile_keeps_a_measured_live_report_over_errors_and_withdraws_replaced_sources() {
    let service = super::super::Service::default();
    let make = |launch, profile, when, amount| {
        source(
            launch,
            HarnessKind::Claude,
            "anthropic",
            (None, Some(profile)),
            vec![window("hour", Some(amount), Some(when))],
        )
    };
    let older = make("a", "claude-profile:one", 200, 0.2);
    let mut unavailable = make("b", "claude-profile:one", 250, 0.3);
    unavailable.report.accounts[0].observation = UsageObservation::Unavailable {
        reason: "Retry later".into(),
    };
    unavailable.report.accounts[0].observed_at_ms = 900;
    let latest = make("c", "claude-profile:one", 300, 0.7);
    let other = make("d", "claude-profile:other", 200, 0.2);
    for source in [older, unavailable, latest, other] {
        service
            .publish(super::super::Service::prepare(source).unwrap())
            .unwrap();
    }
    let before = service.snapshot(None, 0, &|| true).unwrap();
    let section = &before.providers[0];
    assert_eq!(section.summary.len(), 2);
    assert_eq!(section.summary[0].kind, UsageGroupKind::LocalProfile);
    assert_eq!(
        before.window(section.summary[0].windows[0]).2.used,
        Some(0.7)
    );
    assert_eq!(section.summary[0].reports.len(), 3);
    assert_eq!(section.details.len(), 4);
    service.retire("c");
    let after = service.snapshot(None, 0, &|| true).unwrap();
    assert!(after.revision > before.revision);
    assert_eq!(
        after
            .window(after.providers[0].summary[0].windows[0])
            .2
            .used,
        Some(0.2)
    );
    assert_eq!(after.providers[0].details.len(), 3);
    assert!(after.sources.iter().all(|source| source.launch_id != "c"));
    for launch in ["a", "b", "d"] {
        service.retire(launch);
    }
    let empty = service.snapshot(None, 0, &|| true).unwrap();
    assert!(empty.sources.is_empty() && empty.providers.is_empty());
}
