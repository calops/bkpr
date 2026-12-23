use super::*;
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
        assert!(feed.0.is_current(advisory));
        feed.at(RESET + 2 * MINUTE, used, deadline);
        assert_eq!(feed.0.is_current(advisory), current, "{used} {deadline:?}");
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
    assert!(feed.0.is_current(advisory));
    let received = impossible + 2 * MINUTE;
    assert_eq!(
        send(&mut feed, received, Some(impossible), Some(18_000)),
        []
    );
    assert!(!feed.0.is_current(advisory));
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

    fn publish(&mut self, source: UsageSource) -> Vec<Notice> {
        let prepared = Service::prepare(source).unwrap();
        let source = prepared.source();
        let replaced = self.service.publish(prepared).unwrap();
        self.tracker.observe(&source, Some("home"));
        let update = RowUpdate::new(&self.service, &source, replaced.source());
        self.tracker.queue_update(update);
        while let Some(update) = self.tracker.next_update() {
            // One workspace per launch.
            let sources = update.revision.sources.iter();
            let workspaces = sources
                .map(|source| (source.pane_id.clone(), format!("home-{}", source.launch_id)))
                .collect();
            let rows = update.rows(&workspaces);
            self.tracker.observe_rows(&rows);
        }
        std::mem::take(&mut self.tracker.pending)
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
    assert!(feed.tracker.is_current(advisory));
    let next = Some(RESET + 5 * HOUR);
    let confirmed = feed.send(CODEX_B, CODEX, RESET + HOUR, 0.1, next);
    assert_eq!(confirmed.len(), 1);
    assert_eq!(confirmed[0].audience, Audience::Reset(vec![advisory]));
    assert!(!feed.tracker.is_current(advisory));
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
