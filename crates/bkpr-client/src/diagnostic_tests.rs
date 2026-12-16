fn assert_no_application_input(received: &updates::Capture) {
    while let Ok(operation) = received.try_recv() {
        assert!(
            !matches!(
                operation,
                Operation::Pane {
                    request: PaneRequest::Key { .. }
                        | PaneRequest::Input { .. }
                        | PaneRequest::Paste { .. }
                        | PaneRequest::PasteContents { .. },
                    ..
                }
            ),
            "diagnostics or blocked input leaked to the application"
        );
    }
}

#[test]
fn failed_view_typing_preserves_one_notice_and_its_original_expiry() {
    let (mut app, received) = fixture();
    attach_fixture(&mut app);
    app.fail_view(
        "focused-pane".into(),
        "The pane's display connection stopped.",
        &anyhow::anyhow!("fixture poll EOF"),
    );
    let incident = app.latest_diagnostic().unwrap();
    let deadline = app.toasts.lock().unwrap().next_deadline();
    for code in ["KeyA", "KeyB", "KeyC"] {
        let mut event = key(code);
        event.text = "x".into();
        app.key(event, &mut Vec::new(), size(), &[]).unwrap();
    }
    paint_test_toasts(&mut app, size());
    let toasts = app.toasts.lock().unwrap();
    assert_eq!(toasts.cards().count(), 1);
    assert_eq!(toasts.next_deadline(), deadline);
    assert!(toasts.cards().next().unwrap().action.is_some());
    assert_eq!(app.latest_diagnostic(), Some(incident));
    assert_no_application_input(&received);
}

#[test]
fn cached_input_failure_is_one_episode_but_distinct_receipts_are_not_coalesced() {
    let (mut app, received) = fixture();
    attach_fixture(&mut app);
    let view = app.views["focused-pane"].view.clone();
    let failure = updates::InputFailure {
        id: updates::InputFailure::new_id(),
        pane_id: "focused-pane".into(),
        view_id: Some(view.clone()),
        operation: "key",
        lane: updates::InputLane::Commands,
        stopped: true,
        unknown_outcome: true,
        capacity: false,
        not_dispatched: 0,
        error: "fixture receipt ended before a result".into(),
    };
    app.record_input_failure(failure.clone());
    let first = app.latest_diagnostic().unwrap();
    let deadline = app.toasts.lock().unwrap().next_deadline();
    for _ in 0..3 {
        let result = app.enqueue(
            "focused-pane",
            PaneRequest::Key {
                view_id: view.clone(),
                event: key("KeyA"),
            },
        );
        app.scope_input_result(result).unwrap();
    }
    paint_test_toasts(&mut app, size());
    assert_eq!(app.toasts.lock().unwrap().cards().count(), 1);
    assert_eq!(app.toasts.lock().unwrap().next_deadline(), deadline);
    assert_eq!(app.latest_diagnostic(), Some(first));
    assert_eq!(
        app.diagnostics.lock().unwrap().get(first).unwrap().outcome,
        diagnostics::Outcome::Unknown
    );
    let mut distinct = failure;
    distinct.id = updates::InputFailure::new_id();
    app.record_input_failure(distinct);
    assert_ne!(app.latest_diagnostic(), Some(first));
    paint_test_toasts(&mut app, size());
    assert_eq!(app.toasts.lock().unwrap().cards().count(), 2);
    assert_no_application_input(&received);
}

#[test]
fn details_preserve_pending_and_unknown_forms_and_consume_paste_and_keys() {
    for ambiguous in [false, true] {
        let (mut app, received) = fixture();
        attach_fixture(&mut app);
        let mut form = Form::new(
            FormKind::RenamePane,
            "original name".into(),
            Some("focused-pane".into()),
        );
        form.pending = (!ambiguous).then(|| "accepted-operation".into());
        form.ambiguous = ambiguous;
        form.selection = 4;
        let pending = form.pending.clone();
        app.state.form = Some(form);
        let focused = app.state.focused.clone();
        let id = app.report_failure(
            "Couldn't confirm this action.",
            &transport::mark_outcome_unknown(anyhow::anyhow!("fixture lost receipt")),
        );
        app.open_diagnostic(id).unwrap();
        assert!(app.supports_action(crate::keyguide::Action::Cancel));
        assert!(app.supports_action(crate::keyguide::Action::Navigate(
            crate::keyguide::Navigation::PageNext
        )));
        app.paste("must not reach the form or pane".into()).unwrap();
        let mut event = key("KeyA");
        event.text = "x".into();
        app.key(event, &mut Vec::new(), size(), &[]).unwrap();
        app.key(key("Escape"), &mut Vec::new(), size(), &[])
            .unwrap();
        assert!(app.diagnostic_view.is_none());
        let form = app.state.form.as_ref().unwrap();
        assert_eq!(form.fields.primary.value, "original name");
        assert_eq!(form.pending, pending);
        assert_eq!(form.ambiguous, ambiguous);
        assert_eq!(form.selection, 4);
        assert_eq!(app.state.focused, focused);
        assert_eq!(
            app.diagnostics.lock().unwrap().get(id).unwrap().outcome,
            diagnostics::Outcome::Unknown
        );
        assert_no_application_input(&received);
    }
}

#[test]
fn expired_focused_incident_does_not_hide_retained_diagnostics() {
    let (mut app, _received) = fixture();
    attach_fixture(&mut app);
    app.fail_view(
        "focused-pane".into(),
        "The pane stopped displaying.",
        &anyhow::anyhow!("fixture EOF"),
    );
    let old = app.latest_diagnostic().unwrap();
    let latest = {
        let mut store = app.diagnostics.lock().unwrap();
        for _ in 0..128 {
            store.record(
                "A separate operation failed.",
                "retained technical context",
                diagnostics::Outcome::NotApplicable,
            );
        }
        assert!(store.get(old).is_none());
        store.latest().unwrap()
    };
    assert_eq!(app.latest_diagnostic(), Some(latest));
    app.state.prefix = true;
    let mut event = key("Digit1");
    event.text = "!".into();
    event.modifiers = 1;
    app.key(event, &mut Vec::new(), size(), &[]).unwrap();
    assert_eq!(
        app.diagnostic_view.as_ref().map(|viewer| viewer.id),
        Some(latest)
    );
}

#[test]
fn diagnostics_without_incidents_consumes_the_prefix_without_dispatching_to_the_pane() {
    let (mut app, received) = fixture();
    attach_fixture(&mut app);
    physical_keys(&mut app, b"\x02!").unwrap();
    assert!(!app.state.prefix);
    assert!(app.diagnostic_view.is_none());
    assert_no_application_input(&received);
}

#[test]
fn failed_initial_attach_retires_its_loading_deadline() {
    let (mut app, _received) = fixture();
    let pane = "loading-pane";
    let rects = vec![(
        pane.to_owned(),
        Rect {
            x: 0,
            y: 0,
            width: size().cols,
            height: size().rows,
        },
    )];
    app.begin_pane_attach(pane, size());
    app.paint_pane_feedback(size(), &rects, &Theme::default());
    let key = format!("attach:{pane}");
    app.jobs
        .submit(key.clone(), || bail!("initial frame unavailable"))
        .unwrap();
    wait_background(&mut app, &key);
    app.paint_pane_feedback(size(), &rects, &Theme::default());
    assert_eq!(app.pane_feedback_timeout(1000, Instant::now()), 1000);
    assert!(app.view_failures.contains_key(pane));
    assert!(app.latest_diagnostic().is_some());
}

#[test]
fn visible_loading_is_not_hidden_by_keyboard_focus_loss() {
    let (mut app, _received) = fixture();
    let pane = "loading-pane";
    let rects = [(
        pane.to_owned(),
        Rect {
            x: 0,
            y: 0,
            width: size().cols,
            height: size().rows,
        },
    )];
    app.begin_pane_attach(pane, size());
    app.host_focused = false;
    app.paint_pane_feedback(size(), &rects, &Theme::default());
    assert!(app.pane_feedback_timeout(1000, Instant::now()) < 1000);
    app.backgrounded = true;
    app.paint_pane_feedback(size(), &rects, &Theme::default());
    assert_eq!(app.pane_feedback_timeout(1000, Instant::now()), 1000);
}

#[test]
fn first_inline_frame_clears_loading() {
    let (mut app, _received) = fixture();
    attach_fixture(&mut app);
    let pane = "focused-pane";
    let rects = [(
        pane.to_owned(),
        Rect {
            x: 0,
            y: 0,
            width: size().cols,
            height: size().rows,
        },
    )];
    app.begin_pane_attach(pane, size());
    app.paint_pane_feedback(size(), &rects, &Theme::default());
    assert!(app.pane_feedback_timeout(1000, Instant::now()) < 1000);
    // The view's frame arrived with its images inline: nothing is left to load.
    app.sync_pane_feedback(size(), &rects);
    assert!(!app.pane_feedback.contains_key(pane));
    assert_eq!(app.pane_feedback_timeout(1000, Instant::now()), 1000);
}

#[test]
fn usage_version_warnings_are_typed_live_once_only_and_keep_read_only_details() {
    use bkpr_protocol::usage::{UsageReport, UsageView, UsageSource, UsageVersionRequirement};
    use std::sync::Arc;
    let (mut app, received) = fixture();
    attach_fixture(&mut app);
    app.options.read_only = true;
    let focused = app.state.focused.clone();
    let snapshot = |launch: &str, harness, live, requirement| UsageView {
        instance_id: "usage-instance".into(),
        revision: 1,
        sources: [Arc::new(UsageSource {
            launch_id: launch.into(),
            pane_id: "focused-pane".into(),
            harness,
            observed_at_ms: 1000,
            live,
            report: UsageReport {
                sequence: 1,
                accounts: vec![],
                active: vec![],
                version_requirement: requirement,
            },
        })].into(),
        focus: vec![Vec::new()],
        ..UsageView::default()
    };
    let mut unrelated = snapshot("compatible", HarnessKind::Omp, true, None);
    Arc::make_mut(&mut Arc::make_mut(&mut unrelated.sources)[0])
        .report
        .accounts
        .push(bkpr_protocol::usage::AccountUsage {
            account: bkpr_protocol::usage::UsageAccount {
                provider_id: "provider".into(),
                provider_name: "Provider".into(),
                account_id: None,
                account_label: None,
                local_id: None,
            },
            observed_at_ms: 1000,
            observation: bkpr_protocol::usage::UsageObservation::Unavailable {
                reason: "Provider authentication failed; upgrade your network client".into(),
            },
        });
    app.accept_usage(unrelated);
    assert!(app.latest_diagnostic().is_none());
    let known = snapshot(
        "known",
        HarnessKind::Omp,
        true,
        Some(UsageVersionRequirement {
            actual_version: Some("0.1.0".into()),
            minimum_version: "9.0.0".into(),
        }),
    );
    app.accept_usage(known.clone());
    let incident = app.latest_diagnostic().unwrap();
    let deadline = app.toasts.lock().unwrap().next_deadline();
    for _ in 0..3 {
        app.accept_usage(known.clone());
    }
    assert_eq!(app.latest_diagnostic(), Some(incident));
    assert_eq!(app.toasts.lock().unwrap().next_deadline(), deadline);
    paint_test_toasts(&mut app, size());
    {
        let toasts = app.toasts.lock().unwrap();
        assert_eq!(toasts.cards().count(), 1);
        assert!(toasts.cards().next().unwrap().action.is_some());
        let store = app.diagnostics.lock().unwrap();
        let record = store.get(incident).unwrap();
        assert!(
            record.summary.contains("Omp")
                && record.summary.contains("0.1.0")
                && record.summary.contains("9.0.0")
        );
        assert_eq!(record.outcome, diagnostics::Outcome::NotApplicable);
        assert!(record.details.contains("known") && record.details.contains("focused-pane"));
    }
    let unknown = Some(UsageVersionRequirement {
        actual_version: None,
        minimum_version: "1.5.28".into(),
    });
    app.accept_usage(snapshot(
        "retired",
        HarnessKind::Agy,
        false,
        unknown.clone(),
    ));
    assert_eq!(app.latest_diagnostic(), Some(incident));
    app.accept_usage(snapshot("unknown", HarnessKind::Agy, true, unknown));
    let unknown_incident = app.latest_diagnostic().unwrap();
    assert_ne!(unknown_incident, incident);
    {
        let store = app.diagnostics.lock().unwrap();
        let record = store.get(unknown_incident).unwrap();
        assert!(
            record.summary.contains("Antigravity")
                && record.summary.contains("unknown")
                && record.summary.contains("1.5.28")
        );
    }
    app.open_diagnostic(unknown_incident).unwrap();
    app.close_diagnostic().unwrap();
    assert_eq!(app.state.focused, focused);
    assert!(app.options.read_only);
    assert!(app.view_failures.is_empty());
    assert_no_application_input(&received);
}
