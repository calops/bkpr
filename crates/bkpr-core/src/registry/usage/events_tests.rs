use super::*;
use crate::registry::usage::Service;
use bkpr_protocol::usage::{UsageAccount, UsageReport, UsageSelection};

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

/// Whom a change concerns, without the windows and advisories.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Who {
    Coordinator,
    Agents,
    Due,
    Reset,
}

fn who(notice: &Notice) -> Who {
    match notice.audience {
        Audience::Coordinator => Who::Coordinator,
        Audience::Agents(_) => Who::Agents,
        Audience::Due(_) => Who::Due,
        Audience::Reset(_) => Who::Reset,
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
    fn at(&mut self, at_ms: u64, used: f64, reset: Option<u64>) -> Vec<(String, Who)> {
        self.windows(
            at_ms,
            vec![window("codex:primary", used, reset, Some(18_000))],
        )
    }

    fn windows(&mut self, at_ms: u64, windows: Vec<UsageWindow>) -> Vec<(String, Who)> {
        let source = report(HarnessKind::Codex, Some("account"), None, at_ms, windows);
        summary(observe(&mut self.0, &source))
    }
}

fn feed() -> Feed {
    Feed(Tracker::default())
}

fn summary(notices: Vec<Notice>) -> Vec<(String, Who)> {
    notices
        .into_iter()
        .map(|notice| {
            let title = notice.event.text.lines().next().unwrap().to_owned();
            assert!(!notice.event.id.contains("account"), "{}", notice.event.id);
            assert_eq!(notice.workspaces, BTreeSet::from(["workspace".to_owned()]));
            let who = who(&notice);
            (title, who)
        })
        .collect()
}

fn reached(level: u32, who: Who) -> Vec<(String, Who)> {
    vec![(format!("**Usage reached {level}%:** Provider"), who)]
}

fn reset() -> Vec<(String, Who)> {
    vec![("**Usage reset:** Provider".into(), Who::Reset)]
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
    assert_eq!(next(0.5), reached(50, Who::Coordinator));
    assert_eq!(next(0.74), []);
    // A provider can revise an amount down and up again.
    assert_eq!(next(0.49), []);
    assert_eq!(next(0.51), []);
    assert_eq!(next(0.75), reached(75, Who::Coordinator));
    assert_eq!(next(0.95), reached(95, Who::Agents));
    assert_eq!(next(1.0), reached(100, Who::Agents));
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
        reached(95, Who::Agents)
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
    assert_eq!(who(notice), Who::Agents);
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
        reached(50, Who::Coordinator)
    );
    // The reset time itself moves by seconds between samples.
    assert_eq!(feed.at(T0 + 2 * MINUTE, 0.6, Some(RESET + 3_000)), []);
    let next = RESET + 5 * HOUR;
    assert_eq!(feed.at(RESET + 10_000, 0.02, Some(next)), reset());
    assert_eq!(
        feed.at(RESET + MINUTE, 0.55, Some(next)),
        reached(50, Who::Coordinator)
    );
    // Early, for example with a banked reset.
    assert_eq!(feed.at(RESET + HOUR, 0.0, Some(RESET + 6 * HOUR)), reset());
    // Nothing was used in that one.
    assert_eq!(feed.at(RESET + 7 * HOUR, 0.0, Some(RESET + 12 * HOUR)), []);
    // Any use makes the next one worth reporting.
    assert_eq!(feed.at(RESET + 8 * HOUR, 0.1, Some(RESET + 12 * HOUR)), []);
    assert_eq!(
        feed.at(RESET + 12 * HOUR, 0.0, Some(RESET + 17 * HOUR)),
        reset()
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
        reset()
    );
}

#[test]
fn a_period_without_a_known_end_is_replaced_silently() {
    let mut feed = feed();
    feed.at(T0, 0.9, None);
    assert_eq!(feed.at(T0 + HOUR, 0.1, Some(T0 + 6 * HOUR)), []);
    assert_eq!(
        feed.at(T0 + 2 * HOUR, 0.8, Some(T0 + 6 * HOUR)),
        reached(75, Who::Coordinator)
    );
}

#[test]
fn a_scheduled_reset_is_only_due_until_a_sample_confirms_it() {
    let mut feed = feed();
    feed.at(T0, 0.0, Some(RESET));
    assert_eq!(feed.0.next_due_ms(), None);
    feed.at(T0 + MINUTE, 1.0, Some(RESET));
    assert_eq!(feed.0.next_due_ms(), Some(RESET + RESET_GRACE_MS));
    assert!(feed.0.take(RESET + RESET_GRACE_MS - 1).is_empty());
    let due = feed.0.take(RESET + RESET_GRACE_MS);
    assert_eq!(due[0].event.kind, EVENT_USAGE_RESET_DUE);
    assert_eq!(
        due[0].event.text,
        "**Usage reset due:** Provider\n\
         \n- codex:primary: reset was due at 2027-01-15 13:00 UTC, no reading confirms it yet"
    );
    assert_eq!(who(&due[0]), Who::Due);
    assert!(feed.0.take(RESET + HOUR).is_empty());
    assert_eq!(feed.0.next_due_ms(), None);
    // The Coordinator heard about this one already.
    assert_eq!(feed.at(RESET + HOUR, 0.0, Some(RESET + 5 * HOUR)), reset());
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
    assert_eq!(who(&notices[0]), Who::Agents);
    assert!(notices[0].event.text.contains("reset, now 97% used"));
}

#[test]
fn harnesses_on_one_account_share_its_windows() {
    let mut feed = feed();
    feed.at(T0, 0.9, Some(RESET));
    assert_eq!(
        feed.at(T0 + MINUTE, 0.95, Some(RESET)),
        reached(95, Who::Agents)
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
        reached(100, Who::Coordinator)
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
        reached(95, Who::Agents)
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
    feed.0.pending = vec![notice; MAX_PENDING];
    feed.0.observe(&source(T0 + MINUTE), Some("workspace"));
    assert_eq!(feed.0.take(T0).len(), MAX_PENDING);
    feed.0.release(Vec::new());
    feed.0.observe(&source(T0 + 2 * MINUTE), Some("workspace"));
    assert_eq!(summary(feed.0.take(T0)), reached(50, Who::Coordinator));
}

#[test]
fn a_window_keeps_its_identity_whatever_else_is_reported() {
    let mut feed = feed();
    let main = |used| window("codex:primary", used, Some(RESET), Some(18_000));
    let spark = window("spark:primary", 0.1, Some(RESET), Some(18_000));
    feed.windows(T0, vec![main(0.4)]);
    assert_eq!(
        feed.windows(T0 + MINUTE, vec![main(0.6), spark]),
        reached(50, Who::Coordinator)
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
            assert_eq!(who(&notice), Who::Coordinator);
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
    let plain = omp_id(None, None);
    for (reported, agent, limits) in [
        (vec![plain.clone()], vec![plain.clone()], true),
        (vec![mine.clone()], vec![mine.clone()], true),
        (vec![mine.clone()], vec![theirs.clone()], false),
        // It could be working under either.
        (
            vec![mine.clone()],
            vec![mine.clone(), theirs.clone()],
            false,
        ),
    ] {
        let mut tracker = Tracker::default();
        observe(&mut tracker, &source(&reported, T0, 0.1));
        let notices = observe(&mut tracker, &source(&reported, T0 + MINUTE, 0.96));
        let Audience::Agents(windows) = &notices[0].audience else {
            panic!("{notices:?}");
        };
        let mut agent = source(&agent, T0, 0.1);
        assert_eq!(
            notices[0].quota.limits(&agent, windows),
            limits,
            "{agent:?}"
        );
        agent.report.active.clear();
        assert!(!notices[0].quota.limits(&agent, windows));
        assert!(!notices[0].quota.used_by(&agent, windows));
    }
    // A window for one model is never known to limit an agent.
    let ids = [omp_id(None, Some("model"))];
    let mut tracker = Tracker::default();
    observe(&mut tracker, &source(&ids, T0, 0.1));
    let notices = observe(&mut tracker, &source(&ids, T0 + MINUTE, 0.96));
    assert_eq!(who(&notices[0]), Who::Coordinator);
}

/// Nothing is fabricated from two organizations' amounts, and one that appears later
/// doesn't restart the other.
#[test]
fn organizations_on_one_account_are_compared_separately() {
    let mut tracker = Tracker::default();
    let mut send = |at, windows: &[(&str, f64)]| {
        let windows = windows
            .iter()
            .map(|(org, used)| window(&omp_id(Some(org), None), *used, Some(RESET), Some(18_000)))
            .collect();
        let source = report(HarnessKind::Omp, Some("account"), Some("7"), at, windows);
        summary(observe(&mut tracker, &source))
    };
    assert_eq!(send(T0, &[("a", 0.4)]), []);
    assert_eq!(send(T0 + MINUTE, &[("a", 0.41), ("b", 0.96)]), []);
    assert_eq!(
        send(T0 + 2 * MINUTE, &[("a", 0.6), ("b", 0.96)]),
        reached(50, Who::Coordinator)
    );
}

#[test]
fn metadata_that_arrives_later_keeps_the_baseline() {
    let mut feed = feed();
    let sample = |used, reset, duration| vec![window("codex:primary", used, reset, duration)];
    assert_eq!(feed.windows(T0, sample(0.4, None, None)), []);
    assert_eq!(
        feed.windows(T0 + MINUTE, sample(0.96, Some(RESET), Some(18_000))),
        reached(95, Who::Agents)
    );
    // Sparse again.
    assert_eq!(feed.windows(T0 + 2 * MINUTE, sample(0.97, None, None)), []);
    // Another length is another window.
    assert_eq!(
        feed.windows(T0 + 3 * MINUTE, sample(1.0, Some(RESET), Some(604_800))),
        []
    );
}

#[test]
fn a_date_alone_does_not_rearm_a_level() {
    let mut feed = feed();
    feed.at(T0, 0.94, None);
    assert_eq!(feed.at(T0 + MINUTE, 0.96, None), reached(95, Who::Agents));
    assert_eq!(feed.at(T0 + 2 * MINUTE, 0.94, Some(RESET)), []);
    assert_eq!(feed.at(T0 + 3 * MINUTE, 0.96, Some(RESET)), []);
}

#[test]
fn a_corrected_deadline_is_not_a_reset() {
    let mut feed = feed();
    feed.at(T0, 0.9, Some(RESET));
    feed.at(RESET - MINUTE, 0.96, Some(RESET));
    // Just past the old deadline, still in the old period.
    assert_eq!(feed.at(RESET + 1_000, 0.95, Some(RESET + 3_000)), []);
    // By more than the usual variation, but with no room for another period.
    assert_eq!(feed.at(RESET + 5_000, 0.95, Some(RESET + 10 * MINUTE)), []);
    assert_eq!(
        feed.0.next_due_ms(),
        Some(RESET + 10 * MINUTE + RESET_GRACE_MS)
    );
}

/// Codex and Omp can send a new deadline while the amount keeps its measurement time.
#[test]
fn a_deadline_without_a_new_amount_only_moves_the_timer() {
    let mut feed = feed();
    let mut send = |received, reset: u64| {
        let windows = vec![window("codex:primary", 0.9, Some(reset), Some(18_000))];
        let mut source = report(
            HarnessKind::Codex,
            Some("account"),
            None,
            T0 + MINUTE,
            windows,
        );
        source.observed_at_ms = received;
        summary(observe(&mut feed.0, &source));
        feed.0.next_due_ms()
    };
    assert_eq!(send(T0 + 2 * MINUTE, RESET), Some(RESET + RESET_GRACE_MS));
    let revised = RESET - HOUR;
    assert_eq!(
        send(T0 + 3 * MINUTE, revised),
        Some(revised + RESET_GRACE_MS)
    );
    // The next period's deadline, before the end of this one: nothing is due anymore.
    let next = T0 + 2 * HOUR + 5 * HOUR;
    assert_eq!(send(T0 + 2 * HOUR + MINUTE, next), None);
    assert_eq!(send(T0 + 2 * HOUR + 2 * MINUTE, next), None);
    // Its first amount still shows the reset.
    assert_eq!(feed.at(T0 + 3 * HOUR, 0.1, Some(next)), reset());
}

#[test]
fn a_due_reset_stays_due_while_only_the_deadline_moved_on() {
    let mut feed = feed();
    feed.at(T0, 0.9, Some(RESET));
    let next = RESET + 5 * HOUR;
    let windows = vec![window("codex:primary", 0.9, Some(next), Some(18_000))];
    let mut source = report(HarnessKind::Codex, Some("account"), None, T0, windows);
    source.observed_at_ms = RESET + 1_000;
    observe(&mut feed.0, &source);
    let due = feed.0.take(RESET + RESET_GRACE_MS);
    assert_eq!(who(&due[0]), Who::Due);
    assert_eq!(feed.at(RESET + HOUR, 0.1, Some(next)), reset());
}

#[test]
fn an_advisory_is_current_until_confirmed_or_rescheduled() {
    let next = RESET + 5 * HOUR;
    for (used, deadline, current) in [
        // Neither a confirmation nor another schedule.
        (0.9, None, true),
        (0.8, Some(RESET), true),
        (0.9, Some(RESET + 3_000), true),
        (0.9, Some(RESET + 30 * MINUTE), false),
        (0.1, Some(next), false),
    ] {
        let mut feed = feed();
        feed.at(T0, 0.9, Some(RESET));
        let due = feed.0.take(RESET + RESET_GRACE_MS);
        let [
            Notice {
                audience: Audience::Due(advisory),
                ..
            },
        ] = due[..]
        else {
            panic!("{due:?}");
        };
        assert!(feed.0.is_current(advisory, "workspace"));
        feed.at(RESET + 2 * MINUTE, used, deadline);
        assert_eq!(
            feed.0.is_current(advisory, "workspace"),
            current,
            "{used} {deadline:?}"
        );
    }
}

#[test]
fn a_reset_is_known_only_where_its_advisory_woke_the_coordinator() {
    let mut feed = feed();
    feed.at(T0, 0.9, Some(RESET));
    let due = feed.0.take(RESET + RESET_GRACE_MS);
    let Audience::Due(advisory) = due[0].audience else {
        panic!("{due:?}");
    };
    feed.0.advised(advisory, "told");
    let windows = vec![window("codex:primary", 0.0, Some(RESET + 5 * HOUR), None)];
    let source = report(
        HarnessKind::Codex,
        Some("account"),
        None,
        RESET + HOUR,
        windows,
    );
    let notices = observe(&mut feed.0, &source);
    let Audience::Reset(advisories) = &notices[0].audience else {
        panic!("{notices:?}");
    };
    assert!(feed.0.was_advised(advisories, "told"));
    assert!(!feed.0.was_advised(advisories, "workspace"));
}

/// Comparison follows admission, and an amount never goes back in time.
#[test]
fn samples_from_several_launches_are_compared_in_admission_order() {
    let send = |tracker: &mut Tracker, launch: &str, at, used| {
        let windows = vec![window("codex:primary", used, Some(RESET), Some(18_000))];
        let mut source = report(HarnessKind::Codex, Some("account"), None, at, windows);
        source.launch_id = launch.into();
        source.observed_at_ms = T0 + HOUR;
        tracker.observe(&source, Some("workspace"));
    };
    let mut tracker = Tracker::default();
    send(&mut tracker, "z", T0, 0.4);
    send(&mut tracker, "a", T0 + MINUTE, 0.96);
    // Then the same launch has nothing to report.
    let mut lost = report(HarnessKind::Codex, Some("account"), None, T0, Vec::new());
    lost.report.accounts[0].observation = UsageObservation::Unavailable {
        reason: "fixture".into(),
    };
    tracker.observe(&lost, Some("workspace"));
    assert_eq!(summary(tracker.take(T0)), reached(95, Who::Agents));

    // A delayed older amount neither moves the baseline nor reports the past.
    let mut tracker = Tracker::default();
    send(&mut tracker, "a", T0 + MINUTE, 0.96);
    send(&mut tracker, "z", T0, 0.4);
    send(&mut tracker, "a", T0 + 2 * MINUTE, 0.97);
    assert!(tracker.take(T0).is_empty());
}

#[test]
fn events_are_bounded() {
    let mut tracker = Tracker::default();
    let long = "é".repeat(128);
    let mut send = |at, used| {
        let windows = (0..64)
            .map(|index| {
                let mut window = window(&format!("{index}"), used, Some(RESET), None);
                window.label = "*".repeat(256);
                window
            })
            .collect();
        let mut source = report(HarnessKind::Omp, Some(&long), None, at, windows);
        let account = &mut source.report.accounts[0].account;
        account.provider_id.clone_from(&long);
        account.provider_name = "*".repeat(256);
        source.report.validate().unwrap();
        observe(&mut tracker, &source)
    };
    send(T0, 0.1);
    let notices = send(T0 + MINUTE, 0.96);
    let event = &notices[0].event;
    assert!(event.id.len() <= bkpr_protocol::channels::MAX_ID_BYTES);
    assert!(event.text.len() <= bkpr_protocol::channels::MAX_POST_BYTES);
    assert!(event.text.ends_with("- and 56 more"));
}

/// The period ends at 15:00. A minute later the deadline moves to 21:00, so the next one
/// would only start at 16:00.
#[test]
fn a_period_that_has_not_started_yet_is_not_a_reset() {
    for used in [0.96, 0.5] {
        let mut feed = feed();
        feed.at(T0, 0.9, Some(RESET));
        assert_eq!(
            feed.at(RESET - MINUTE, 0.96, Some(RESET)),
            reached(95, Who::Agents)
        );
        assert_eq!(feed.at(RESET + MINUTE, used, Some(RESET + 6 * HOUR)), []);
        assert_eq!(
            feed.at(RESET + 2 * MINUTE, 0.96, Some(RESET + 6 * HOUR)),
            []
        );
    }
    // Started, with as much used as before.
    let mut feed = feed();
    feed.at(T0, 0.96, Some(RESET));
    assert_eq!(
        feed.at(RESET + MINUTE, 0.96, Some(RESET + 5 * HOUR)),
        reached(95, Who::Agents)
    );
}

/// The deadline above can't belong to the amount, so it doesn't replace the known end.
#[test]
fn an_impossible_deadline_does_not_hide_the_real_reset() {
    let mut feed = feed();
    feed.at(T0, 0.4, Some(RESET));
    assert_eq!(feed.at(RESET + MINUTE, 0.4, Some(RESET + 6 * HOUR)), []);
    assert_eq!(
        feed.at(RESET + 3 * MINUTE, 0.0, Some(RESET + 5 * HOUR)),
        reset()
    );

    // Before the known end it also stops the timer, until a possible one comes.
    let mut feed = self::feed();
    feed.at(T0, 0.4, Some(RESET));
    let late = Some(T0 + 6 * HOUR);
    assert_eq!(feed.at(T0 + MINUTE, 0.4, late), []);
    assert_eq!(feed.0.next_due_ms(), None);
    assert_eq!(feed.at(T0 + 2 * MINUTE, 0.4, Some(RESET)), []);
    assert_eq!(feed.0.next_due_ms(), Some(RESET + RESET_GRACE_MS));
    // Once it was reported, the same end doesn't come back.
    assert_eq!(feed.0.take(RESET + RESET_GRACE_MS).len(), 1);
    assert_eq!(feed.at(RESET + 2 * MINUTE, 0.4, Some(RESET + 6 * HOUR)), []);
    assert_eq!(feed.at(RESET + 3 * MINUTE, 0.4, Some(RESET)), []);
    assert_eq!(feed.0.next_due_ms(), None);

    // A first reading isn't tied to one either, nor is one whose length comes later.
    let mut feed = self::feed();
    feed.at(T0, 0.4, late);
    assert_eq!(feed.0.next_due_ms(), None);
    let mut feed = self::feed();
    let without = vec![window("codex:primary", 0.4, late, None)];
    feed.windows(T0, without);
    assert!(feed.0.next_due_ms().is_some());
    assert_eq!(feed.at(T0 + MINUTE, 0.4, None), []);
    assert_eq!(feed.0.next_due_ms(), None);
}

#[test]
fn held_notices_keep_their_places_while_readings_arrive() {
    let mut tracker = Tracker::default();
    let mut clock = T0;
    // Each period reaches 50% once, so every accepted pair of readings is a notice.
    let mut arrive = |tracker: &mut Tracker| {
        for used in [0.1, 0.6] {
            clock += 5 * HOUR;
            let windows = vec![window(
                "codex:primary",
                used,
                Some(clock + 5 * HOUR),
                Some(18_000),
            )];
            let source = report(HarnessKind::Codex, Some("account"), None, clock, windows);
            tracker.observe(&source, Some("workspace"));
        }
    };
    for _ in 0..MAX_PENDING {
        arrive(&mut tracker);
    }
    assert_eq!(tracker.pending.len(), MAX_PENDING);
    for _ in 0..3 {
        let taken = tracker.take(0);
        assert_eq!(taken.len(), MAX_PENDING);
        for _ in 0..4 {
            arrive(&mut tracker);
        }
        assert!(tracker.pending.is_empty());
        tracker.release(taken);
        assert_eq!(tracker.pending.len(), MAX_PENDING);
    }
    // A due reset waits for a place too, without asking for a wakeup.
    assert_eq!(tracker.next_due_ms(), None);
    let mut taken = tracker.take(u64::MAX);
    assert_eq!(taken.len(), MAX_PENDING);
    assert!(taken.iter().all(|notice| who(notice) != Who::Due));
    taken.pop();
    tracker.release(taken);
    assert!(tracker.next_due_ms().is_some());
    let taken = tracker.take(u64::MAX);
    assert_eq!(taken.len(), MAX_PENDING);
    assert_eq!(who(taken.last().unwrap()), Who::Due);
}

#[test]
fn a_length_that_comes_without_a_new_amount_corrects_the_schedule() {
    let sampled = T0 + MINUTE;
    let impossible = sampled + 6 * HOUR;
    let send = |feed: &mut Feed, received, reset, duration| {
        let windows = vec![window("codex:primary", 0.96, reset, duration)];
        let mut source = report(HarnessKind::Codex, Some("account"), None, sampled, windows);
        source.observed_at_ms = received;
        summary(observe(&mut feed.0, &source))
    };
    // The length alone, the same end again, and a possible one.
    for (reset, due) in [
        (None, None),
        (Some(impossible), None),
        (Some(RESET), Some(RESET + RESET_GRACE_MS)),
    ] {
        let mut feed = feed();
        send(&mut feed, sampled, Some(impossible), None);
        assert_eq!(feed.0.next_due_ms(), Some(impossible + RESET_GRACE_MS));
        assert_eq!(send(&mut feed, sampled + 1, reset, Some(18_000)), []);
        assert_eq!(feed.0.next_due_ms(), due);
        // The amount wasn't renewed, and its levels were already reached.
        assert_eq!(feed.at(sampled + MINUTE, 0.97, Some(RESET)), []);
    }

    // An advisory that was already taken is outdated too.
    let mut feed = feed();
    send(&mut feed, sampled, Some(impossible), None);
    let due = feed.0.take(impossible + RESET_GRACE_MS);
    let Audience::Due(advisory) = due[0].audience else {
        panic!("{due:?}");
    };
    assert!(feed.0.is_current(advisory, "workspace"));
    let received = impossible + 2 * MINUTE;
    assert_eq!(
        send(&mut feed, received, Some(impossible), Some(18_000)),
        []
    );
    assert!(!feed.0.is_current(advisory, "workspace"));
    assert_eq!(feed.0.next_due_ms(), None);
}

/// Reports without a verified account, grouped by the real Summary.
#[derive(Default)]
struct Summary {
    service: Service,
    tracker: Tracker,
    sequence: u64,
}

/// Identity of a report: provider, account and local ID.
type Login<'a> = (&'a str, Option<&'a str>, Option<&'a str>);

const PROFILE: Login<'static> = ("anthropic", None, Some("claude-profile:default"));
const CODEX: Login<'static> = ("openai-codex", None, None);
const GO: Login<'static> = ("opencode-go", None, Some("snapshot:1"));

impl Summary {
    fn send(
        &mut self,
        (harness, launch): (HarnessKind, &str),
        (provider, account_id, local_id): Login<'_>,
        at_ms: u64,
        used: f64,
        reset: Option<u64>,
    ) -> Vec<Notice> {
        let windows = vec![window("five_hour", used, reset, Some(18_000))];
        self.send_windows(
            (harness, launch),
            (provider, account_id, local_id),
            at_ms,
            windows,
        )
    }

    fn send_windows(
        &mut self,
        (harness, launch): (HarnessKind, &str),
        (provider, account_id, local_id): Login<'_>,
        at_ms: u64,
        windows: Vec<UsageWindow>,
    ) -> Vec<Notice> {
        let mut source = report(harness, account_id, local_id, at_ms, windows);
        self.sequence += 1;
        source.launch_id = launch.into();
        source.pane_id = format!("pane-{launch}");
        source.report.sequence = self.sequence;
        source.report.accounts[0].account.provider_id = provider.into();
        source.report.accounts[0].account.account_label = None;
        source.report.active.clear();
        self.publish(source)
    }

    /// Accept a report without comparing it yet.
    fn accept(&mut self, source: UsageSource) {
        let prepared = Service::prepare(source).unwrap();
        let source = prepared.source();
        self.tracker.queue_exited(self.service.take_exited());
        let replaced = self.service.publish(prepared).unwrap();
        self.tracker.observe(&source, Some("home"));
        let revision = self.service.revision();
        self.tracker.retire(true, &revision);
        let update = RowUpdate::new(&revision, &source, replaced.source());
        self.tracker.queue_update(update);
    }

    fn publish(&mut self, source: UsageSource) -> Vec<Notice> {
        self.accept(source);
        while let Some(update) = self.tracker.next_update() {
            // One workspace per launch.
            let sources = update.revision.sources.iter().chain(&update.previous);
            let workspaces = sources
                .map(|source| (source.pane_id.clone(), format!("home-{}", source.launch_id)))
                .collect();
            for step in update.steps() {
                let rows = step.rows(&workspaces);
                self.tracker.observe_rows(&rows);
            }
        }
        std::mem::take(&mut self.tracker.pending)
    }

    fn due(&mut self, at_ms: u64) -> Vec<Notice> {
        let due = self.tracker.take(at_ms + RESET_GRACE_MS);
        self.tracker.release(Vec::new());
        due
    }
}

fn homes(launches: &[&str]) -> BTreeSet<String> {
    launches.iter().map(|it| format!("home-{it}")).collect()
}

const CLAUDE_A: (HarnessKind, &str) = (HarnessKind::Claude, "a");
const CLAUDE_B: (HarnessKind, &str) = (HarnessKind::Claude, "b");
const CODEX_A: (HarnessKind, &str) = (HarnessKind::Codex, "a");
const CODEX_B: (HarnessKind, &str) = (HarnessKind::Codex, "b");
const CODEX_C: (HarnessKind, &str) = (HarnessKind::Codex, "c");

#[test]
fn one_claude_profile_makes_one_set_of_events() {
    let mut feed = Summary::default();
    let end = Some(RESET);
    assert!(feed.send(CLAUDE_A, PROFILE, T0, 0.4, end).is_empty());
    assert!(feed.send(CLAUDE_B, PROFILE, T0 + 1, 0.41, end).is_empty());
    let notices = feed.send(CLAUDE_B, PROFILE, T0 + 2, 0.96, end);
    let [notice] = &notices[..] else {
        panic!("{notices:?}");
    };
    // Nothing says whose allowance it is, so no agent is woken even here.
    assert_eq!(notice.audience, Audience::Coordinator);
    assert_eq!(notice.workspaces, homes(&["a", "b"]));
    assert!(notice.held);
    assert!(
        notice.event.text.starts_with(
            "**Usage reached 95%:** Provider, local profile\n\n- five\\_hour: 96% used"
        ),
        "{}",
        notice.event.text
    );
    assert!(!notice.event.id.contains("default"));

    // The other launch catches up, repeats itself, reports late and exits.
    assert!(feed.send(CLAUDE_A, PROFILE, T0 + 3, 0.97, end).is_empty());
    assert!(feed.send(CLAUDE_A, PROFILE, T0 + 3, 0.97, end).is_empty());
    assert!(feed.send(CLAUDE_B, PROFILE, T0 + 1, 0.3, end).is_empty());
    feed.service.retire("a");
    assert!(feed.send(CLAUDE_B, PROFILE, T0 + 4, 0.98, end).is_empty());
    let new = (HarnessKind::Claude, "new");
    assert!(feed.send(new, PROFILE, T0 + 5, 0.99, end).is_empty());
    assert_eq!(feed.send(new, PROFILE, T0 + 6, 1.0, end).len(), 1);

    // Due once, then confirmed once.
    let due = feed.tracker.take(RESET + RESET_GRACE_MS);
    assert_eq!(due.iter().map(who).collect::<Vec<_>>(), [Who::Due]);
    feed.tracker.release(Vec::new());
    let next = Some(RESET + 5 * HOUR);
    let confirmed = feed.send(new, PROFILE, RESET + HOUR, 0.1, next);
    assert_eq!(confirmed.iter().map(who).collect::<Vec<_>>(), [Who::Reset]);
    let later = feed.send(CLAUDE_B, PROFILE, RESET + HOUR + 1, 0.2, next);
    assert!(later.is_empty());
}

#[test]
fn another_login_in_a_claude_profile_is_a_new_baseline() {
    let mut feed = Summary::default();
    feed.send(CLAUDE_A, PROFILE, T0, 0.4, Some(RESET));
    // Its period overlaps the known one, so it can't be the next one.
    let other = Some(RESET + 2 * HOUR);
    let sampled = T0 + 3 * HOUR;
    assert!(
        feed.send(CLAUDE_A, PROFILE, sampled, 0.96, other)
            .is_empty()
    );
    let due = feed.tracker.take(RESET + RESET_GRACE_MS);
    assert!(due.is_empty(), "{due:?}");
    feed.tracker.release(Vec::new());
    let full = feed.send(CLAUDE_A, PROFILE, sampled + 1, 1.0, other);
    assert_eq!(full.len(), 1);
}

#[test]
fn equal_reports_split_and_join_without_repeating_an_event() {
    let mut feed = Summary::default();
    // Shown as one row: the deadlines are in the same second.
    feed.send(CODEX_A, CODEX, T0, 0.4, Some(RESET + 1));
    feed.send(CODEX_B, CODEX, T0, 0.4, Some(RESET + 900));
    let first = feed.send(CODEX_A, CODEX, T0 + 1, 0.51, Some(RESET + 1));
    assert_eq!(first.len(), 1);
    // The stale row belongs to the same period, so it isn't told apart later.
    assert_eq!(first[0].workspaces, homes(&["a", "b"]));
    let end = Some(RESET);
    // It joins, then moves ahead.
    assert!(feed.send(CODEX_B, CODEX, T0 + 2, 0.51, end).is_empty());
    assert!(feed.send(CODEX_B, CODEX, T0 + 3, 0.52, end).is_empty());
    let second = feed.send(CODEX_B, CODEX, T0 + 4, 0.8, end);
    assert_eq!(second.len(), 1);
    assert!(feed.send(CODEX_A, CODEX, T0 + 5, 0.81, end).is_empty());

    // One advisory for both, and one confirmation.
    let due = feed.tracker.take(RESET + 1 + RESET_GRACE_MS);
    let [notice] = &due[..] else {
        panic!("{due:?}");
    };
    let Audience::Due(advisory) = notice.audience else {
        panic!("{notice:?}");
    };
    assert_eq!(notice.workspaces, homes(&["a", "b"]));
    feed.tracker.release(Vec::new());
    assert!(feed.tracker.is_current(advisory, "home-b"));
    let next = Some(RESET + 5 * HOUR);
    let confirmed = feed.send(CODEX_B, CODEX, RESET + HOUR, 0.1, next);
    assert_eq!(confirmed.len(), 1);
    assert_eq!(
        confirmed[0].audience,
        Audience::Reset(vec![BTreeSet::from([advisory])])
    );
    assert!(!feed.tracker.is_current(advisory, "home-b"));
    assert!(
        feed.send(CODEX_A, CODEX, RESET + HOUR + 1, 0.2, next)
            .is_empty()
    );
    // The levels of the new period count again.
    let again = feed.send(CODEX_A, CODEX, RESET + HOUR + 2, 0.6, next);
    assert_eq!(again.len(), 1);
}

#[test]
fn a_confirmed_reset_is_not_due_for_a_stale_member() {
    let mut feed = Summary::default();
    for launch in [CODEX_A, CODEX_B] {
        feed.send(launch, CODEX, T0, 0.4, Some(RESET));
    }
    let next = Some(RESET + 5 * HOUR);
    let confirmed = feed.send(CODEX_A, CODEX, RESET + 1, 0.0, next);
    assert_eq!(confirmed.len(), 1);
    let due = feed.tracker.take(RESET + RESET_GRACE_MS);
    assert!(due.is_empty(), "{due:?}");
}

#[test]
fn joining_a_row_only_repeats_what_it_never_reported() {
    let end = Some(RESET);
    // That row crossed the level, so joining it is no news.
    let mut feed = Summary::default();
    feed.send(CODEX_A, CODEX, T0, 0.4, end);
    feed.send(CODEX_B, CODEX, T0, 0.3, end);
    assert_eq!(feed.send(CODEX_A, CODEX, T0 + 1, 0.96, end).len(), 1);
    assert!(feed.send(CODEX_B, CODEX, T0 + 2, 0.96, end).is_empty());
    assert!(feed.send(CODEX_B, CODEX, T0 + 3, 0.97, end).is_empty());

    // This one was first seen above it, silently.
    let mut feed = Summary::default();
    feed.send(CODEX_A, CODEX, T0, 0.4, end);
    assert!(feed.send(CODEX_C, CODEX, T0 + 1, 0.96, end).is_empty());
    assert_eq!(feed.send(CODEX_A, CODEX, T0 + 2, 0.96, end).len(), 1);
    assert!(feed.send(CODEX_C, CODEX, T0 + 3, 0.97, end).is_empty());
}

#[test]
fn separate_rows_make_separate_events() {
    // Omp credentials are never shown together.
    let mut feed = Summary::default();
    let (a, b) = ((HarnessKind::Omp, "a"), (HarnessKind::Omp, "b"));
    let login = ("anthropic", None, Some("1"));
    for launch in [a, b] {
        feed.send(launch, login, T0, 0.4, Some(RESET));
    }
    let first = feed.send(a, login, T0 + 1, 0.96, Some(RESET));
    let second = feed.send(b, login, T0 + 2, 0.96, Some(RESET));
    assert_eq!((first.len(), second.len()), (1, 1));
    assert_eq!(first[0].workspaces, homes(&["a"]));
    assert_ne!(first[0].event.id, second[0].event.id);

    // Equal by chance and without a period to compare, then told apart by their amounts.
    let mut feed = Summary::default();
    for launch in [CODEX_A, CODEX_B] {
        feed.send(launch, CODEX, T0, 0.0, None);
    }
    assert_eq!(feed.send(CODEX_A, CODEX, T0 + 1, 0.6, None).len(), 1);
    assert_eq!(feed.send(CODEX_B, CODEX, T0 + 2, 0.7, None).len(), 1);
    // But joining the other row again is no news.
    assert_eq!(feed.send(CODEX_A, CODEX, T0 + 3, 0.8, None).len(), 1);
    assert!(feed.send(CODEX_B, CODEX, T0 + 4, 0.8, None).is_empty());
}

#[test]
fn omp_opencode_go_reports_share_one_row() {
    let mut feed = Summary::default();
    let (a, b) = ((HarnessKind::Omp, "a"), (HarnessKind::Omp, "b"));
    let end = Some(RESET);
    feed.send(a, GO, T0, 0.4, end);
    assert_eq!(feed.send(b, GO, T0 + 1, 0.6, end).len(), 1);
    assert!(feed.send(a, GO, T0 + 2, 0.61, end).is_empty());
    // An older measurement than the one shown.
    assert!(feed.send(b, GO, T0 + 1, 0.99, end).is_empty());
}

#[test]
fn signing_in_replaces_the_row_silently() {
    let mut feed = Summary::default();
    feed.send(CODEX_A, CODEX, T0, 0.4, Some(RESET));
    let account = ("openai-codex", Some("account"), None);
    let sampled = T0 + 1;
    assert!(
        feed.send(CODEX_A, account, sampled, 0.96, Some(RESET))
            .is_empty()
    );
    // Only the verified account is still due.
    let due = feed.tracker.take(RESET + RESET_GRACE_MS);
    assert_eq!(due.len(), 1);
    assert!(due[0].quota.is_verified());
    feed.tracker.release(Vec::new());
    // And signing out starts over.
    assert!(
        feed.send(CODEX_A, CODEX, RESET, 0.97, Some(RESET + HOUR))
            .is_empty()
    );
}

#[test]
fn an_unverified_peak_survives_a_report_without_amounts() {
    let mut feed = Summary::default();
    feed.send(CLAUDE_A, PROFILE, T0, 0.4, Some(RESET));
    let mut source = report(HarnessKind::Claude, None, PROFILE.2, T0 + 1, Vec::new());
    source.launch_id = "a".into();
    source.report.sequence = 100;
    assert!(feed.publish(source).is_empty());
    feed.sequence = 100;
    let notices = feed.send(CLAUDE_A, PROFILE, T0 + 2, 0.96, Some(RESET));
    assert_eq!(notices.len(), 1);
}

/// Omp credentials without an account ID are one row per launch.
const OMP: Login<'static> = ("anthropic", None, Some("1"));

#[test]
fn every_displayed_row_keeps_its_baseline() {
    let mut feed = Summary::default();
    let launches: Vec<_> = (0..128).map(|index| format!("launch-{index}")).collect();
    let end = Some(RESET);
    for (index, launch) in (0..).zip(&launches) {
        let launch = (HarnessKind::Omp, launch.as_str());
        assert!(feed.send(launch, OMP, T0 + index, 0.4, end).is_empty());
    }
    for used in [0.75, 0.96] {
        // Oldest first, so any row replaced by a later one would miss its level.
        for (index, launch) in (0..).zip(&launches) {
            let at = T0 + MINUTE + (used * 100.0) as u64 * 1_000 + index;
            let launch = (HarnessKind::Omp, launch.as_str());
            assert_eq!(feed.send(launch, OMP, at, used, end).len(), 1, "{index}");
            assert!(feed.send(launch, OMP, at + 200, used, end).is_empty());
        }
    }
}

#[test]
fn every_live_account_keeps_its_baseline() {
    let mut feed = Summary::default();
    let accounts: Vec<_> = (0..100).map(|index| format!("account-{index}")).collect();
    for (round, (used, count)) in [(0.4, 0), (0.75, 1), (0.76, 0)].into_iter().enumerate() {
        for (index, account) in (0..).zip(&accounts) {
            let login = ("anthropic", Some(account.as_str()), Some("1"));
            let launch = (HarnessKind::Omp, account.as_str());
            let at = T0 + round as u64 * MINUTE + index;
            let notices = feed.send(launch, login, at, used, Some(RESET));
            assert_eq!(notices.len(), count, "{index} at {used}");
        }
    }
}

#[test]
fn every_displayed_window_keeps_its_baseline() {
    let mut feed = Summary::default();
    // Together they show more windows in one row than a single report can have.
    for (round, (used, count)) in [(0.4, 0), (0.75, 1), (0.76, 0)].into_iter().enumerate() {
        for (index, launch) in (0..).zip(["a", "b", "c"]) {
            let windows = (0..40)
                .map(|id| window(&format!("{launch}{id}"), used, Some(RESET), Some(18_000)))
                .collect();
            let at = T0 + round as u64 * MINUTE + index;
            let mut source = report(HarnessKind::Omp, None, GO.2, at, windows);
            source.launch_id = launch.into();
            source.pane_id = format!("pane-{launch}");
            source.report.sequence = round as u64 + 1;
            source.report.accounts[0].account.provider_id = GO.0.into();
            source.report.active.clear();
            let notices = feed.publish(source);
            assert_eq!(notices.len(), count, "{launch} at {used}");
            if let [notice] = &notices[..] {
                assert_eq!(notice.windows.len(), 40);
            }
        }
    }
}

#[test]
fn only_baselines_without_a_report_are_bounded() {
    let mut feed = Summary::default();
    let live = (HarnessKind::Omp, "live");
    feed.send(live, OMP, T0, 0.4, Some(RESET));
    for index in 1..=300 {
        // Each launch leaves a verified account and a row behind.
        let launch = format!("launch-{index}");
        let retired = (HarnessKind::Omp, launch.as_str());
        feed.send(retired, OMP, T0 + index, 0.4, Some(RESET));
        let login = ("anthropic", Some(launch.as_str()), Some("1"));
        let account = format!("account-{index}");
        let signed_in = (HarnessKind::Omp, account.as_str());
        feed.send(signed_in, login, T0 + index, 0.4, Some(RESET));
        feed.service.retire(&launch);
        feed.service.retire(&account);
    }
    let accounts = feed.tracker.accounts.keys();
    let (verified, rows): (Vec<_>, Vec<_>) = accounts.partition(|quota| quota.is_verified());
    // The last report was still live when it was compared.
    assert_eq!(verified.len(), MAX_RETIRED_ACCOUNTS + 1);
    assert_eq!(rows.len(), MAX_RETIRED_ACCOUNTS + 2);
    assert_eq!(feed.tracker.families.len(), rows.len());
    let crossed = feed.send(live, OMP, T0 + 1_000, 0.75, Some(RESET));
    assert_eq!(crossed.len(), 1);
}

const SIGNED_IN: Login<'static> = ("openai-codex", Some("account"), None);

/// Two agents shown as one row, in separate workspaces.
fn pair(used: f64) -> Summary {
    let mut feed = Summary::default();
    for launch in [CODEX_A, CODEX_B] {
        assert!(feed.send(launch, CODEX, T0, used, Some(RESET)).is_empty());
    }
    feed
}

#[test]
fn what_a_row_announced_outlives_the_member_that_reported_it() {
    let end = Some(RESET);
    let next = Some(RESET + 5 * HOUR);
    // A level.
    let mut feed = pair(0.4);
    assert_eq!(feed.send(CODEX_A, CODEX, T0 + 1, 0.96, end).len(), 1);
    assert!(feed.send(CODEX_A, SIGNED_IN, T0 + 2, 0.96, end).is_empty());
    assert!(feed.send(CODEX_B, CODEX, T0 + 3, 0.97, end).is_empty());
    assert_eq!(feed.send(CODEX_B, CODEX, T0 + 4, 1.0, end).len(), 1);

    // A confirmed reset, and a level of the period after it.
    let mut feed = pair(0.4);
    assert_eq!(feed.send(CODEX_A, CODEX, RESET + 1, 0.0, next).len(), 1);
    assert_eq!(feed.send(CODEX_A, CODEX, RESET + 2, 0.8, next).len(), 1);
    feed.send(CODEX_A, SIGNED_IN, RESET + 3, 0.8, next);
    assert!(feed.due(RESET).is_empty());
    assert!(feed.send(CODEX_B, CODEX, RESET + 4, 0.1, next).is_empty());
    assert!(feed.send(CODEX_B, CODEX, RESET + 5, 0.8, next).is_empty());

    // An advisory, which stays current for the other member until that one confirms it.
    let mut feed = pair(0.4);
    let due = feed.due(RESET);
    let [
        Notice {
            audience: Audience::Due(advisory),
            ..
        },
    ] = due[..]
    else {
        panic!("{due:?}");
    };
    feed.send(CODEX_A, SIGNED_IN, RESET + MINUTE + 1, 0.0, next);
    assert!(feed.tracker.is_current(advisory, "home-b"));
    let confirmed = feed.send(CODEX_B, CODEX, RESET + MINUTE + 2, 0.0, next);
    assert_eq!(confirmed.len(), 1);
    assert_eq!(
        confirmed[0].audience,
        Audience::Reset(vec![BTreeSet::from([advisory])])
    );
    assert!(!feed.tracker.is_current(advisory, "home-b"));

    // Nothing is left once every member is gone.
    feed.send(CODEX_B, SIGNED_IN, RESET + MINUTE + 3, 0.0, next);
    assert!(feed.tracker.families.is_empty());
}

#[test]
fn an_event_only_reaches_the_workspaces_that_use_the_changed_window() {
    let mut feed = Summary::default();
    let week = RESET + 100 * HOUR;
    let five_hour = |used, end| window("five_hour", used, Some(end), Some(18_000));
    let weekly = |used| window("weekly", used, Some(week), Some(604_800));
    for launch in [CODEX_A, CODEX_B] {
        feed.send_windows(launch, CODEX, T0, vec![five_hour(0.4, RESET), weekly(0.4)]);
    }
    // One of them only has the weekly window from now on.
    assert!(
        feed.send_windows(CODEX_B, CODEX, T0 + 1, vec![weekly(0.4)])
            .is_empty()
    );
    let mut send = |at, windows| {
        let notices = feed.send_windows(CODEX_A, CODEX, at, windows);
        assert_eq!(notices.len(), 1, "{notices:?}");
        notices[0].workspaces.clone()
    };
    let short = send(T0 + 2, vec![five_hour(0.6, RESET), weekly(0.4)]);
    assert_eq!(short, homes(&["a"]));
    let long = send(T0 + 3, vec![five_hour(0.6, RESET), weekly(0.6)]);
    assert_eq!(long, homes(&["a", "b"]));
    // It did use the five-hour period that ends here, but not the next one.
    let next = RESET + 5 * HOUR;
    let reset = send(RESET + 1, vec![five_hour(0.0, next), weekly(0.6)]);
    assert_eq!(reset, homes(&["a", "b"]));
    let again = send(RESET + 2, vec![five_hour(0.6, next), weekly(0.6)]);
    assert_eq!(again, homes(&["a"]));
}

#[test]
fn a_member_whose_reading_is_not_shown_still_hears_about_the_row() {
    for (harness, login) in [(HarnessKind::Claude, PROFILE), (HarnessKind::Omp, GO)] {
        let mut feed = Summary::default();
        let (a, b) = ((harness, "a"), (harness, "b"));
        let end = Some(RESET);
        feed.send(a, login, T0 + 5, 0.4, end);
        assert!(feed.send(b, login, T0 + 1, 0.3, end).is_empty());
        let reached = feed.send(a, login, T0 + 6, 0.6, end);
        assert_eq!(reached[0].workspaces, homes(&["a", "b"]));
        let due = feed.due(RESET);
        assert_eq!(due[0].workspaces, homes(&["a", "b"]));
        // Also in the next period, which only one of them has measured.
        let next = Some(RESET + 5 * HOUR);
        let reset = feed.send(a, login, RESET + HOUR, 0.1, next);
        assert_eq!(reset[0].workspaces, homes(&["a", "b"]));
        let due = feed.due(RESET + 5 * HOUR);
        assert_eq!(due[0].workspaces, homes(&["a", "b"]));
    }
}

#[test]
fn a_new_label_is_not_another_login() {
    let mut feed = Summary::default();
    let mut send = |at, used, label: &str| {
        let windows = vec![window("five_hour", used, Some(RESET), Some(18_000))];
        let mut source = report(HarnessKind::Omp, None, Some("1"), at, windows);
        source.report.sequence = at;
        source.report.accounts[0].account.account_label = Some(label.into());
        source.report.active.clear();
        feed.publish(source)
    };
    assert!(send(T0, 0.4, "Unknown account").is_empty());
    assert_eq!(send(T0 + 1, 0.96, "Unknown account 1").len(), 1);
    assert!(send(T0 + 2, 0.97, "Unknown account").is_empty());
}

#[test]
fn a_member_without_use_moves_on_without_ending_the_period_for_the_others() {
    let next = Some(RESET + 5 * HOUR);
    for overdue in [false, true] {
        let mut feed = pair(0.0);
        assert!(
            feed.send(CODEX_B, CODEX, T0 + 1, 0.4, Some(RESET))
                .is_empty()
        );
        assert!(feed.send(CODEX_A, CODEX, RESET + 1, 0.0, next).is_empty());
        if overdue {
            assert_eq!(feed.due(RESET).len(), 1);
        }
        let confirmed = feed.send(CODEX_B, CODEX, RESET + 2, 0.1, next);
        assert_eq!(confirmed.iter().map(who).collect::<Vec<_>>(), [Who::Reset]);
        assert_eq!(confirmed[0].workspaces, homes(&["a", "b"]));
    }
}

#[test]
fn an_advisory_is_unsettled_until_accepted_reports_are_compared() {
    let mut feed = pair(0.4);
    let due = feed.due(RESET);
    let [
        Notice {
            audience: Audience::Due(advisory),
            ..
        },
    ] = due[..]
    else {
        panic!("{due:?}");
    };
    assert!(!feed.tracker.is_unsettled(advisory));
    let mut accept = |provider: &str, launch: &str, sequence| {
        let next = Some(RESET + 5 * HOUR);
        let windows = vec![window("five_hour", 0.0, next, Some(18_000))];
        let mut source = report(HarnessKind::Codex, None, None, RESET + HOUR, windows);
        source.launch_id = launch.into();
        source.report.sequence = sequence;
        source.report.accounts[0].account.provider_id = provider.into();
        source.report.active.clear();
        feed.accept(source);
        let queued = feed.tracker.is_unsettled(advisory);
        let update = feed.tracker.next_update().unwrap();
        // Taken from the queue, but not applied.
        let comparing = feed.tracker.is_unsettled(advisory);
        let current = feed.tracker.is_current(advisory, "home-b");
        let workspaces = BTreeMap::new();
        feed.tracker.observe_rows(&update.rows(&workspaces));
        assert!(feed.tracker.next_update().is_none());
        assert!(!feed.tracker.is_unsettled(advisory));
        (
            queued,
            comparing,
            current,
            feed.tracker.is_current(advisory, "home-b"),
        )
    };
    assert_eq!(accept("other", "c", 1), (false, false, true, true));
    assert_eq!(accept(CODEX.0, "a", 100), (true, true, true, false));
}

#[test]
fn equal_readings_share_their_announcements_without_a_displayed_deadline() {
    let mut feed = Summary::default();
    // One of them once knew when its period ends.
    feed.send(CODEX_A, CODEX, T0, 0.4, Some(RESET));
    feed.send(CODEX_A, CODEX, T0 + 1, 0.4, None);
    feed.send(CODEX_B, CODEX, T0 + 1, 0.4, None);
    assert_eq!(feed.send(CODEX_A, CODEX, T0 + 2, 0.6, None).len(), 1);
    assert!(feed.send(CODEX_B, CODEX, T0 + 3, 0.6, None).is_empty());
    assert!(feed.send(CODEX_B, CODEX, T0 + 4, 0.61, None).is_empty());
    assert_eq!(feed.send(CODEX_B, CODEX, T0 + 5, 0.8, None).len(), 1);
}

#[test]
fn windows_of_different_lengths_never_share_a_period() {
    let mut feed = Summary::default();
    let send = |feed: &mut Summary, launch, at, used, hours: u64| {
        let windows = vec![window("limit", used, Some(RESET), Some(hours * 3_600))];
        feed.send_windows(launch, CODEX, at, windows)
    };
    for launch in [CODEX_A, CODEX_B] {
        send(&mut feed, launch, T0, 0.4, 5);
    }
    assert!(send(&mut feed, CODEX_B, T0 + 1, 0.4, 6).is_empty());
    let first = send(&mut feed, CODEX_A, T0 + 2, 0.96, 5);
    assert_eq!(first[0].workspaces, homes(&["a"]));
    let second = send(&mut feed, CODEX_B, T0 + 3, 0.96, 6);
    assert_eq!(second[0].workspaces, homes(&["b"]));
    let due = feed.due(RESET);
    assert_eq!(due.len(), 2);
}

#[test]
fn a_hidden_reading_becomes_the_baseline_once_it_is_shown() {
    let weekly = || window("seven_day", 0.2, Some(RESET + 90 * HOUR), Some(604_800));
    for exits in [false, true] {
        let mut feed = Summary::default();
        let short = |used| window("five_hour", used, Some(RESET), Some(18_000));
        feed.send_windows(CLAUDE_A, PROFILE, T0 + 5, vec![weekly()]);
        // Not the latest report of the profile, so its five-hour window isn't shown.
        assert!(
            feed.send_windows(CLAUDE_B, PROFILE, T0, vec![short(0.4)])
                .is_empty()
        );
        if exits {
            feed.service.retire("a");
        } else {
            let mut source = report(HarnessKind::Claude, None, PROFILE.2, T0 + 6, Vec::new());
            source.launch_id = "a".into();
            source.report.sequence = 100;
            feed.sequence = 100;
            source.report.accounts[0].observation = UsageObservation::Unavailable {
                reason: "failed".into(),
            };
            assert!(feed.publish(source).is_empty());
        }
        let reached = feed.send_windows(CLAUDE_B, PROFILE, T0 + 7, vec![short(0.96)]);
        assert_eq!(reached.len(), 1, "exits: {exits}");
    }
}

#[test]
fn a_reading_from_before_the_shared_one_is_ignored() {
    for end in [Some(RESET), None] {
        let mut feed = Summary::default();
        for launch in [CODEX_A, CODEX_B] {
            feed.send(launch, CODEX, T0, 0.4, end);
        }
        // The same row, measured again by one of them.
        feed.send(CODEX_A, CODEX, T0 + 5 * MINUTE, 0.4, end);
        assert!(
            feed.send(CODEX_B, CODEX, T0 + 2 * MINUTE, 0.96, end)
                .is_empty()
        );
        let later = feed.send(CODEX_B, CODEX, T0 + 6 * MINUTE, 0.96, end);
        assert_eq!(later.len(), 1, "{end:?}");
    }
}

#[test]
fn a_failed_reading_without_an_identity_keeps_the_baseline() {
    const KEY: Login<'static> = ("provider", None, Some("key"));
    let code = (HarnessKind::Opencode, "a");
    let failed = |feed: &mut Summary, at| {
        let mut source = report(HarnessKind::Opencode, None, None, at, Vec::new());
        feed.sequence += 1;
        source.report.sequence = feed.sequence;
        source.launch_id = "a".into();
        source.report.accounts[0].account.provider_id = KEY.0.into();
        source.report.accounts[0].observation = UsageObservation::Unavailable {
            reason: "failed".into(),
        };
        source.report.active.clear();
        assert!(feed.publish(source).is_empty());
    };
    let end = Some(RESET);
    let mut feed = Summary::default();
    feed.send(code, KEY, T0, 0.4, end);
    failed(&mut feed, T0 + 1);
    // Nothing is shown that could be due.
    assert!(feed.due(RESET).is_empty());
    assert_eq!(feed.tracker.next_due_ms(), None);
    assert_eq!(feed.send(code, KEY, T0 + 2, 0.96, end).len(), 1);
    assert_eq!(feed.due(RESET).len(), 1);

    // Another key after the gap replaces it.
    for other in [
        ("provider", None, Some("other")),
        ("provider", Some("account"), Some("key")),
    ] {
        let mut feed = Summary::default();
        feed.send(code, KEY, T0, 0.4, end);
        failed(&mut feed, T0 + 1);
        assert!(feed.send(code, other, T0 + 2, 0.96, end).is_empty());
        failed(&mut feed, T0 + 3);
        assert!(feed.send(code, KEY, T0 + 4, 0.96, end).is_empty());
    }
}

#[test]
fn an_overlapping_period_is_never_an_early_reset_without_an_account() {
    let mut feed = Summary::default();
    feed.send(CLAUDE_A, PROFILE, T0, 0.96, Some(RESET));
    // Less used, in a period that began after the last reading but before the known end.
    let sampled = T0 + 3 * HOUR;
    let other = Some(sampled - MINUTE + 5 * HOUR);
    assert!(feed.send(CLAUDE_A, PROFILE, sampled, 0.6, other).is_empty());
    assert_eq!(
        feed.send(CLAUDE_A, PROFILE, sampled + 1, 0.8, other).len(),
        1
    );
}

#[test]
fn a_member_in_the_old_period_gives_nothing_to_the_new_one() {
    let mut feed = pair(0.4);
    assert_eq!(
        feed.send(CODEX_A, CODEX, T0 + 1, 0.95, Some(RESET)).len(),
        1
    );
    assert!(
        feed.send(CODEX_B, CODEX, T0 + 2, 0.95, Some(RESET))
            .is_empty()
    );
    let next = Some(RESET + 5 * HOUR);
    assert_eq!(feed.send(CODEX_A, CODEX, RESET + 9, 0.1, next).len(), 1);
    // Shown as one row, but measured too early to be compared.
    assert!(feed.send(CODEX_B, CODEX, RESET + 8, 0.1, next).is_empty());
    let reached = feed.send(CODEX_A, CODEX, RESET + 10, 0.96, next);
    assert_eq!(reached.len(), 1);
    assert!(feed.send(CODEX_B, CODEX, RESET + 11, 0.96, next).is_empty());
}

#[test]
fn a_reading_that_only_lacks_its_deadline_is_told_what_silences_it() {
    let mut feed = pair(0.4);
    assert!(feed.send(CODEX_B, CODEX, T0 + 1, 0.4, None).is_empty());
    let reached = feed.send(CODEX_A, CODEX, T0 + 2, 0.96, Some(RESET));
    assert_eq!(reached[0].workspaces, homes(&["a", "b"]));
    assert!(feed.send(CODEX_B, CODEX, T0 + 3, 0.96, None).is_empty());

    // Its known period is over, so neither applies.
    let mut feed = pair(0.4);
    assert_eq!(
        feed.send(CODEX_A, CODEX, T0 + 2, 0.96, Some(RESET)).len(),
        1
    );
    assert!(feed.send(CODEX_B, CODEX, RESET + 1, 0.4, None).is_empty());
    assert_eq!(feed.send(CODEX_B, CODEX, RESET + 2, 0.96, None).len(), 1);
}

#[test]
fn joined_rows_keep_every_advisory_and_who_heard_it() {
    // Two rows of the same period that never showed equal readings.
    let split = || {
        let mut feed = Summary::default();
        feed.send(CODEX_A, CODEX, T0, 0.4, Some(RESET));
        feed.send(CODEX_B, CODEX, T0, 0.41, Some(RESET));
        feed
    };
    let next = Some(RESET + 5 * HOUR);
    let mut feed = split();
    let due = feed.due(RESET);
    let advisories: Vec<_> = due
        .iter()
        .map(|notice| match notice.audience {
            Audience::Due(advisory) => advisory,
            _ => panic!("{notice:?}"),
        })
        .collect();
    let [first, second] = advisories[..] else {
        panic!("{due:?}");
    };
    // Only one of them was committed before they join.
    feed.tracker.advised(first, "home-a");
    assert!(
        feed.send(CODEX_B, CODEX, T0 + 1, 0.4, Some(RESET))
            .is_empty()
    );
    assert_eq!(feed.tracker.families.len(), 1);
    assert!(feed.tracker.is_current(first, "home-a"));
    assert!(feed.tracker.is_current(second, "home-b"));
    feed.tracker.advised(second, "home-b");
    let confirmed = feed.send(CODEX_A, CODEX, RESET + HOUR, 0.1, next);
    let [notice] = &confirmed[..] else {
        panic!("{confirmed:?}");
    };
    let Audience::Reset(resets) = &notice.audience else {
        panic!("{notice:?}");
    };
    assert_eq!(notice.workspaces, homes(&["a", "b"]));
    for workspace in &notice.workspaces {
        assert!(feed.tracker.was_advised(resets, workspace));
        assert!(!feed.tracker.is_current(first, workspace));
        assert!(!feed.tracker.is_current(second, workspace));
    }
    assert!(!feed.tracker.was_advised(resets, "home-c"));
    let later = feed.send(CODEX_B, CODEX, RESET + HOUR + 1, 0.2, next);
    assert!(later.is_empty());

    // One confirmed its reset before they join, so only the other hears it again.
    let mut feed = split();
    let first = feed.send(CODEX_A, CODEX, RESET + 1, 0.1, next);
    assert_eq!(first[0].workspaces, homes(&["a"]));
    feed.send(CODEX_C, CODEX, T0, 0.41, Some(RESET));
    // A launch in both rows joins them.
    let (id, other) = (feed.family("a"), feed.family("b"));
    feed.tracker.join(id, other);
    let due = feed.due(RESET);
    assert_eq!(due[0].workspaces, homes(&["b", "c"]));
    let second = feed.send(CODEX_B, CODEX, RESET + HOUR, 0.2, next);
    assert_eq!(second[0].workspaces, homes(&["b", "c"]));
    assert!(
        feed.send(CODEX_C, CODEX, RESET + HOUR + 1, 0.3, next)
            .is_empty()
    );
}

impl Summary {
    fn family(&self, launch: &str) -> u64 {
        let mut accounts = self.tracker.accounts.iter();
        accounts
            .find_map(|(quota, account)| match &quota.holder {
                Holder::Launch { launch_id, .. } if launch_id == launch => account.family,
                _ => None,
            })
            .unwrap()
    }

    fn periods(&self) -> usize {
        let families = self.tracker.families.values();
        families
            .flat_map(|family| family.windows.values())
            .map(Vec::len)
            .sum()
    }
}

#[test]
fn past_periods_are_bounded_whatever_their_window_or_length() {
    let mut feed = Summary::default();
    let fixed = || window("fixed", 0.4, Some(RESET), Some(18_000));
    for index in 1..=300 {
        let changing = [
            window(&format!("key-{index}"), 0.4, Some(RESET), Some(18_000)),
            window("length", 0.4, Some(RESET), Some(18_000 + index)),
        ];
        let windows = changing.into_iter().chain([fixed()]).collect();
        feed.send_windows(CODEX_A, CODEX, T0 + index, windows);
    }
    // Those of the windows that the account itself still remembers, and the past ones.
    let kept = feed
        .tracker
        .accounts
        .values()
        .map(|account| account.windows.len());
    let kept: usize = kept.sum();
    assert!(kept <= MAX_RETIRED_WINDOWS + 3, "{kept}");
    assert!(
        feed.periods() <= kept + MAX_PAST_PERIODS,
        "{}",
        feed.periods()
    );
    let fixed = vec![window("fixed", 0.96, Some(RESET), Some(18_000))];
    assert_eq!(feed.send_windows(CODEX_A, CODEX, T0 + 999, fixed).len(), 1);
}

#[test]
fn a_verified_login_after_an_empty_report_replaces_the_kept_baseline() {
    let mut feed = Summary::default();
    let end = Some(RESET);
    feed.send(CODEX_A, CODEX, T0, 0.4, end);
    let mut source = report(HarnessKind::Codex, None, None, T0 + 1, Vec::new());
    source.launch_id = "a".into();
    source.report.sequence = 50;
    feed.sequence = 50;
    source.report.accounts.clear();
    source.report.active.clear();
    feed.publish(source);
    assert_eq!(feed.tracker.accounts.len(), 1);
    feed.send(CODEX_A, SIGNED_IN, T0 + 2, 0.4, end);
    assert!(feed.send(CODEX_A, CODEX, T0 + 3, 0.96, end).is_empty());
}

#[test]
fn a_reading_shown_between_two_exits_becomes_the_baseline() {
    let mut feed = Summary::default();
    let weekly = window("seven_day", 0.2, Some(RESET + 90 * HOUR), Some(604_800));
    feed.send_windows(CLAUDE_A, PROFILE, T0 + 5, vec![weekly]);
    assert!(
        feed.send(CLAUDE_B, PROFILE, T0, 0.4, Some(RESET))
            .is_empty()
    );
    feed.service.retire("a");
    feed.service.retire("b");
    let new = (HarnessKind::Claude, "new");
    assert_eq!(feed.send(new, PROFILE, T0 + 6, 0.96, Some(RESET)).len(), 1);
}

/// Every order of three things.
fn orders<T: Copy>([a, b, c]: [T; 3]) -> [[T; 3]; 6] {
    [
        [a, b, c],
        [a, c, b],
        [b, a, c],
        [b, c, a],
        [c, a, b],
        [c, b, a],
    ]
}

/// Agents that were shown as one row before they reported this limit.
fn same_row(launches: &[&str]) -> Summary {
    let mut feed = Summary::default();
    for launch in launches {
        let windows = vec![window("other", 0.4, Some(RESET), Some(18_000))];
        feed.send_windows((HarnessKind::Codex, launch), CODEX, T0 - 1, windows);
    }
    assert_eq!(feed.tracker.families.len(), 1);
    feed
}

/// Agents of one family whose five-hour and weekly limits end together, and one that doesn't
/// tell which of them it has.
fn two_lengths([short, long, unknown]: [&str; 3], order: [usize; 3], end: Option<u64>) -> Summary {
    let mut feed = same_row(&[short, long, unknown]);
    let all = [
        (short, Some(18_000)),
        (long, Some(604_800)),
        (unknown, None),
    ];
    for index in order {
        let (launch, seconds) = all[index];
        let windows = vec![window("limit", 0.4, end, seconds)];
        let notices = feed.send_windows((HarnessKind::Codex, launch), CODEX, T0, windows);
        assert!(notices.is_empty());
    }
    feed
}

#[test]
fn a_missing_length_never_joins_a_known_one() {
    for names in orders(["a", "b", "c"]) {
        for order in orders([0, 1, 2]) {
            for end in [Some(RESET), None] {
                let [short, long, unknown] = names;
                let case = format!("{names:?} {order:?} {end:?}");
                let mut feed = two_lengths(names, order, end);
                if end.is_some() {
                    let mut due = feed.due(RESET);
                    due.retain(|notice| notice.windows.contains("limit"));
                    let told: BTreeSet<_> =
                        due.iter().map(|notice| notice.workspaces.clone()).collect();
                    assert_eq!(due.len(), 3, "{case}");
                    assert_eq!(told, names.map(|name| homes(&[name])).into());
                }
                let mut send = |launch: &str, at, seconds| {
                    let windows = vec![window("limit", 0.96, end, seconds)];
                    let launch = (HarnessKind::Codex, launch);
                    let notices = feed.send_windows(launch, CODEX, at, windows);
                    let told = notices.into_iter().map(|notice| notice.workspaces);
                    told.collect::<Vec<_>>()
                };
                let alone = |launch: &str| vec![homes(&[launch])];
                // Neither the level nor the time of one is used for another.
                assert_eq!(send(short, T0 + 9, Some(18_000)), alone(short), "{case}");
                assert_eq!(send(unknown, T0 + 5, None), alone(unknown), "{case}");
                assert_eq!(send(long, T0 + 3, Some(604_800)), alone(long), "{case}");
            }
        }
    }
}

const FIRST: u64 = RESET;
const BETWEEN: u64 = RESET + 4 * MINUTE;
const LAST: u64 = RESET + 8 * MINUTE;

impl Summary {
    /// Late enough for a period that starts with the last of these ends.
    fn limit(&mut self, launch: &str, at: u64, used: f64, end: Option<u64>) -> Vec<Notice> {
        let windows = vec![window("limit", used, end, Some(18_000))];
        self.send_windows(
            (HarnessKind::Codex, launch),
            CODEX,
            at + 10 * MINUTE,
            windows,
        )
    }

    fn link(&self, launch: &str) -> u64 {
        let mut accounts = self.tracker.accounts.iter();
        let account = accounts.find_map(|(quota, account)| match &quota.holder {
            Holder::Launch { launch_id, .. } if launch_id == launch => Some(account),
            _ => None,
        });
        account.unwrap().links["limit"]
    }
}

#[test]
fn an_agent_always_hears_about_its_own_reading() {
    for names in orders(["a", "b", "c"]) {
        let [first, last, third] = names;
        let mut feed = same_row(&names);
        assert!(feed.limit(first, T0, 0.96, Some(FIRST)).is_empty());
        assert!(feed.limit(last, T0, 0.96, Some(LAST)).is_empty());
        assert!(feed.limit(third, T0, 0.4, None).is_empty());
        assert!(feed.limit(first, T0 + 1, 0.96, None).is_empty());
        assert!(feed.limit(last, T0 + 1, 0.96, None).is_empty());
        // One row, but it's in either of two periods.
        let reached = feed.limit(third, T0 + 2, 0.96, None);
        assert_eq!(reached.len(), 1, "{names:?}");
        assert_eq!(reached[0].workspaces, homes(&[third]));
        assert!(feed.limit(third, T0 + 3, 0.97, None).is_empty());
        assert_ne!(feed.link(first), feed.link(last));
    }
}

#[test]
fn ends_that_are_too_far_apart_never_share_a_period() {
    for order in orders([("a", FIRST), ("b", BETWEEN), ("c", LAST)]) {
        for used in [0.4, 0.41] {
            let mut feed = same_row(&["a", "b", "c"]);
            for (launch, end) in order {
                // In one row, and also in separate ones.
                let used = if launch == "b" { used } else { 0.4 };
                assert!(feed.limit(launch, T0, used, Some(end)).is_empty());
            }
            assert_ne!(feed.link("a"), feed.link("c"), "{order:?}");
            for (launch, other, end) in [("a", "home-c", FIRST), ("c", "home-a", LAST)] {
                let reached = feed.limit(launch, T0 + 1, 0.96, Some(end));
                assert_eq!(reached.len(), 1, "{order:?}");
                assert!(!reached[0].workspaces.contains(other), "{order:?}");
            }
        }
    }
}

#[test]
fn whoever_is_told_is_also_who_is_silenced() {
    let start = || {
        let mut feed = same_row(&["a", "b", "c"]);
        feed.limit("a", T0, 0.4, Some(FIRST));
        feed.limit("b", T0, 0.4, Some(LAST));
        assert!(feed.limit("a", T0 + 1, 0.41, Some(BETWEEN)).is_empty());
        feed
    };
    // In a separate row, it could be in the period of either.
    let mut feed = start();
    feed.limit("c", T0 + 1, 0.42, Some(BETWEEN));
    let reached = feed.limit("c", T0 + 2, 0.96, Some(BETWEEN));
    assert_eq!(reached[0].workspaces, homes(&["c"]));
    let reached = feed.limit("a", T0 + 3, 0.97, Some(BETWEEN));
    assert_eq!(reached[0].workspaces, homes(&["a"]));

    // In the row of one of them, it's in that period.
    let mut feed = start();
    feed.limit("c", T0 + 1, 0.41, Some(BETWEEN));
    let reached = feed.limit("c", T0 + 2, 0.96, Some(BETWEEN));
    assert_eq!(reached[0].workspaces, homes(&["a", "c"]));
    assert!(feed.limit("a", T0 + 3, 0.97, Some(BETWEEN)).is_empty());
}

#[test]
fn joined_families_keep_periods_apart_that_do_not_fit() {
    for (launch, end) in [("a", FIRST), ("c", BETWEEN)] {
        let mut feed = Summary::default();
        // Two families. One has members at both ends of its period.
        feed.limit("b", T0, 0.4, Some(BETWEEN));
        feed.limit("d", T0, 0.4, Some(BETWEEN));
        feed.limit("d", T0 + 1, 0.4, Some(LAST));
        feed.limit(launch, T0, 0.5, Some(end));
        let (id, other) = (feed.family("b"), feed.family(launch));
        assert_ne!(id, other);
        feed.tracker.join(id, other);
        assert_eq!(feed.link("b"), feed.link("d"));
        let same = end == BETWEEN;
        assert_eq!(feed.link(launch) == feed.link("b"), same);
        // Joining didn't change what anyone was told.
        let mut due = feed.due(LAST);
        due.retain(|notice| notice.windows.contains("limit"));
        let told: Vec<_> = due.iter().flat_map(|notice| &notice.workspaces).collect();
        assert_eq!(due.len(), if same { 1 } else { 2 }, "{launch} {due:?}");
        assert_eq!(told.len(), 3);
        assert!(feed.limit("b", T0 + 5, 0.41, Some(BETWEEN)).is_empty());
        assert!(feed.due(LAST).is_empty());
    }
}

#[test]
fn rows_without_a_deadline_share_events_once_they_are_one() {
    let mut feed = Summary::default();
    feed.limit("a", T0, 0.4, None);
    feed.limit("b", T0, 0.41, None);
    assert_ne!(feed.family("a"), feed.family("b"));
    feed.limit("a", T0 + 1, 0.41, None);
    assert_eq!(feed.link("a"), feed.link("b"));
    let reached = feed.limit("a", T0 + 2, 0.96, None);
    assert_eq!(reached[0].workspaces, homes(&["a"]));
    // Nothing but the row tells that they're the same.
    assert_ne!(feed.link("a"), feed.link("b"));
    assert_eq!(feed.limit("b", T0 + 3, 0.6, None).len(), 1);
    assert!(feed.limit("b", T0 + 4, 0.96, None).is_empty());
    assert_eq!(feed.link("a"), feed.link("b"));
}

#[test]
fn a_member_with_a_rejected_reading_of_the_new_period_hears_about_it() {
    let mut feed = pair(0.4);
    let next = Some(RESET + 5 * HOUR);
    assert_eq!(feed.send(CODEX_A, CODEX, RESET + 9, 0.1, next).len(), 1);
    assert!(feed.send(CODEX_B, CODEX, RESET + 8, 0.1, next).is_empty());
    let reached = feed.send(CODEX_A, CODEX, RESET + 10, 0.96, next);
    assert_eq!(reached[0].workspaces, homes(&["a", "b"]));
}

/// Window, used fraction and scheduled end.
type Reading = (&'static str, f64, Option<u64>);

/// Reports in the order they're accepted: launch, minute of the measurement, readings, and
/// the workspaces that see an event for it.
type Reports = &'static [(
    &'static str,
    u64,
    &'static [Reading],
    &'static [&'static str],
)];

const X: &str = "limit";
const Y: &str = "other";
const NEXT: u64 = RESET + 5 * HOUR;

#[test]
fn each_report_is_only_told_where_its_period_is_used() {
    let scenarios: &[(&str, Reports)] = &[
        (
            "a current report with an older measurement still gets the next level",
            &[
                ("a", 10, &[(X, 0.4, Some(FIRST))], &[]),
                ("b", 10, &[(X, 0.4, Some(FIRST))], &[]),
                ("a", 11, &[(X, 0.41, Some(LAST))], &[]),
                ("b", 9, &[(X, 0.41, Some(LAST))], &[]),
                ("a", 12, &[(X, 0.96, Some(LAST))], &["a", "b"]),
                ("b", 13, &[(X, 0.96, Some(LAST))], &[]),
            ],
        ),
        (
            "an older measurement doesn't change the amounts",
            &[
                ("a", 10, &[(X, 0.4, Some(FIRST))], &[]),
                ("b", 10, &[(X, 0.4, Some(FIRST))], &[]),
                ("b", 9, &[(X, 0.96, Some(FIRST))], &[]),
                ("a", 11, &[(X, 0.96, Some(FIRST))], &["a", "b"]),
            ],
        ),
        (
            "a deadline that comes too early leaves the next period alone",
            &[
                ("a", 10, &[(X, 0.4, Some(FIRST))], &[]),
                ("b", 10, &[(X, 0.4, Some(FIRST))], &[]),
                ("a", 11, &[(X, 0.96, Some(NEXT))], &["a", "b"]),
                ("b", 12, &[(X, 0.96, Some(FIRST))], &[]),
                ("a", 301, &[(X, 0.1, Some(NEXT))], &["a", "b"]),
                ("b", 302, &[(X, 0.1, Some(NEXT))], &[]),
                ("a", 303, &[(X, 0.96, Some(NEXT))], &["a", "b"]),
                ("b", 304, &[(X, 0.96, Some(NEXT))], &[]),
            ],
        ),
        (
            "agents that become one row by another window share nothing of this one",
            &[
                ("a", 10, &[(X, 0.4, None)], &[]),
                ("b", 10, &[(X, 0.41, None)], &[]),
                ("a", 11, &[(X, 0.96, None)], &["a"]),
                ("a", 12, &[(Y, 0.4, None)], &[]),
                ("b", 12, &[(Y, 0.4, None)], &[]),
                ("b", 13, &[(X, 0.97, None)], &["b"]),
                ("a", 14, &[(X, 0.98, None)], &[]),
            ],
        ),
        (
            "one row with a single known deadline is in that period",
            &[
                ("a", 10, &[(X, 0.4, Some(FIRST))], &[]),
                ("b", 10, &[(X, 0.4, None)], &[]),
                ("a", 11, &[(X, 0.96, None)], &["a"]),
                ("b", 12, &[(X, 0.96, None)], &[]),
            ],
        ),
        (
            "a level from before the period is not in it, though the rows are equal now",
            &[
                ("b", 10, &[(X, 0.4, None)], &[]),
                ("b", 11, &[(X, 0.96, None)], &["b"]),
                ("b", 12, &[(X, 0.41, None)], &[]),
                ("a", 301, &[(X, 0.41, Some(NEXT))], &[]),
                ("a", 302, &[(X, 0.41, None)], &[]),
                ("a", 303, &[(X, 0.96, Some(NEXT))], &["a"]),
            ],
        ),
        (
            "nor when the rows are equal at that level",
            &[
                ("b", 10, &[(X, 0.4, None)], &[]),
                ("b", 11, &[(X, 0.96, None)], &["b"]),
                ("a", 301, &[(X, 0.4, Some(NEXT))], &[]),
                ("a", 302, &[(X, 0.96, None)], &["a"]),
            ],
        ),
        (
            "an agent that reports again in the period hears about it, without its old level",
            &[
                ("b", 10, &[(X, 0.4, None)], &[]),
                ("b", 11, &[(X, 0.96, None)], &["b"]),
                ("a", 301, &[(X, 0.41, Some(NEXT))], &[]),
                ("a", 302, &[(X, 0.41, None)], &[]),
                ("b", 302, &[(X, 0.41, None)], &[]),
                ("a", 303, &[(X, 0.96, Some(NEXT))], &["a", "b"]),
            ],
        ),
        (
            "with two known deadlines, nothing tells which",
            &[
                ("a", 10, &[(X, 0.96, Some(FIRST))], &[]),
                ("c", 10, &[(X, 0.96, Some(LAST))], &[]),
                ("b", 10, &[(X, 0.4, None)], &[]),
                ("a", 11, &[(X, 0.96, None)], &[]),
                ("c", 11, &[(X, 0.96, None)], &[]),
                ("b", 12, &[(X, 0.96, None)], &["b"]),
            ],
        ),
        (
            "an agent's own level counts once its row shows the period",
            &[
                ("a", 9, &[(Y, 0.4, None)], &[]),
                ("b", 9, &[(Y, 0.4, None)], &[]),
                ("c", 9, &[(Y, 0.4, None)], &[]),
                ("a", 10, &[(X, 0.4, Some(FIRST))], &[]),
                ("b", 10, &[(X, 0.4, Some(LAST))], &[]),
                ("c", 10, &[(X, 0.42, Some(BETWEEN))], &[]),
                ("c", 11, &[(X, 0.96, Some(BETWEEN))], &["c"]),
                ("a", 12, &[(X, 0.96, Some(BETWEEN))], &[]),
                ("c", 13, &[(X, 0.97, Some(BETWEEN))], &[]),
                ("b", 14, &[(X, 0.96, Some(LAST))], &["b"]),
            ],
        ),
    ];
    for (scenario, reports) in scenarios {
        let mut feed = Summary::default();
        for (launch, minute, readings, told) in *reports {
            let windows = readings
                .iter()
                .map(|(key, used, end)| window(key, *used, *end, Some(18_000)))
                .collect();
            let launch = (HarnessKind::Codex, *launch);
            let notices = feed.send_windows(launch, CODEX, T0 + minute * MINUTE, windows);
            let events = usize::from(!told.is_empty());
            assert_eq!(notices.len(), events, "{scenario}, minute {minute}");
            for notice in notices {
                assert_eq!(
                    notice.workspaces,
                    homes(told),
                    "{scenario}, minute {minute}"
                );
            }
        }
    }
}
