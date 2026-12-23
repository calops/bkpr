use super::*;
use bkpr_protocol::usage::{UsageAccount, UsageReport, UsageSelection, UsageUnit};

const T0: u64 = 1_800_000_000_000;
const MINUTE: u64 = 60_000;
const HOUR: u64 = 60 * MINUTE;
const RESET: u64 = T0 + 5 * HOUR;

fn window(id: &str, used: f64, resets_at_ms: Option<u64>, duration: Option<u64>) -> UsageWindow {
    UsageWindow {
        id: id.into(),
        label: id.into(),
        unit: UsageUnit::Fraction {},
        used: Some(used),
        remaining: None,
        limit: None,
        resets_at_ms,
        duration_seconds: duration,
        notes: Vec::new(),
        limited: None,
        next_expiry_at_ms: None,
        observed_at_ms: None,
    }
}

fn provider(harness: HarnessKind) -> &'static str {
    match harness {
        HarnessKind::Claude => "anthropic",
        _ => "openai-codex",
    }
}

fn observe(tracker: &mut Tracker, source: &UsageSource) -> Vec<Notice> {
    tracker.observe(source, Some("workspace"));
    std::mem::take(&mut tracker.pending)
}

fn report(
    harness: HarnessKind,
    account_id: Option<&str>,
    local_id: Option<&str>,
    at_ms: u64,
    windows: Vec<UsageWindow>,
) -> UsageSource {
    UsageSource {
        launch_id: "launch".into(),
        pane_id: "pane".into(),
        harness,
        observed_at_ms: at_ms + 10,
        live: true,
        report: UsageReport {
            sequence: 1,
            accounts: vec![AccountUsage {
                account: UsageAccount {
                    provider_id: provider(harness).into(),
                    provider_name: "Provider".into(),
                    account_id: account_id.map(Into::into),
                    local_id: local_id.map(Into::into),
                    account_label: Some("secret@example.invalid".into()),
                },
                observed_at_ms: at_ms,
                observation: UsageObservation::Available {
                    source_at_ms: Some(at_ms),
                    windows,
                },
            }],
            active: vec![UsageSelection {
                provider_id: provider(harness).into(),
                account_id: account_id.map(Into::into),
                local_id: local_id.map(Into::into),
            }],
            version_requirement: None,
        },
    }
}

fn omp_id(org: Option<&str>, model: Option<&str>) -> String {
    let id = "openai-codex:primary";
    serde_json::json!([
        id,
        "openai-codex",
        org,
        null,
        model,
        null,
        null,
        null,
        "5h",
        null
    ])
    .to_string()
}

/// Feeds one Codex account with a five-hour window.
struct Feed(Tracker);

impl Feed {
    fn at(&mut self, at_ms: u64, used: f64, reset: Option<u64>) -> Vec<(String, Audience)> {
        self.windows(
            at_ms,
            vec![window("codex:primary", used, reset, Some(18_000))],
        )
    }

    fn windows(&mut self, at_ms: u64, windows: Vec<UsageWindow>) -> Vec<(String, Audience)> {
        let source = report(HarnessKind::Codex, Some("account"), None, at_ms, windows);
        summary(observe(&mut self.0, &source))
    }
}

fn feed() -> Feed {
    Feed(Tracker::default())
}

fn summary(notices: Vec<Notice>) -> Vec<(String, Audience)> {
    notices
        .into_iter()
        .map(|notice| {
            let title = notice.event.text.lines().next().unwrap().to_owned();
            assert!(!notice.event.id.contains("account"), "{}", notice.event.id);
            assert_eq!(notice.workspaces, BTreeSet::from(["workspace".to_owned()]));
            (title, notice.audience)
        })
        .collect()
}

fn reached(level: u32, audience: Audience) -> Vec<(String, Audience)> {
    vec![(format!("**Usage reached {level}%:** Provider"), audience)]
}

fn reset(audience: Audience) -> Vec<(String, Audience)> {
    vec![("**Usage reset:** Provider".into(), audience)]
}

#[test]
fn each_level_is_reported_once_per_period() {
    let mut feed = feed();
    let mut at = T0;
    let mut next = |used| {
        at += MINUTE;
        feed.at(at, used, Some(RESET))
    };
    assert_eq!(next(0.49), []);
    assert_eq!(next(0.5), reached(50, Audience::Coordinator));
    assert_eq!(next(0.74), []);
    // A provider can revise an amount down and up again.
    assert_eq!(next(0.49), []);
    assert_eq!(next(0.51), []);
    assert_eq!(next(0.75), reached(75, Audience::Coordinator));
    assert_eq!(next(0.95), reached(95, Audience::Agents));
    assert_eq!(next(1.0), reached(100, Audience::Agents));
    assert_eq!(next(1.2), []);
}

#[test]
fn the_first_sample_is_a_baseline_and_only_newer_ones_count() {
    let mut feed = feed();
    assert_eq!(feed.at(T0, 0.8, Some(RESET)), []);
    // Same or older measurements, as after a reconnect.
    assert_eq!(feed.at(T0, 0.96, Some(RESET)), []);
    assert_eq!(feed.at(T0 - MINUTE, 0.96, Some(RESET)), []);
    // Unknown and future measurement times.
    let mut unknown = window("codex:primary", 0.96, Some(RESET), Some(18_000));
    unknown.observed_at_ms = Some(0);
    assert_eq!(feed.windows(T0 + MINUTE, vec![unknown.clone()]), []);
    unknown.observed_at_ms = Some(T0 + HOUR);
    assert_eq!(feed.windows(T0 + MINUTE, vec![unknown]), []);
    assert_eq!(
        feed.at(T0 + MINUTE, 0.96, Some(RESET)),
        reached(95, Audience::Agents)
    );
}

#[test]
fn one_sample_makes_one_event_for_all_levels_and_windows() {
    let mut feed = feed();
    let windows = |five, seven| {
        vec![
            window("codex:primary", five, Some(RESET), Some(18_000)),
            window("codex:secondary", seven, Some(RESET + HOUR), Some(604_800)),
        ]
    };
    assert_eq!(feed.windows(T0, windows(0.1, 0.4)), []);
    let source = report(
        HarnessKind::Codex,
        Some("account"),
        None,
        T0 + MINUTE,
        windows(0.97, 0.6),
    );
    let notices = observe(&mut feed.0, &source);
    let [notice] = notices.as_slice() else {
        panic!("{notices:?}");
    };
    assert_eq!(notice.audience, Audience::Agents);
    assert_eq!(notice.event.kind, EVENT_USAGE_THRESHOLD);
    assert_eq!(
        notice.event.text,
        "**Usage reached 95%:** Provider\n\
         \n- codex:primary: 97% used, resets 2027-01-15 13:00 UTC\
         \n- codex:secondary: 60% used, resets 2027-01-15 14:00 UTC"
    );
}

#[test]
fn a_confirmed_reset_starts_a_new_period() {
    let mut feed = feed();
    feed.at(T0, 0.4, Some(RESET));
    assert_eq!(
        feed.at(T0 + MINUTE, 0.6, Some(RESET)),
        reached(50, Audience::Coordinator)
    );
    // The reset time itself moves by seconds between samples.
    assert_eq!(feed.at(T0 + 2 * MINUTE, 0.6, Some(RESET + 3_000)), []);
    let next = RESET + 5 * HOUR;
    assert_eq!(
        feed.at(RESET + 10_000, 0.02, Some(next)),
        reset(Audience::Coordinator)
    );
    assert_eq!(
        feed.at(RESET + MINUTE, 0.55, Some(next)),
        reached(50, Audience::Coordinator)
    );
    // Early, for example with a banked reset.
    assert_eq!(
        feed.at(RESET + HOUR, 0.0, Some(RESET + 6 * HOUR)),
        reset(Audience::Coordinator)
    );
    // Nothing was used in that one.
    assert_eq!(feed.at(RESET + 7 * HOUR, 0.0, Some(RESET + 12 * HOUR)), []);
    // Any use makes the next one worth reporting.
    assert_eq!(feed.at(RESET + 8 * HOUR, 0.1, Some(RESET + 12 * HOUR)), []);
    assert_eq!(
        feed.at(RESET + 12 * HOUR, 0.0, Some(RESET + 17 * HOUR)),
        reset(Audience::Coordinator)
    );
}

#[test]
fn a_correction_is_not_a_reset() {
    let mut feed = feed();
    feed.at(T0, 0.9, Some(RESET));
    // Lower, before the deadline, even if the deadline is revised.
    assert_eq!(feed.at(T0 + MINUTE, 0.3, Some(RESET)), []);
    assert_eq!(feed.at(T0 + 2 * MINUTE, 0.3, Some(RESET + 10 * MINUTE)), []);
    // Lower after it, with the expired deadline or none.
    let after = RESET + HOUR;
    assert_eq!(feed.at(after, 0.8, Some(RESET + 10 * MINUTE)), []);
    assert_eq!(feed.at(after + MINUTE, 0.0, None), []);
    assert_eq!(
        feed.at(after + 2 * MINUTE, 0.0, Some(after + 5 * HOUR)),
        reset(Audience::Coordinator)
    );
}

#[test]
fn a_period_without_a_known_end_is_replaced_silently() {
    let mut feed = feed();
    feed.at(T0, 0.9, None);
    assert_eq!(feed.at(T0 + HOUR, 0.1, Some(T0 + 6 * HOUR)), []);
    assert_eq!(
        feed.at(T0 + 2 * HOUR, 0.8, Some(T0 + 6 * HOUR)),
        reached(75, Audience::Coordinator)
    );
}

#[test]
fn a_scheduled_reset_is_only_due_until_a_sample_confirms_it() {
    let mut feed = feed();
    feed.at(T0, 0.0, Some(RESET));
    assert_eq!(feed.0.next_due_ms(), None);
    feed.at(T0 + MINUTE, 1.0, Some(RESET));
    assert_eq!(feed.0.next_due_ms(), Some(RESET + RESET_GRACE_MS));
    assert!(feed.0.due(RESET + RESET_GRACE_MS - 1).is_empty());
    let due = feed.0.due(RESET + RESET_GRACE_MS);
    assert_eq!(due[0].event.kind, EVENT_USAGE_RESET_DUE);
    assert_eq!(
        due[0].event.text,
        "**Usage reset due:** Provider\n\
         \n- codex:primary: reset was due at 2027-01-15 13:00 UTC, no new reading yet"
    );
    assert_eq!(due[0].audience, Audience::Coordinator);
    assert!(feed.0.due(RESET + HOUR).is_empty());
    assert_eq!(feed.0.next_due_ms(), None);
    // The Coordinator heard about this one already.
    assert_eq!(
        feed.at(RESET + HOUR, 0.0, Some(RESET + 5 * HOUR)),
        reset(Audience::Nobody)
    );
}

#[test]
fn a_new_period_can_reach_a_level_in_its_first_sample() {
    let mut feed = feed();
    feed.at(T0, 0.96, Some(RESET));
    let source = report(
        HarnessKind::Codex,
        Some("account"),
        None,
        RESET + HOUR,
        vec![window(
            "codex:primary",
            0.97,
            Some(RESET + 5 * HOUR),
            Some(18_000),
        )],
    );
    let notices = observe(&mut feed.0, &source);
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].audience, Audience::Agents);
    assert!(notices[0].event.text.contains("reset, now 97% used"));
}

#[test]
fn harnesses_on_one_account_share_its_windows() {
    let mut feed = feed();
    feed.at(T0, 0.9, Some(RESET));
    assert_eq!(
        feed.at(T0 + MINUTE, 0.95, Some(RESET)),
        reached(95, Audience::Agents)
    );
    let omp = report(
        HarnessKind::Omp,
        Some("account"),
        Some("7"),
        T0 + 2 * MINUTE,
        vec![window(&omp_id(None, None), 0.96, Some(RESET), Some(18_000))],
    );
    assert_eq!(summary(observe(&mut feed.0, &omp)), []);
}

#[test]
fn a_narrower_window_concerns_only_the_coordinator() {
    let mut feed = feed();
    assert_eq!(
        feed.windows(
            T0,
            vec![window("spark:primary", 0.1, Some(RESET), Some(18_000))]
        ),
        []
    );
    assert_eq!(
        feed.windows(
            T0 + MINUTE,
            vec![window("spark:primary", 1.0, Some(RESET), Some(18_000))]
        ),
        reached(100, Audience::Coordinator)
    );
}

#[test]
fn a_peak_survives_a_later_report_that_arrives_before_the_worker() {
    let mut tracker = Tracker::default();
    let mut send = |at, used| {
        let windows = vec![window("codex:primary", used, Some(RESET), Some(18_000))];
        let source = report(HarnessKind::Codex, Some("account"), None, at, windows);
        tracker.observe(&source, Some("workspace"));
    };
    send(T0, 0.4);
    send(T0 + MINUTE, 0.96);
    send(T0 + 2 * MINUTE, 0.6);
    assert_eq!(
        summary(tracker.take(T0 + 3 * MINUTE)),
        reached(95, Audience::Agents)
    );
    assert!(tracker.take(T0 + 3 * MINUTE).is_empty());
}

#[test]
fn a_full_queue_keeps_the_baseline() {
    let mut feed = feed();
    feed.at(T0, 0.4, Some(RESET));
    let source = |at| {
        let windows = vec![window("codex:primary", 0.6, Some(RESET), Some(18_000))];
        report(HarnessKind::Codex, Some("account"), None, at, windows)
    };
    feed.0.observe(&source(T0 + MINUTE), Some("workspace"));
    let notice = feed.0.pending.pop().unwrap();
    let mut feed = self::feed();
    feed.at(T0, 0.4, Some(RESET));
    feed.0.pending = std::iter::repeat_with(|| Notice {
        quota: notice.quota.clone(),
        audience: notice.audience,
        event: notice.event.clone(),
        workspaces: notice.workspaces.clone(),
    })
    .take(MAX_PENDING)
    .collect();
    feed.0.observe(&source(T0 + MINUTE), Some("workspace"));
    assert_eq!(feed.0.take(T0).len(), MAX_PENDING);
    feed.0.observe(&source(T0 + 2 * MINUTE), Some("workspace"));
    assert_eq!(summary(feed.0.take(T0)), reached(50, Audience::Coordinator));
}

#[test]
fn a_window_keeps_its_identity_whatever_else_is_reported() {
    let mut feed = feed();
    let main = |used| window("codex:primary", used, Some(RESET), Some(18_000));
    let spark = window("spark:primary", 0.1, Some(RESET), Some(18_000));
    feed.windows(T0, vec![main(0.4)]);
    assert_eq!(
        feed.windows(T0 + MINUTE, vec![main(0.6), spark]),
        reached(50, Audience::Coordinator)
    );
    assert_eq!(feed.windows(T0 + 2 * MINUTE, vec![main(0.6)]), []);
}

#[test]
fn only_a_native_account_id_is_tracked() {
    for (harness, account, local, tracked) in [
        (HarnessKind::Codex, Some("account"), None, true),
        (HarnessKind::Omp, Some("account"), Some("7"), true),
        (HarnessKind::Claude, None, Some("claude-profile:abc"), false),
        (HarnessKind::Omp, None, Some("7"), false),
        (HarnessKind::Codex, None, None, false),
    ] {
        let mut tracker = Tracker::default();
        let mut send = |at, used| {
            let windows = vec![window("any", used, Some(RESET), None)];
            observe(&mut tracker, &report(harness, account, local, at, windows))
        };
        assert!(send(T0, 0.1).is_empty());
        let notices = send(T0 + MINUTE, 0.96);
        assert_eq!(notices.len(), usize::from(tracked), "{harness:?} {local:?}");
        for notice in notices {
            assert!(!notice.event.text.contains("secret"));
            // An unrecognized window is no evidence about which agents it limits.
            assert_eq!(notice.audience, Audience::Coordinator);
        }
    }
}

#[test]
fn omp_scopes_decide_which_agents_a_window_concerns() {
    let source = |ids: &[String], at, used| {
        let windows = ids
            .iter()
            .map(|id| window(id, used, Some(RESET), Some(18_000)))
            .collect();
        report(HarnessKind::Omp, Some("account"), Some("7"), at, windows)
    };
    let (mine, theirs) = (omp_id(Some("mine"), None), omp_id(Some("theirs"), None));
    for (ids, audience) in [
        (vec![omp_id(None, None)], Audience::Agents),
        (vec![mine.clone()], Audience::Agents),
        (vec![omp_id(None, Some("model"))], Audience::Coordinator),
        (vec![mine.clone(), theirs.clone()], Audience::Coordinator),
    ] {
        let mut tracker = Tracker::default();
        observe(&mut tracker, &source(&ids, T0, 0.1));
        let notices = observe(&mut tracker, &source(&ids, T0 + MINUTE, 0.96));
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].audience, audience, "{ids:?}");
        let selected = |id: &String| {
            notices[0]
                .quota
                .selected_by(&source(std::slice::from_ref(id), T0, 0.1))
        };
        assert_eq!(selected(&mine), ids == [mine.clone()]);
        assert!(!selected(&theirs));
        let mut inactive = source(&ids, T0, 0.1);
        inactive.report.active.clear();
        assert!(!notices[0].quota.selected_by(&inactive));
    }
}
