use super::super::monitor::{CiSource, Monitor, RemoteBranch, github};
use super::*;
use serde_json::{Value, json};

fn source(branch: &str) -> CiSource {
    CiSource {
        cwd: "/project".into(),
        generation: 0,
        repository: github::repository("https://github.com/fork/repo").unwrap(),
        sha: "local".into(),
        branch: Some(branch.into()),
        remote_branch: Some(RemoteBranch {
            remote: "origin".into(),
            name: branch.into(),
            tracking_sha: None,
        }),
    }
}

fn pr(state: &str) -> Value {
    json!({
        "number": 12, "title": "Fix [the] *build*", "state": state, "isDraft": false,
        "url": "https://github.com/Owner/Repo/pull/12", "updatedAt": "2026-10-13T12:00:00Z",
        "headRefOid": "head", "headRefName": "topic",
        "headRepository": {"nameWithOwner": "fork/repo"},
        "baseRefName": "main", "baseRefOid": "a".repeat(40),
        "repository": {"nameWithOwner": "Owner/Repo", "url": "https://github.com/Owner/Repo"}
    })
}

fn check(id: &str, status: &str, conclusion: Value) -> Value {
    json!({"__typename":"CheckRun","id":id,"name":"test","status":status,"conclusion":conclusion,
        "detailsUrl":"https://github.com/Owner/Repo/actions/runs/1/job/2"})
}

fn context(id: &str, state: &str) -> Value {
    json!({"__typename":"StatusContext","id":id,"context":"deploy","state":state,
        "targetUrl":"http://insecure.test/build"})
}

fn failed(id: &str) -> Value {
    check(id, "COMPLETED", json!("FAILURE"))
}

fn running(id: &str) -> Value {
    check(id, "IN_PROGRESS", Value::Null)
}

fn observed(open: Vec<Value>, checks: Vec<Value>) -> Value {
    json!({"data":{"r0":{
        "object":{"target":{"oid":"head","statusCheckRollup":{"contexts":{"nodes":checks,"pageInfo":{"hasNextPage":false}}}}},
        "b0":{"associatedPullRequests":{"nodes":open,"pageInfo":{"hasNextPage":false}}},
        "c0":{"nodes":[]}
    },"rateLimit":{"remaining":5000}}})
}

struct Observer {
    monitor: Monitor,
    source: CiSource,
}

impl Observer {
    fn new() -> Self {
        let source = source("topic");
        let mut monitor = Monitor::new();
        monitor.sync([source.clone()].into_iter());
        Self { monitor, source }
    }

    fn see(&mut self, value: Value) -> Vec<Transition> {
        self.monitor
            .finish_json_fixture(std::slice::from_ref(&self.source), value);
        let source = self.source.clone();
        self.monitor.settle(&source, true)
    }
}

#[test]
fn first_observation_is_silent_and_each_failed_attempt_is_reported_once() {
    let mut observer = Observer::new();
    assert!(
        observer
            .see(observed(vec![pr("OPEN")], vec![failed("old")]))
            .is_empty()
    );
    // A rerun is a new attempt with its own identity.
    let rerun = |check: Value| observed(vec![pr("OPEN")], vec![check]);
    assert!(observer.see(rerun(running("rerun"))).is_empty());
    let events = observer.see(rerun(failed("rerun")));
    let [transition] = events.as_slice() else {
        panic!("one failure")
    };
    assert_eq!(transition.event.kind, EVENT_CI_JOB_FAILED);
    assert_eq!(transition.event.id, "ci.job_failed:github.com:rerun");
    assert_eq!(transition.request.as_ref().unwrap().number(), 12);
    assert_eq!(
        transition.event.text,
        "**CI job failed:** [test](<https://github.com/Owner/Repo/actions/runs/1/job/2>)\n\n\
         [Owner/Repo#12 · Fix \\[the\\] \\*build\\*](<https://github.com/Owner/Repo/pull/12>)\n\n\
         Branch `topic` at `head`"
    );
    assert!(observer.see(rerun(failed("rerun"))).is_empty());
    // It both started and failed between two observations.
    assert_eq!(observer.see(rerun(failed("third"))).len(), 1);
}

#[test]
fn a_job_that_succeeds_is_reported_once_per_attempt() {
    let mut observer = Observer::new();
    let passed = |id: &str| check(id, "COMPLETED", json!("SUCCESS"));
    let see =
        |observer: &mut Observer, checks| -> Vec<_> {
            let events = observer.see(observed(vec![pr("OPEN")], checks));
            // Only a failure wakes the request's agents by itself.
            assert!(events.iter().all(|event| {
                event.request.is_some() == (event.event.kind == EVENT_CI_JOB_FAILED)
            }));
            events.into_iter().map(|event| event.event).collect()
        };
    assert!(see(&mut observer, vec![passed("baseline"), running("job")]).is_empty());
    let events = see(&mut observer, vec![passed("baseline"), passed("job")]);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, EVENT_CI_JOB_PASSED);
    assert_eq!(events[0].id, "ci.job_passed:github.com:job");
    assert!(
        events[0]
            .text
            .starts_with("**CI job passed:** [test](<https://")
    );
    assert!(see(&mut observer, vec![passed("job")]).is_empty());
    // Pushed over, then moved back.
    assert!(see(&mut observer, vec![running("next")]).is_empty());
    assert!(see(&mut observer, vec![passed("job"), running("next")]).is_empty());
    // It both started and passed between two observations, then failed when rerun.
    assert_eq!(
        see(&mut observer, vec![passed("job"), passed("quick")]).len(),
        1
    );
    let events = see(&mut observer, vec![failed("rerun")]);
    assert_eq!(events[0].kind, EVENT_CI_JOB_FAILED);

    // A partial result can't tell a new success from one it left out before.
    let mut partial = observed(vec![pr("OPEN")], vec![passed("unseen")]);
    partial["data"]["r0"]["object"]["target"]["statusCheckRollup"]["contexts"]["pageInfo"]["hasNextPage"] =
        json!(true);
    assert!(observer.see(partial).is_empty());
}

/// Matrix jobs can share a name and start and finish within the same second.
#[test]
fn identical_looking_jobs_are_each_reported_once_under_their_check_id() {
    let job = |id: &str| {
        let mut job = check(id, "COMPLETED", json!("SUCCESS"));
        job["detailsUrl"] = json!(format!(
            "https://github.com/owner/repo/actions/runs/7/job/{id}"
        ));
        job["startedAt"] = json!("2026-12-22T14:00:00Z");
        job["completedAt"] = json!("2026-12-22T14:01:00Z");
        job
    };
    let see = |observer: &mut Observer, checks| -> Vec<_> {
        observer
            .see(observed(vec![], checks))
            .into_iter()
            .map(|event| event.event.id)
            .collect()
    };
    let started = || {
        let mut observer = Observer::new();
        observer.see(observed(vec![], vec![running("a"), running("b")]));
        observer
    };
    let (a, b) = ("ci.job_passed:github.com:a", "ci.job_passed:github.com:b");
    // The second completion shows up later, listed before the first.
    let mut observer = started();
    assert_eq!(see(&mut observer, vec![job("a"), running("b")]), [a]);
    assert_eq!(see(&mut observer, vec![job("b"), job("a")]), [b]);
    assert!(see(&mut observer, vec![job("a"), job("b")]).is_empty());
    // Another checkout, or this one after a reset, names them the same way.
    let mut observer = started();
    assert_eq!(see(&mut observer, vec![running("a"), job("b")]), [b]);
    assert_eq!(see(&mut observer, vec![job("a"), job("b")]), [a]);
    // Neither check had been listed before.
    let mut observer = Observer::new();
    observer.see(observed(vec![], vec![]));
    assert_eq!(see(&mut observer, vec![job("a")]), [a]);
    assert_eq!(see(&mut observer, vec![job("b"), job("a")]), [b]);
    // GitHub can return an unchanged job of a partial rerun under a new ID. Nothing tells
    // it from a second job like the first, even once the first is gone.
    let c = "ci.job_passed:github.com:c";
    assert_eq!(see(&mut observer, vec![job("c")]), [c]);
    assert!(see(&mut observer, vec![job("c")]).is_empty());
    assert!(see(&mut observer, vec![job("a"), job("b"), job("c")]).is_empty());
}

#[test]
fn only_a_jobs_own_result_counts_and_reposted_statuses_do_not_repeat() {
    let mut observer = Observer::new();
    observer.see(observed(vec![], vec![]));
    for conclusion in [
        "CANCELLED",
        "SKIPPED",
        "NEUTRAL",
        "ACTION_REQUIRED",
        "STALE",
        "FUTURE_CONCLUSION",
    ] {
        assert!(
            observer
                .see(observed(
                    vec![],
                    vec![check(conclusion, "COMPLETED", json!(conclusion))]
                ))
                .is_empty(),
            "{conclusion}"
        );
    }
    let mut see = |id: &str, state: &str| {
        let events = observer.see(observed(vec![], vec![context(id, state)]));
        assert!(events.iter().all(|event| event.request.is_none()));
        events
            .into_iter()
            .map(|event| event.event.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(see("one", "FAILURE"), ["ci.job_failed:github.com:one"]);
    assert!(see("reposted", "FAILURE").is_empty());
    assert!(see("again", "PENDING").is_empty());
    assert_eq!(see("two", "SUCCESS"), ["ci.job_passed:github.com:two"]);
    assert!(see("reposted", "SUCCESS").is_empty());
    assert_eq!(see("three", "ERROR"), ["ci.job_failed:github.com:three"]);
}

#[test]
fn provider_failure_neither_reports_nor_moves_the_baseline() {
    let mut observer = Observer::new();
    observer.see(observed(vec![pr("OPEN")], vec![running("job")]));
    for error in [
        json!({"errors":[{"type":"RATE_LIMITED"}],"data":null}),
        json!({"errors":[{"type":"NOT_FOUND","path":["r0"]}],"data":{"r0":null}}),
    ] {
        assert!(observer.see(error).is_empty());
    }
    assert_eq!(
        observer
            .see(observed(vec![pr("OPEN")], vec![failed("job")]))
            .len(),
        1
    );
}

#[test]
fn truncated_results_do_not_mistake_unseen_failures_for_new_ones() {
    let mut observer = Observer::new();
    let mut truncated = observed(vec![], vec![running("known")]);
    truncated["data"]["r0"]["object"]["target"]["statusCheckRollup"]["contexts"]["pageInfo"]["hasNextPage"] =
        json!(true);
    observer.see(truncated);
    let events = observer.see(observed(vec![], vec![failed("known"), failed("unseen")]));
    let ids: Vec<_> = events.iter().map(|item| item.event.id.as_str()).collect();
    assert_eq!(ids, ["ci.job_failed:github.com:known"]);
}

/// The merged request is in another repository and its head branch is gone, so only the
/// exact lookup can still see it.
#[test]
fn merge_with_deleted_fork_branch_is_seen_by_exact_number_once() {
    let mut observer = Observer::new();
    observer.see(observed(vec![pr("OPEN")], vec![]));
    let gone = |state: &str| {
        json!({"data":{
            "r0":{"object":null,"b0":null,"c0":{"nodes":[]}},
            "p0":{"pullRequest":{"number":12,"state":state,"isDraft":false,
                "repository":{"nameWithOwner":"owner/repo"}}},
            "rateLimit":{"remaining":5000}
        }})
    };
    let events = observer.see(gone("MERGED"));
    let [transition] = events.as_slice() else {
        panic!("one merge")
    };
    assert_eq!(transition.event.kind, EVENT_PULL_REQUEST_MERGED);
    assert_eq!(
        transition.event.id,
        "pull_request.merged:github.com/owner/repo#12"
    );
    // Its deleted branch still routes to the agents that worked on it.
    assert_eq!(
        observer.monitor.tracks().request(&observer.source),
        transition.request.as_ref()
    );
    // Nothing the reply left out is claimed.
    assert_eq!(
        transition.event.text,
        "**Pull request merged**\n\nOwner/Repo#12"
    );
    assert!(
        observer
            .monitor
            .tracks()
            .open_request(&observer.source)
            .is_none()
    );
    assert!(observer.see(gone("MERGED")).is_empty());
}

#[test]
fn closing_a_request_or_failing_its_lookup_is_not_a_merge() {
    let mut observer = Observer::new();
    observer.see(observed(vec![pr("OPEN")], vec![]));
    let mut lookup_failed = observed(vec![], vec![]);
    lookup_failed["errors"] = json!([{"type":"NOT_FOUND","path":["p0","pullRequest"]}]);
    assert!(observer.see(lookup_failed).is_empty());
    assert!(
        observer
            .monitor
            .tracks()
            .open_request(&observer.source)
            .is_some()
    );
    let mut closed = observed(vec![], vec![]);
    closed["data"]["p0"] = json!({"pullRequest":{"number":12,"state":"CLOSED","isDraft":false,
        "repository":{"nameWithOwner":"Owner/Repo"}}});
    // Without a date, this closure couldn't be told from an earlier one.
    assert!(observer.see(closed).is_empty());
}

#[test]
fn each_closure_without_a_merge_is_reported_once_by_the_exact_lookup() {
    let mut observer = Observer::new();
    observer.see(observed(vec![pr("OPEN")], vec![]));
    let closed = |at: Option<&str>| {
        let mut value = observed(vec![], vec![]);
        value["data"]["r0"]["c0"]["nodes"] = json!([pr("CLOSED")]);
        if let Some(at) = at {
            value["data"]["p0"] = json!({"pullRequest":{"number":12,"state":"CLOSED",
                "isDraft":false,"closedAt":at,"title":"Fix","url":"https://github.com/Owner/Repo/pull/12",
                "repository":{"nameWithOwner":"Owner/Repo"}}});
        }
        value
    };
    // Neither the branch lookup nor an undated closure uses up the transition.
    assert!(observer.see(closed(None)).is_empty());
    let mut undated = closed(Some(""));
    undated["data"]["p0"]["pullRequest"]["closedAt"] = Value::Null;
    assert!(observer.see(undated).is_empty());
    let events = observer.see(closed(Some("2026-12-22T14:00:00Z")));
    let [first] = events.as_slice() else {
        panic!("one closure")
    };
    assert_eq!(first.event.kind, EVENT_PULL_REQUEST_CLOSED);
    assert_eq!(first.request.as_ref().unwrap().number(), 12);
    assert_eq!(
        first.event.text,
        "**Pull request closed without merging**\n\n\
         [Owner/Repo#12 · Fix](<https://github.com/Owner/Repo/pull/12>)"
    );
    assert!(
        observer
            .see(closed(Some("2026-12-22T14:00:00Z")))
            .is_empty()
    );
    // Reopened, then closed again.
    assert!(observer.see(observed(vec![pr("OPEN")], vec![])).is_empty());
    let events = observer.see(closed(Some("2026-12-22T15:00:00Z")));
    assert_eq!(events.len(), 1);
    assert_ne!(events[0].event.id, first.event.id);
}

#[test]
fn finished_checks_are_summed_up_once_no_workflow_can_add_more() {
    let ended = |id: &str, conclusion: &str| check(id, "COMPLETED", json!(conclusion));
    let see = |observer: &mut Observer, checks: Vec<Value>, suites: Value| -> Vec<_> {
        let mut value = observed(vec![pr("OPEN")], checks);
        value["data"]["r0"]["object"]["target"]["checkSuites"] =
            json!({"nodes":suites,"pageInfo":{"hasNextPage":false}});
        observer
            .see(value)
            .into_iter()
            .filter(|event| event.event.kind == EVENT_CI_FINISHED)
            .collect()
    };
    let suite = |status: &str, runs: u64| json!({"status":status,"checkRuns":{"totalCount":runs}});
    // An installed app that never reports doesn't hold it up.
    let done = || json!([suite("COMPLETED", 3), suite("QUEUED", 0)]);
    let busy = || json!([suite("IN_PROGRESS", 3)]);
    let mut observer = Observer::new();
    assert!(see(&mut observer, vec![ended("old", "SUCCESS")], done()).is_empty());
    assert!(
        see(
            &mut observer,
            vec![ended("1", "SUCCESS"), running("2")],
            busy()
        )
        .is_empty()
    );
    let all = || {
        vec![
            ended("1", "SUCCESS"),
            ended("2", "SUCCESS"),
            ended("3", "FAILURE"),
            ended("4", "SKIPPED"),
        ]
    };
    // A dependent job may not have a check yet.
    assert!(see(&mut observer, all(), busy()).is_empty());
    let events = see(&mut observer, all(), done());
    let [first] = events.as_slice() else {
        panic!("one summary")
    };
    assert_eq!(first.request.as_ref().unwrap().number(), 12);
    assert_eq!(
        first.event.text,
        "**CI finished:** 2 passed, 1 failed, 1 skipped\n\n\
         [Owner/Repo#12 · Fix \\[the\\] \\*build\\*](<https://github.com/Owner/Repo/pull/12>)\n\n\
         Branch `topic` at `head`"
    );
    assert!(see(&mut observer, all(), done()).is_empty());
    // A rerun finishes again.
    let rerun = |job| vec![ended("1", "SUCCESS"), ended("2", "SUCCESS"), job];
    assert!(see(&mut observer, rerun(running("5")), busy()).is_empty());
    let events = see(&mut observer, rerun(ended("5", "SUCCESS")), done());
    assert_eq!(events.len(), 1);
    assert_ne!(events[0].event.id, first.event.id);
    // The first results come back with an old commit.
    assert!(see(&mut observer, all(), done()).is_empty());

    // Unknown workflows, partial results and awaited approvals aren't finished.
    let next = || vec![ended("6", "SUCCESS")];
    assert!(see(&mut observer, next(), Value::Null).is_empty());
    assert!(see(&mut observer, vec![ended("7", "ACTION_REQUIRED")], done()).is_empty());
    assert_eq!(see(&mut observer, next(), done()).len(), 1);
    let mut partial = observed(vec![pr("OPEN")], vec![ended("8", "SUCCESS")]);
    let commit = &mut partial["data"]["r0"]["object"]["target"];
    commit["checkSuites"] = json!({"nodes":done(),"pageInfo":{"hasNextPage":false}});
    commit["statusCheckRollup"]["contexts"]["pageInfo"]["hasNextPage"] = json!(true);
    assert!(observer.see(partial).is_empty());
}

#[test]
fn already_merged_request_and_new_credentials_start_silent() {
    let mut observer = Observer::new();
    let mut merged = observed(vec![], vec![]);
    merged["data"]["r0"]["c0"]["nodes"] = json!([pr("MERGED")]);
    assert!(observer.see(merged.clone()).is_empty());

    let mut observer = Observer::new();
    observer.see(observed(vec![pr("OPEN")], vec![running("job")]));
    observer.monitor.retire_auth();
    observer.monitor.sync([observer.source.clone()].into_iter());
    merged["data"]["r0"]["object"]["target"]["statusCheckRollup"]["contexts"]["nodes"] =
        json!([failed("job")]);
    assert!(observer.see(merged).is_empty());
}

#[test]
fn baseline_survives_a_short_unsubscription_only() {
    let source = source("topic");
    let snapshot = {
        let mut observer = Observer::new();
        observer.see(observed(vec![], vec![]));
        observer.monitor.snapshot(&source).unwrap()
    };
    let mut tracks = Tracks::default();
    tracks.observe(
        &source,
        Observation::new(Some(&snapshot), Evidence::default()),
    );
    let start = Instant::now();
    let mut retained = |after| {
        tracks.retain(std::iter::empty(), start + after);
        tracks.tracks.len()
    };
    assert_eq!(retained(Duration::ZERO), 1);
    assert_eq!(retained(UNSUBSCRIBED_GRACE / 2), 1);
    assert_eq!(retained(UNSUBSCRIBED_GRACE), 0);

    // Nothing may sync while a pane stays elsewhere, so returning late also expires it.
    tracks.observe(
        &source,
        Observation::new(Some(&snapshot), Evidence::default()),
    );
    tracks.retain(std::iter::empty(), start);
    tracks.retain([&source].into_iter(), start + UNSUBSCRIBED_GRACE);
    assert!(tracks.tracks.is_empty());
}

#[test]
fn moving_a_branch_back_does_not_report_its_known_failure() {
    let mut observer = Observer::new();
    observer.see(observed(vec![], vec![failed("baseline")]));
    observer.see(
        json!({"data":{"r0":{"object":null,"b0":null,"c0":{"nodes":[]}},
        "rateLimit":{"remaining":5000}}}),
    );
    assert!(
        observer
            .see(observed(vec![], vec![failed("baseline")]))
            .is_empty()
    );
    assert!(
        observer
            .see(observed(vec![], vec![running("next")]))
            .is_empty()
    );
    assert!(
        observer
            .see(observed(vec![], vec![failed("baseline")]))
            .is_empty()
    );
}

#[test]
fn merge_is_seen_when_the_head_repository_is_gone() {
    let mut observer = Observer::new();
    observer.see(observed(vec![pr("OPEN")], vec![running("job")]));
    let events = observer.see(json!({
        "errors":[{"type":"NOT_FOUND","path":["r0"]}],
        "data":{"r0":null,"p0":{"pullRequest":{"number":12,"state":"MERGED","isDraft":false,
            "repository":{"nameWithOwner":"Owner/Repo"}}},"rateLimit":{"remaining":5000}}
    }));
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].event.kind, EVENT_PULL_REQUEST_MERGED);
}

#[test]
fn merged_request_is_described_by_the_reply_that_showed_the_merge() {
    let mut observer = Observer::new();
    observer.see(observed(vec![pr("OPEN")], vec![]));
    let mut merged = observed(vec![], vec![]);
    merged["data"]["p0"] = json!({"pullRequest":{"number":12,"state":"MERGED","isDraft":false,
        "title":"Renamed","url":"https://github.com/Owner/Repo/pull/12","baseRefName":"release",
        "repository":{"nameWithOwner":"Owner/Repo"}}});
    assert_eq!(
        observer.see(merged)[0].event.text,
        "**Pull request merged** into `release`\n\n\
         [Owner/Repo#12 · Renamed](<https://github.com/Owner/Repo/pull/12>)"
    );
}

#[test]
fn reusing_a_branch_unties_its_agents_from_the_merged_request() {
    let mut observer = Observer::new();
    observer.see(observed(vec![pr("OPEN")], vec![]));
    let mut replacement = pr("OPEN");
    replacement["number"] = json!(13);
    let mut reused = observed(vec![replacement], vec![]);
    reused["data"]["p0"] = json!({"pullRequest":{"number":12,"state":"MERGED","isDraft":false,
        "repository":{"nameWithOwner":"Owner/Repo"}}});
    let events = observer.see(reused);
    assert_eq!(events.len(), 1);
    let merged = events[0].request.as_ref().unwrap();
    assert_eq!(merged.number(), 12);
    let current = observer.monitor.tracks().request(&observer.source).unwrap();
    assert_eq!(current.number(), 13);
    assert!(!current.matches(merged));
}

#[test]
fn a_check_missing_from_a_partial_result_can_still_fail_later() {
    let partial = |checks| {
        let mut value = observed(vec![], checks);
        value["data"]["r0"]["object"]["target"]["statusCheckRollup"]["contexts"]["pageInfo"]["hasNextPage"] =
            json!(true);
        value
    };
    let mut observer = Observer::new();
    observer.see(observed(vec![], vec![running("job"), failed("old")]));
    assert!(observer.see(partial(vec![running("other")])).is_empty());
    let events = observer.see(partial(vec![
        failed("job"),
        failed("old"),
        failed("unseen"),
    ]));
    let ids: Vec<_> = events.iter().map(|item| item.event.id.as_str()).collect();
    assert_eq!(ids, ["ci.job_failed:github.com:job"]);
}

#[test]
fn a_missing_commit_is_not_a_complete_first_observation() {
    let mut observer = Observer::new();
    observer.see(
        json!({"data":{"r0":{"object":null,"b0":null,"c0":{"nodes":[]}},
        "rateLimit":{"remaining":5000}}}),
    );
    assert!(
        observer
            .see(observed(vec![], vec![failed("already failed")]))
            .is_empty()
    );
    assert_eq!(
        observer.see(observed(vec![], vec![failed("rerun")])).len(),
        1
    );
}

#[test]
fn event_links_are_complete_or_absent() {
    let base = "https://ci.example.test/";
    let long = format!("{base}{}", "a".repeat(1000));
    let too_long = format!("{base}{}", "a".repeat(MAX_EVENT_URL_BYTES));
    for (url, expected) in [
        (long.as_str(), Some(long.as_str())),
        (&too_long, None),
        ("https://user:secret@ci.example.test/1", None),
        ("https://ci.example.test/\u{202e}1", None),
        ("https://ci.example.test/>1", None),
    ] {
        let mut observer = Observer::new();
        observer.see(observed(vec![], vec![running("job")]));
        let mut check = failed("job");
        check["detailsUrl"] = json!(url);
        let event = &observer.see(observed(vec![], vec![check]))[0].event;
        assert_eq!(event.url.as_deref(), expected);
        assert_eq!(
            event.text.lines().next().unwrap(),
            expected.map_or_else(
                || "**CI job failed:** test".to_owned(),
                |url| format!("**CI job failed:** [test](<{url}>)")
            )
        );
    }
}

#[test]
fn an_inactive_replacement_unties_the_branch_but_an_older_request_does_not() {
    for (number, state, tied) in [
        (13, "MERGED", 13),
        (13, "CLOSED", 13),
        (7, "MERGED", 12),
        (7, "CLOSED", 12),
    ] {
        let mut observer = Observer::new();
        observer.see(observed(vec![pr("OPEN")], vec![]));
        let mut other = pr(state);
        other["number"] = json!(number);
        let mut reused = observed(vec![], vec![]);
        reused["data"]["r0"]["c0"]["nodes"] = json!([other]);
        reused["data"]["p0"] = json!({"pullRequest":{"number":12,"state":"MERGED","isDraft":false,
            "repository":{"nameWithOwner":"Owner/Repo"}}});
        let events = observer.see(reused);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].request.as_ref().unwrap().number(), 12);
        let current = observer.monitor.tracks().request(&observer.source).unwrap();
        assert_eq!(current.number(), tied, "{number} {state}");
    }
}

/// The fork's own closed request and the upstream one share the same head commit.
#[test]
fn a_forks_closed_request_does_not_untie_the_merged_upstream_one() {
    for number in [3, 40] {
        let mut observer = Observer::new();
        observer.see(observed(vec![pr("OPEN")], vec![]));
        let mut own = pr("CLOSED");
        own["number"] = json!(number);
        own["url"] = json!(format!("https://github.com/fork/repo/pull/{number}"));
        own["repository"] =
            json!({"nameWithOwner":"fork/repo","url":"https://github.com/fork/repo"});
        let mut merged = observed(vec![], vec![]);
        merged["data"]["r0"]["c0"]["nodes"] = json!([own]);
        merged["data"]["p0"] = json!({"pullRequest":{"number":12,"state":"MERGED","isDraft":false,
            "repository":{"nameWithOwner":"owner/repo"}}});
        let events = observer.see(merged);
        assert_eq!(events.len(), 1);
        let current = observer.monitor.tracks().request(&observer.source).unwrap();
        assert!(current.matches(events[0].request.as_ref().unwrap()));
    }
}

#[test]
fn rendered_links_open_the_exact_provider_url() {
    use pulldown_cmark::{Event, Parser, Tag};
    for url in [
        "https://ci.example.test/?a=1&b=2",
        "https://ci.example.test/?a=1&amp;b=2",
        "https://ci.example.test/?a=1&lt;b&#62;c&#x3E;",
        "https://ci.example.test/?a=&&amp;&amp;amp;&unknown;",
        "https://ci.example.test?a=1&copy=2;3#x&y",
    ] {
        let mut observer = Observer::new();
        observer.see(observed(vec![], vec![running("job")]));
        let mut check = failed("job");
        check["detailsUrl"] = json!(url);
        let event = &observer.see(observed(vec![], vec![check]))[0].event;
        assert_eq!(event.url.as_deref(), Some(url));
        let rendered = Parser::new(&event.text).find_map(|part| match part {
            Event::Start(Tag::Link { dest_url, .. }) => Some(dest_url.into_string()),
            _ => None,
        });
        assert_eq!(rendered.as_deref(), Some(url));
    }
}
