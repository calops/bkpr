use super::*;
use bkpr_protocol::usage::{UsageAccount, UsageReport};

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
                    provider_id: "anthropic".into(),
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
                provider_id: "anthropic".into(),
                account_id: account_id.map(Into::into),
                local_id: local_id.map(Into::into),
            }],
            version_requirement: None,
        },
    }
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
        summary(self.0.observe(&source, Some("workspace")))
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
    let notices = feed.0.observe(&source, Some("workspace"));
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
        feed.at(RESET + HOUR, 0.0, Some(next + HOUR)),
        reset(Audience::Coordinator)
    );
    // A period that stayed under every level ends quietly.
    assert_eq!(feed.at(next + 2 * HOUR, 0.0, Some(next + 6 * HOUR)), []);
}

#[test]
fn a_stale_reset_time_is_confirmed_once() {
    let mut feed = feed();
    feed.at(T0, 0.9, Some(RESET));
    assert_eq!(
        feed.at(RESET + 1_000, 0.3, Some(RESET)),
        reset(Audience::Coordinator)
    );
    assert_eq!(feed.at(RESET + 2_000, 0.2, Some(RESET)), []);
    assert_eq!(feed.0.due(RESET + HOUR).len(), 0);
}

#[test]
fn a_scheduled_reset_is_only_due_until_a_sample_confirms_it() {
    let mut feed = feed();
    feed.at(T0, 0.4, Some(RESET));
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
    let notices = feed.0.observe(&source, Some("workspace"));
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
        vec![window(
            "[\"openai-codex:primary\"]",
            0.96,
            Some(RESET),
            Some(18_000),
        )],
    );
    assert_eq!(summary(feed.0.observe(&omp, Some("workspace"))), []);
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
fn only_identities_that_hold_across_launches_are_tracked() {
    for (harness, account, local, tracked) in [
        (HarnessKind::Claude, None, Some("claude-profile:abc"), true),
        (HarnessKind::Omp, Some("account"), Some("7"), true),
        (HarnessKind::Omp, None, Some("7"), false),
        (HarnessKind::Codex, None, None, false),
    ] {
        let id = "five_hour";
        let mut tracker = Tracker::default();
        let mut observe = |at, used| {
            let windows = vec![window(id, used, Some(RESET), None)];
            tracker.observe(
                &report(harness, account, local, at, windows),
                Some("workspace"),
            )
        };
        assert!(observe(T0, 0.1).is_empty());
        let notices = observe(T0 + MINUTE, 0.96);
        assert_eq!(notices.len(), usize::from(tracked), "{harness:?} {local:?}");
        let mut other = report(harness, Some("other"), local, T0, Vec::new());
        for notice in notices {
            assert!(!notice.event.text.contains("secret"));
            let source = report(harness, account, local, T0, Vec::new());
            assert!(notice.quota.selected_by(&source));
            assert!(!notice.quota.selected_by(&other));
            other.report.active.clear();
            assert!(!notice.quota.selected_by(&other));
        }
    }
}
