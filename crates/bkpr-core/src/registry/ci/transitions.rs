//! One-shot forge transitions derived from successive successful observations.
//!
//! The first observation of a target is a silent baseline. Provider failures never
//! reach this module, so an outage can neither look like a failed job nor move a baseline.
use super::monitor::CiSource;
use crate::channels::NewEvent;
use bkpr_protocol::channels::{
    EVENT_CI_JOB_FAILED, EVENT_PULL_REQUEST_MERGED, MAX_EVENT_URL_BYTES,
};
use bkpr_protocol::{ChangeRequest, ChangeRequestState, CiSnapshot, ForgeRepository};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::PathBuf,
    time::{Duration, Instant},
};

/// Keep a baseline across rediscovery, a branch round trip or an agent restart.
const UNSUBSCRIBED_GRACE: Duration = Duration::from_secs(300);
/// Failed attempts remembered after they leave a target's latest result.
const MAX_PAST_FAILURES: usize = 256;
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
    pub(super) fn repository(&self) -> &ForgeRepository {
        &self.repository
    }

    pub(super) fn number(&self) -> u64 {
        self.number
    }

    /// GitHub repository paths are case-insensitive.
    fn matches(&self, other: &Self) -> bool {
        self.number == other.number
            && self.repository.provider == other.repository.provider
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
}

/// One returned check with the identities the presentation snapshot omits.
#[derive(Clone, Debug)]
pub(super) struct CheckEvidence {
    /// What occupies the same slot across observations: a run, or a status context.
    pub(super) slot: String,
    /// Provider identity of this exact attempt.
    pub(super) id: String,
    pub(super) name: String,
    pub(super) url: Option<String>,
    /// The job itself failed. Excludes cancelled, stale and approval-gated results.
    pub(super) failed: bool,
}

/// Provider facts used only to recognize transitions, never published as metadata.
#[derive(Clone, Debug, Default)]
pub(super) struct Evidence {
    pub(super) request: Option<RequestEvidence>,
    pub(super) checks: Vec<CheckEvidence>,
}

struct TrackedRequest {
    key: RequestKey,
    title: String,
    url: String,
    base: String,
    state: ChangeRequestState,
}

impl TrackedRequest {
    fn new(request: &ChangeRequest) -> Option<Self> {
        let base = request.base.as_ref()?;
        Some(Self {
            key: RequestKey {
                repository: base.repository.clone(),
                number: request.number,
            },
            title: request.title.clone(),
            url: request.url.clone(),
            base: base.branch.clone(),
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
        link(
            &format!(
                "{}#{} · {}",
                self.key.repository.path, self.key.number, self.title
            ),
            safe_url(&self.url),
        )
    }
}

struct Track {
    checks: BTreeMap<String, bool>,
    /// Known failures no longer returned, such as those of a commit pushed over. Seeing
    /// one again after the branch moves back is not a new failure.
    past_failures: VecDeque<String>,
    /// Every check was returned, so an unknown slot in the next result is new.
    complete: bool,
    request: Option<TrackedRequest>,
    unsubscribed: Option<Instant>,
}

/// A transition not yet recorded in any workspace.
pub(super) struct Transition {
    /// Where the change was observed; its panes determine the workspaces.
    pub(super) target: Target,
    /// Pull request whose agents the event concerns. Without one it wakes nobody.
    pub(super) request: Option<RequestKey>,
    pub(super) event: NewEvent,
}

#[derive(Default)]
pub(super) struct Tracks {
    tracks: BTreeMap<Target, Track>,
    pending: Vec<Transition>,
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
    }

    pub(super) fn take(&mut self) -> Vec<Transition> {
        std::mem::take(&mut self.pending)
    }

    /// Request to look up by number, because branch lookups lose it once it merges.
    pub(super) fn open_request(&self, source: &CiSource) -> Option<&RequestKey> {
        let request = self.tracks.get(&Target::of(source))?.request.as_ref()?;
        request.open().then_some(&request.key)
    }

    /// Whether the last observation of this source tied it to exactly this request.
    pub(super) fn tied_to(&self, source: &CiSource, key: &RequestKey) -> bool {
        self.tracks
            .get(&Target::of(source))
            .and_then(|track| track.request.as_ref())
            .is_some_and(|request| request.key.matches(key))
    }

    /// Apply request lifecycle alone, which stays usable when the head repository fails.
    pub(super) fn observe_request(
        &mut self,
        source: &CiSource,
        current: Option<(&RequestKey, ChangeRequestState)>,
        evidence: &Evidence,
    ) {
        let target = Target::of(source);
        let Some(tracked) = self
            .tracks
            .get_mut(&target)
            .and_then(|track| track.request.as_mut())
            .filter(|request| request.open())
        else {
            return;
        };
        let exact = evidence.request.as_ref().filter(|exact| {
            exact.number == tracked.key.number
                && exact
                    .path
                    .eq_ignore_ascii_case(&tracked.key.repository.path)
        });
        let state = exact.map(|exact| exact.state).or_else(|| {
            current
                .filter(|(key, _)| key.matches(&tracked.key))
                .map(|(_, state)| state)
        });
        if let Some(state) = state {
            tracked.state = state;
        }
        if tracked.state == ChangeRequestState::Merged {
            self.pending.push(Transition {
                target,
                request: Some(tracked.key.clone()),
                event: merged(tracked),
            });
        }
    }

    /// Compare one successful observation with the target's previous one.
    pub(super) fn observe(
        &mut self,
        source: &CiSource,
        snapshot: &CiSnapshot,
        evidence: &Evidence,
    ) {
        let target = Target::of(source);
        let current = snapshot
            .change_request
            .as_ref()
            .and_then(TrackedRequest::new);
        let checks = evidence
            .checks
            .iter()
            .map(|check| (check.slot.clone(), check.failed))
            .collect();
        self.observe_request(
            source,
            current
                .as_ref()
                .map(|request| (&request.key, request.state)),
            evidence,
        );
        let Some(track) = self.tracks.get_mut(&target) else {
            self.tracks.insert(
                target,
                Track {
                    checks,
                    past_failures: VecDeque::new(),
                    complete: !snapshot.truncated,
                    request: current,
                    unsubscribed: None,
                },
            );
            return;
        };

        let open = current.as_ref().filter(|request| request.open());
        for check in evidence.checks.iter().filter(|check| check.failed) {
            let new = match track.checks.get(&check.slot) {
                Some(failed) => !failed,
                None => {
                    track.complete
                        && !snapshot.truncated
                        && !track.past_failures.contains(&check.slot)
                }
            };
            if new {
                self.pending.push(Transition {
                    target: target.clone(),
                    request: open.map(|request| request.key.clone()),
                    event: job_failed(source, snapshot, check, open),
                });
            }
        }
        // A missing commit or deleted branch says nothing about its checks.
        if !snapshot.commit_missing {
            let previous = std::mem::replace(&mut track.checks, checks);
            track.complete = !snapshot.truncated;
            for (slot, failed) in previous {
                if failed
                    && !track.checks.contains_key(&slot)
                    && !track.past_failures.contains(&slot)
                {
                    if track.past_failures.len() == MAX_PAST_FAILURES {
                        track.past_failures.pop_front();
                    }
                    track.past_failures.push_back(slot);
                }
            }
        }

        if let Some(current) = current {
            let replace = match &track.request {
                // A merge is final; a contradictory lookup in the same reply is not a reopen.
                Some(old) if old.key.matches(&current.key) => {
                    old.state != ChangeRequestState::Merged
                }
                Some(_) => current.open(),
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
        url: safe_url(&request.url).map(str::to_owned),
        text: format!(
            "**Pull request merged** into {}\n\n{}",
            code(&request.base),
            request.link()
        ),
    }
}

fn job_failed(
    source: &CiSource,
    snapshot: &CiSnapshot,
    check: &CheckEvidence,
    request: Option<&TrackedRequest>,
) -> NewEvent {
    let url = check.url.as_deref().and_then(safe_url);
    let subject = request.map_or_else(|| escape(&source.repository.path), TrackedRequest::link);
    let commit = code(&snapshot.head_sha.chars().take(9).collect::<String>());
    let place = source.remote_branch.as_ref().map_or_else(
        || format!("Commit {commit}"),
        |branch| format!("Branch {} at {commit}", code(&branch.name)),
    );
    NewEvent {
        kind: EVENT_CI_JOB_FAILED,
        id: format!(
            "{EVENT_CI_JOB_FAILED}:{}:{}",
            source.repository.host, check.id
        ),
        url: url.map(str::to_owned),
        text: format!(
            "**CI job failed:** {}\n\n{subject}\n\n{place}",
            link(&check.name, url)
        ),
    }
}

/// Provider text is untrusted: keep it on one line and inert as Markdown.
fn escape(text: &str) -> String {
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
    url.map_or_else(|| label.clone(), |url| format!("[{label}](<{url}>)"))
}

fn safe_url(url: &str) -> Option<&str> {
    (url.len() <= MAX_EVENT_URL_BYTES
        && url.starts_with("https://")
        && !url
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '<' | '>' | '\\')))
    .then_some(url)
}

#[cfg(test)]
#[path = "transitions_tests.rs"]
mod tests;
