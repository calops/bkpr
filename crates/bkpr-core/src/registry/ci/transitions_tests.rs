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
        self.monitor.take_transitions()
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
fn only_job_failures_count_and_reposted_statuses_do_not_repeat() {
    let mut observer = Observer::new();
    observer.see(observed(vec![], vec![]));
    for conclusion in [
        "CANCELLED",
        "SKIPPED",
        "ACTION_REQUIRED",
        "STALE",
        "SUCCESS",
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
    let events = observer.see(observed(vec![], vec![context("one", "FAILURE")]));
    assert_eq!(events.len(), 1);
    assert!(events[0].request.is_none(), "no pull request means no wake");
    assert_eq!(events[0].event.url, None);
    assert!(
        observer
            .see(observed(vec![], vec![context("reposted", "FAILURE")]))
            .is_empty()
    );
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
    assert!(
        observer
            .monitor
            .tracks()
            .tied_to(&observer.source, transition.request.as_ref().unwrap())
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
    assert!(observer.see(closed).is_empty());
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
    tracks.observe(&source, &snapshot, &Evidence::default());
    let start = Instant::now();
    let mut retained = |after| {
        tracks.retain(std::iter::empty(), start + after);
        tracks.tracks.len()
    };
    assert_eq!(retained(Duration::ZERO), 1);
    assert_eq!(retained(UNSUBSCRIBED_GRACE / 2), 1);
    assert_eq!(retained(UNSUBSCRIBED_GRACE), 0);

    // Nothing may sync while a pane stays elsewhere, so returning late also expires it.
    tracks.observe(&source, &snapshot, &Evidence::default());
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
