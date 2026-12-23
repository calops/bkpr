//! One-shot forge transitions derived from successive successful observations.
//!
//! The first observation of a target is a silent baseline. Provider failures never
//! reach this module, so an outage can neither look like a failed job nor move a baseline.
use super::monitor::{CiSource, github::MAX_TEXT_CHARS};
use crate::channels::NewEvent;
use bkpr_protocol::channels::{
    EVENT_CI_FINISHED, EVENT_CI_JOB_FAILED, EVENT_CI_JOB_PASSED, EVENT_PULL_REQUEST_CLOSED,
    EVENT_PULL_REQUEST_MERGED, MAX_EVENT_URL_BYTES,
};
use bkpr_protocol::{ChangeRequest, ChangeRequestState, CiSnapshot, ForgeRepository};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::PathBuf,
    time::{Duration, Instant},
};

/// Keep a baseline across rediscovery, a branch round trip or an agent restart.
const UNSUBSCRIBED_GRACE: Duration = Duration::from_secs(300);
/// Finished attempts remembered after they leave a target's latest result.
const MAX_PAST_OUTCOMES: usize = 1024;
/// Check slots remembered for one target while the provider returns only part of them.
const MAX_KNOWN_CHECKS: usize = 1024;
/// Finished check sets remembered for one target.
const MAX_PAST_SUMMARIES: usize = 64;
const MAX_LABEL_CHARS: usize = 200;

/// Remote ref or detached commit observed with one directory's credentials.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Target {
    cwd: PathBuf,
    repository: ForgeRepository,
    revision: String,
}

impl Target {
    pub(super) fn of(source: &CiSource) -> Self {
        Self {
            cwd: source.cwd.clone(),
            repository: source.repository.clone(),
            revision: source.remote_branch.as_ref().map_or_else(
                || source.sha.clone(),
                |branch| format!("refs/heads/{}", branch.name),
            ),
        }
    }

    pub(super) fn observes(&self, source: &CiSource) -> bool {
        *self == Self::of(source)
    }
}

/// Exact pull request identity in the repository that received it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct RequestKey {
    repository: ForgeRepository,
    number: u64,
}

impl RequestKey {
    #[cfg(test)]
    pub(super) fn for_test(number: u64) -> Self {
        Self {
            repository: super::monitor::github::repository("https://github.com/owner/repo")
                .unwrap(),
            number,
        }
    }

    pub(super) fn repository(&self) -> &ForgeRepository {
        &self.repository
    }

    pub(super) fn number(&self) -> u64 {
        self.number
    }

    pub(super) fn matches(&self, other: &Self) -> bool {
        self.number == other.number && self.same_repository(other)
    }

    /// GitHub repository paths are case-insensitive.
    fn same_repository(&self, other: &Self) -> bool {
        self.repository.provider == other.repository.provider
            && self.repository.host == other.repository.host
            && self
                .repository
                .path
                .eq_ignore_ascii_case(&other.repository.path)
    }
}

/// Lifecycle returned for the exact request number that was asked for.
#[derive(Clone, Debug)]
pub(super) struct RequestEvidence {
    pub(super) path: String,
    pub(super) number: u64,
    pub(super) state: ChangeRequestState,
    pub(super) title: Option<String>,
    pub(super) url: Option<String>,
    pub(super) base: Option<String>,
    /// When it was last closed. Tells apart the closures of a reopened request.
    pub(super) closed_at: Option<String>,
}

/// How a finished check counts in its commit's summary.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Conclusion {
    Passed,
    Failed,
    Cancelled,
    Skipped,
    Other,
}

/// How a job ended by itself. Cancelled, skipped, neutral, stale and approval-gated
/// checks have no such result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum JobResult {
    Passed,
    Failed,
}

/// One finished attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Outcome {
    pub(super) attempt: String,
    pub(super) result: JobResult,
}

/// One returned check with the identities the presentation snapshot omits.
#[derive(Clone, Debug)]
pub(super) struct CheckEvidence {
    /// What occupies the same slot across observations: a run, or a status context.
    pub(super) slot: String,
    /// Identity of the event this result would record.
    pub(super) id: String,
    pub(super) name: String,
    pub(super) url: Option<String>,
    pub(super) outcome: Option<Outcome>,
    /// Absent while the check can still change by itself.
    pub(super) conclusion: Option<Conclusion>,
}

/// Whether the workflows on a commit can still add checks, as far as the provider tells.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Runs {
    /// Missing or partial data that shows neither.
    #[default]
    Unknown,
    Active,
    Finished,
}

/// Provider facts used only to recognize transitions, never published as metadata.
#[derive(Clone, Debug, Default)]
pub(super) struct Evidence {
    pub(super) request: Option<RequestEvidence>,
    pub(super) checks: Vec<CheckEvidence>,
    pub(super) runs: Runs,
}

/// Every check of a commit, all of them finished.
struct Summary {
    /// Identity of this exact set of results.
    id: String,
    counts: BTreeMap<Conclusion, usize>,
}

impl Evidence {
    /// Nothing unless the provider returned every check and none can still change.
    fn summary(&self, commit: &ObservedCommit) -> Option<Summary> {
        if commit.missing
            || commit.truncated
            || self.runs != Runs::Finished
            || self.checks.is_empty()
        {
            return None;
        }
        let mut counts = BTreeMap::new();
        let mut results = Vec::with_capacity(self.checks.len());
        for check in &self.checks {
            let conclusion = check.conclusion?;
            *counts.entry(conclusion).or_default() += 1;
            results.push(format!("{conclusion:?}:{}", check.slot));
        }
        results.sort_unstable();
        let mut digest = Sha256::new();
        digest.update(commit.head.as_bytes());
        for result in &results {
            digest.update([0]);
            digest.update(result.as_bytes());
        }
        Some(Summary {
            id: format!("{:x}", digest.finalize()),
            counts,
        })
    }
}

/// One provider result reduced to what transitions compare.
pub(super) struct Observation {
    request: Option<TrackedRequest>,
    evidence: Evidence,
    /// Absent when the head repository failed and only request lifecycle is usable.
    commit: Option<ObservedCommit>,
}

struct ObservedCommit {
    head: String,
    missing: bool,
    truncated: bool,
}

impl Observation {
    pub(super) fn new(snapshot: Option<&CiSnapshot>, evidence: Evidence) -> Self {
        Self {
            request: snapshot
                .and_then(|snapshot| snapshot.change_request.as_ref())
                .and_then(TrackedRequest::new),
            evidence,
            commit: snapshot.map(|snapshot| ObservedCommit {
                head: snapshot.head_sha.clone(),
                missing: snapshot.commit_missing,
                truncated: snapshot.truncated,
            }),
        }
    }
}

#[derive(Clone)]
struct TrackedRequest {
    key: RequestKey,
    details: Details,
    state: ChangeRequestState,
}

/// What one provider reply said about a request. Unknown parts are left out of events.
#[derive(Clone)]
struct Details {
    title: Option<String>,
    url: Option<String>,
    base: Option<String>,
}

impl TrackedRequest {
    fn new(request: &ChangeRequest) -> Option<Self> {
        let base = request.base.as_ref()?;
        Some(Self {
            key: RequestKey {
                repository: base.repository.clone(),
                number: request.number,
            },
            details: Details {
                title: Some(request.title.clone()),
                // Snapshot text may be cut short, which would link elsewhere.
                url: (request.url.chars().count() < MAX_TEXT_CHARS).then(|| request.url.clone()),
                base: Some(base.branch.clone()),
            },
            state: request.state,
        })
    }

    fn open(&self) -> bool {
        matches!(
            self.state,
            ChangeRequestState::Open | ChangeRequestState::Draft
        )
    }

    fn link(&self) -> String {
        let mut label = format!("{}#{}", self.key.repository.path, self.key.number);
        if let Some(title) = &self.details.title {
            label.push_str(" · ");
            label.push_str(title);
        }
        link(&label, self.details.url.as_deref().and_then(safe_url))
    }
}

struct Track {
    /// Provider commit the checks belong to.
    head: String,
    checks: BTreeMap<String, Option<Outcome>>,
    /// Known results no longer returned, such as those of a commit pushed over. Seeing
    /// one again after the branch moves back is not a new result.
    past: VecDeque<Outcome>,
    /// Finished check sets already seen, including those of the first observation.
    summaries: VecDeque<String>,
    /// Every check was returned, so an unknown slot in the next result is new.
    complete: bool,
    request: Option<TrackedRequest>,
    unsubscribed: Option<Instant>,
}

/// A transition not yet recorded in any workspace.
pub(super) struct Transition {
    /// Pull request whose agents the event concerns. Without one it wakes nobody.
    pub(super) request: Option<RequestKey>,
    pub(super) event: NewEvent,
}

#[derive(Default)]
pub(super) struct Tracks {
    tracks: BTreeMap<Target, Track>,
    pending: Vec<Transition>,
}

impl Track {
    fn remember(&mut self, outcome: Outcome) {
        remember(&mut self.past, outcome, MAX_PAST_OUTCOMES);
    }
}

/// Keep the latest distinct values, and tell whether this one is new.
fn remember<T: PartialEq>(past: &mut VecDeque<T>, value: T, limit: usize) -> bool {
    if past.contains(&value) {
        return false;
    }
    if past.len() == limit {
        past.pop_front();
    }
    past.push_back(value);
    true
}

impl Tracks {
    /// Forget baselines whose targets lost every subscriber for longer than the grace.
    pub(super) fn retain<'a>(
        &mut self,
        subscribed: impl Iterator<Item = &'a CiSource>,
        now: Instant,
    ) {
        if self.tracks.is_empty() {
            return;
        }
        let subscribed: BTreeSet<_> = subscribed.map(Target::of).collect();
        self.tracks.retain(|target, track| {
            // Checked for returning targets too: nothing may have run this meanwhile.
            if track
                .unsubscribed
                .is_some_and(|since| now.duration_since(since) >= UNSUBSCRIBED_GRACE)
            {
                return false;
            }
            if subscribed.contains(target) {
                track.unsubscribed = None;
            } else {
                track.unsubscribed.get_or_insert(now);
            }
            true
        });
    }

    /// Credentials changed: nothing observed before is comparable with what follows.
    pub(super) fn clear(&mut self) {
        self.tracks.clear();
        self.pending.clear();
    }

    pub(super) fn take(&mut self) -> Vec<Transition> {
        std::mem::take(&mut self.pending)
    }

    /// Request to look up by number, because branch lookups lose it once it merges.
    pub(super) fn open_request(&self, source: &CiSource) -> Option<&RequestKey> {
        let request = self.tracks.get(&Target::of(source))?.request.as_ref()?;
        request.open().then_some(&request.key)
    }

    /// Directories whose credentials produced a retained baseline.
    pub(super) fn directories(&self) -> impl Iterator<Item = &PathBuf> {
        self.tracks.keys().map(|target| &target.cwd)
    }

    /// The one request the last observation tied this source to, even after it merged.
    pub(super) fn request(&self, source: &CiSource) -> Option<&RequestKey> {
        let request = self.tracks.get(&Target::of(source))?.request.as_ref()?;
        Some(&request.key)
    }

    fn observe_request(
        &mut self,
        target: &Target,
        current: Option<&TrackedRequest>,
        evidence: &Evidence,
    ) {
        let Some(tracked) = self
            .tracks
            .get_mut(target)
            .and_then(|track| track.request.as_mut())
            .filter(|request| request.open())
        else {
            return;
        };
        // Only a dated closure can be told from an earlier one of a reopened request.
        // Without its date, the request stays open here until a later reply has it.
        let exact = evidence.request.as_ref().filter(|exact| {
            (exact.state != ChangeRequestState::Closed || exact.closed_at.is_some())
                && exact.number == tracked.key.number
                && exact
                    .path
                    .eq_ignore_ascii_case(&tracked.key.repository.path)
        });
        let current = current.filter(|current| current.key.matches(&tracked.key));
        // Describe the change with the reply that showed it: a request can be retargeted
        // or renamed just before it merges.
        if let Some(exact) = exact {
            tracked.state = exact.state;
            tracked.details = Details {
                title: exact.title.clone(),
                url: exact.url.clone(),
                base: exact.base.clone(),
            };
        } else if let Some(current) =
            current.filter(|current| current.state != ChangeRequestState::Closed)
        {
            tracked.state = current.state;
            tracked.details = current.details.clone();
        }
        if tracked.state == ChangeRequestState::Merged {
            self.pending.push(Transition {
                request: Some(tracked.key.clone()),
                event: merged(tracked),
            });
        } else if tracked.state == ChangeRequestState::Closed
            && let Some(closed_at) = exact.and_then(|exact| exact.closed_at.as_deref())
        {
            self.pending.push(Transition {
                request: Some(tracked.key.clone()),
                event: closed(tracked, closed_at),
            });
        }
    }

    /// Compare one observation with the target's previous one.
    pub(super) fn observe(&mut self, source: &CiSource, observation: Observation) {
        let target = Target::of(source);
        let Observation {
            request: current,
            evidence,
            commit,
        } = observation;
        self.observe_request(&target, current.as_ref(), &evidence);
        let Some(commit) = commit else {
            return;
        };
        let checks = evidence
            .checks
            .iter()
            .map(|check| (check.slot.clone(), check.outcome.clone()))
            .collect();
        let summary = evidence.summary(&commit);
        let Some(track) = self.tracks.get_mut(&target) else {
            self.tracks.insert(
                target,
                Track {
                    head: commit.head,
                    checks,
                    past: VecDeque::new(),
                    summaries: summary.into_iter().map(|summary| summary.id).collect(),
                    complete: !commit.truncated && !commit.missing,
                    request: current,
                    unsubscribed: None,
                },
            );
            return;
        };

        let open = current.as_ref().filter(|request| request.open());
        for check in &evidence.checks {
            let Some(outcome) = &check.outcome else {
                continue;
            };
            let new = match track.checks.get(&check.slot) {
                Some(previous) => {
                    previous.as_ref().map(|previous| previous.result) != Some(outcome.result)
                }
                None => track.complete && !commit.truncated && !track.past.contains(outcome),
            };
            if new {
                self.pending.push(Transition {
                    // The summary wakes agents once for all the jobs that passed.
                    request: open
                        .filter(|_| outcome.result == JobResult::Failed)
                        .map(|request| request.key.clone()),
                    event: job_finished(source, &commit.head, check, outcome.result, open),
                });
            }
        }
        // After a partial result, checks that all finished may have done so long ago.
        if let Some(summary) = summary
            && remember(&mut track.summaries, summary.id.clone(), MAX_PAST_SUMMARIES)
            && track.complete
        {
            self.pending.push(Transition {
                request: open.map(|request| request.key.clone()),
                event: finished(source, &commit.head, &summary, open),
            });
        }
        // A missing commit or deleted branch says nothing about its checks.
        if !commit.missing {
            let previous = std::mem::replace(&mut track.checks, checks);
            track.complete = !commit.truncated;
            // A partial result only omits checks; what they last showed still holds.
            let omitted = commit.truncated && track.head == commit.head;
            track.head = commit.head;
            for (slot, outcome) in previous {
                if track.checks.contains_key(&slot) {
                    continue;
                }
                if omitted && track.checks.len() < MAX_KNOWN_CHECKS {
                    track.checks.insert(slot, outcome);
                } else if let Some(outcome) = outcome {
                    track.remember(outcome);
                }
            }
        }

        if let Some(current) = current {
            let replace = match &track.request {
                // A merge is final; a contradictory lookup in the same reply is not a reopen.
                Some(old) if old.key.matches(&current.key) => {
                    old.state != ChangeRequestState::Merged
                        && (current.state != ChangeRequestState::Closed || !old.open())
                }
                // An inactive request replaces this one only if it's provably newer. A
                // fork's own closed request can share the head of the upstream one.
                Some(old) => {
                    current.open()
                        || (current.key.same_repository(&old.key)
                            && current.key.number > old.key.number)
                }
                None => true,
            };
            if replace {
                track.request = Some(current);
            }
        }
    }
}

fn merged(request: &TrackedRequest) -> NewEvent {
    let RequestKey { repository, number } = &request.key;
    NewEvent {
        kind: EVENT_PULL_REQUEST_MERGED,
        id: format!(
            "{EVENT_PULL_REQUEST_MERGED}:{}/{}#{number}",
            repository.host,
            repository.path.to_ascii_lowercase()
        ),
        url: request
            .details
            .url
            .as_deref()
            .and_then(safe_url)
            .map(str::to_owned),
        text: format!(
            "**Pull request merged**{}\n\n{}",
            request
                .details
                .base
                .as_deref()
                .map_or_else(String::new, |base| format!(" into {}", code(base))),
            request.link()
        ),
    }
}

fn closed(request: &TrackedRequest, closed_at: &str) -> NewEvent {
    let RequestKey { repository, number } = &request.key;
    NewEvent {
        kind: EVENT_PULL_REQUEST_CLOSED,
        id: format!(
            "{EVENT_PULL_REQUEST_CLOSED}:{}/{}#{number}@{closed_at}",
            repository.host,
            repository.path.to_ascii_lowercase()
        ),
        url: request
            .details
            .url
            .as_deref()
            .and_then(safe_url)
            .map(str::to_owned),
        text: format!(
            "**Pull request closed without merging**\n\n{}",
            request.link()
        ),
    }
}

/// Where a result was observed: its request or repository, then its branch and commit.
fn place(source: &CiSource, head: &str, request: Option<&TrackedRequest>) -> String {
    let subject = request.map_or_else(|| escape(&source.repository.path), TrackedRequest::link);
    let commit = code(&head.chars().take(9).collect::<String>());
    let revision = source.remote_branch.as_ref().map_or_else(
        || format!("Commit {commit}"),
        |branch| format!("Branch {} at {commit}", code(&branch.name)),
    );
    format!("{subject}\n\n{revision}")
}

fn finished(
    source: &CiSource,
    head: &str,
    summary: &Summary,
    request: Option<&TrackedRequest>,
) -> NewEvent {
    let counts: Vec<_> = summary
        .counts
        .iter()
        .map(|(conclusion, count)| {
            let label = match conclusion {
                Conclusion::Passed => "passed",
                Conclusion::Failed => "failed",
                Conclusion::Cancelled => "cancelled",
                Conclusion::Skipped => "skipped",
                Conclusion::Other => "without a result",
            };
            format!("{count} {label}")
        })
        .collect();
    NewEvent {
        kind: EVENT_CI_FINISHED,
        id: format!(
            "{EVENT_CI_FINISHED}:{}/{}:{}",
            source.repository.host,
            source.repository.path.to_ascii_lowercase(),
            summary.id
        ),
        url: request
            .and_then(|request| request.details.url.as_deref())
            .and_then(safe_url)
            .map(str::to_owned),
        text: format!(
            "**CI finished:** {}\n\n{}",
            counts.join(", "),
            place(source, head, request)
        ),
    }
}

fn job_finished(
    source: &CiSource,
    head: &str,
    check: &CheckEvidence,
    result: JobResult,
    request: Option<&TrackedRequest>,
) -> NewEvent {
    let (kind, verb) = match result {
        JobResult::Passed => (EVENT_CI_JOB_PASSED, "passed"),
        JobResult::Failed => (EVENT_CI_JOB_FAILED, "failed"),
    };
    let url = check.url.as_deref().and_then(safe_url);
    NewEvent {
        kind,
        id: format!("{kind}:{}:{}", source.repository.host, check.id),
        url: url.map(str::to_owned),
        text: format!(
            "**CI job {verb}:** {}\n\n{}",
            link(&check.name, url),
            place(source, head, request)
        ),
    }
}

/// Provider text is untrusted: keep it on one line and inert as Markdown.
pub(in crate::registry) fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars().take(MAX_LABEL_CHARS) {
        if c.is_control() {
            escaped.push(' ');
            continue;
        }
        if matches!(
            c,
            '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '&' | '~' | '|' | '!' | '$'
        ) {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

fn code(text: &str) -> String {
    let text: String = text
        .chars()
        .take(MAX_LABEL_CHARS)
        .map(|c| if c.is_control() || c == '`' { '\'' } else { c })
        .collect();
    format!("`{text}`")
}

fn link(label: &str, url: Option<&str>) -> String {
    let label = escape(label);
    url.map_or_else(
        || label.clone(),
        |url| format!("[{label}](<{}>)", destination(url)),
    )
}

/// Markdown decodes `&name;` in destinations, so an ampersand that could start one is
/// written as an entity itself. Others stay readable in the raw text.
fn destination(url: &str) -> String {
    let mut parts = url.split('&');
    let mut escaped = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        let entity = part
            .split_once(';')
            .is_some_and(|(name, _)| name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'#'));
        escaped.push_str(if entity { "&amp;" } else { "&" });
        escaped.push_str(part);
    }
    escaped
}

fn safe_url(url: &str) -> Option<&str> {
    // Angle brackets would end the Markdown destination early.
    bkpr_protocol::safe_link(url)
        .filter(|url| url.len() <= MAX_EVENT_URL_BYTES && !url.contains(['<', '>']))
}

#[cfg(test)]
#[path = "transitions_tests.rs"]
mod tests;
