//! Bounded local-directory completion for create dialogs. All filesystem work
//! runs on one cancelled, latest-wins worker; the UI receives ordered paths.

use anyhow::{Context, Result};
use globset::{GlobBuilder, GlobSet};
use nucleo_matcher::pattern::{Atom, AtomKind, CaseMatching, Normalization};
use nucleo_matcher::{Matcher, Utf32Str};
use std::{
    fs,
    io::{self, Read, Write},
    os::fd::RawFd,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use unicode_segmentation::UnicodeSegmentation;

const MAX_RESULTS: usize = 64;
const MAX_VISITED: usize = 4096;
const MAX_GLOB_NODES: usize = 512;
const MAX_GLOB_DEPTH: usize = 12;
const MAX_COMPONENTS: usize = 64;
const SEARCH_DEADLINE: Duration = Duration::from_millis(250);

/// One selectable completed path spelling.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Candidate {
    /// Exact UTF-8 path inserted into the working-directory field.
    pub text: String,
}

/// Ordered completion result tied to the request generation that produced it.
#[derive(Debug)]
pub(crate) struct Response {
    /// Latest request accepted by the worker.
    pub serial: u64,
    /// Exact query text this result completes.
    pub query: String,
    /// Ranked candidates, already bounded by count and path length.
    pub candidates: Vec<Candidate>,
    /// Whether traversal or result limits ended the search before it completed.
    pub truncated: bool,
}

struct Request {
    serial: u64,
    query: String,
    base: Option<PathBuf>,
    recent: Vec<PathBuf>,
    cancel: Arc<AtomicBool>,
}

struct Shared {
    pending: Option<Request>,
    active: Option<Arc<AtomicBool>>,
    latest: u64,
    result: Option<Response>,
    stop: bool,
}

/// Single background completion worker with latest-wins pending work and
/// cancellation between directory entries. Results wake the UI through a
/// nonblocking Unix socket included in its poll set. Dropping cancels and
/// detaches the worker instead of joining, so a blocked filesystem call cannot
/// hold up UI or session teardown.
pub(crate) struct Worker {
    shared: Arc<(Mutex<Shared>, Condvar)>,
    wake: UnixStream,
    next: u64,
    closed: bool,
}

impl Worker {
    /// Start the owned completion worker and its readiness descriptor.
    pub(crate) fn new() -> Result<Self> {
        let (wake, notify) = UnixStream::pair().context("creating path completion wake channel")?;
        wake.set_nonblocking(true)?;
        notify.set_nonblocking(true)?;
        let shared = Arc::new((
            Mutex::new(Shared {
                pending: None,
                active: None,
                latest: 0,
                result: None,
                stop: false,
            }),
            Condvar::new(),
        ));
        let worker_shared = Arc::clone(&shared);
        let notify = Arc::new(notify);
        let worker_notify = Arc::clone(&notify);
        thread::Builder::new()
            .name("bkpr-path-completion".into())
            .spawn(move || run_worker(worker_shared, worker_notify))
            .context("starting path completion worker")?;
        Ok(Self {
            shared,
            wake,
            next: 0,
            closed: false,
        })
    }

    /// Descriptor to include in the application poll set while this worker exists.
    pub(crate) fn wake_fd(&self) -> RawFd {
        use std::os::fd::AsRawFd;
        self.wake.as_raw_fd()
    }

    /// Queue a completion query, cancelling any active or queued predecessor.
    pub(crate) fn request(
        &mut self,
        query: String,
        base: Option<PathBuf>,
        recent: Vec<PathBuf>,
    ) -> u64 {
        self.next = self.next.wrapping_add(1).max(1);
        let serial = self.next;
        let cancel = Arc::new(AtomicBool::new(false));
        let (lock, wake) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(previous) = state.pending.take() {
            previous.cancel.store(true, Ordering::Release);
        }
        if let Some(active) = state.active.take() {
            active.store(true, Ordering::Release);
        }
        state.latest = serial;
        state.result = None;
        state.pending = Some(Request {
            serial,
            query,
            base,
            recent,
            cancel,
        });
        wake.notify_one();
        serial
    }

    /// Cancel pending and active work and discard any unread result.
    pub(crate) fn cancel(&mut self) {
        let (lock, wake) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(previous) = state.pending.take() {
            previous.cancel.store(true, Ordering::Release);
        }
        if let Some(active) = state.active.take() {
            active.store(true, Ordering::Release);
        }
        state.result = None;
        wake.notify_one();
    }

    /// Drain the wake descriptor and return one completed response if present.
    /// EOF or a read failure marks the worker closed so the caller can retire
    /// its descriptor instead of spinning on a permanently readable poll set.
    pub(crate) fn poll(&mut self) -> Option<Response> {
        let mut buffer = [0u8; 128];
        if !self.closed {
            loop {
                match self.wake.read(&mut buffer) {
                    Ok(0) => {
                        self.closed = true;
                        break;
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => {
                        self.closed = true;
                        break;
                    }
                }
            }
        }
        let (lock, _) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(|error| error.into_inner());
        state.result.take()
    }

    /// Whether the worker wake channel closed without a usable completion.
    pub(crate) fn is_closed(&self) -> bool {
        self.closed
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let (lock, wake) = &*self.shared;
        {
            let mut state = lock.lock().unwrap_or_else(|error| error.into_inner());
            if let Some(previous) = state.pending.take() {
                previous.cancel.store(true, Ordering::Release);
            }
            if let Some(active) = state.active.take() {
                active.store(true, Ordering::Release);
            }
            state.stop = true;
            wake.notify_all();
        }
    }
}

fn signal(stream: &UnixStream) {
    let mut stream = stream;
    let _ = stream.write(&[1]);
}

fn run_worker(shared: Arc<(Mutex<Shared>, Condvar)>, wake: Arc<UnixStream>) {
    let (lock, ready) = &*shared;
    loop {
        let request = {
            let mut state = lock.lock().unwrap_or_else(|error| error.into_inner());
            while state.pending.is_none() && !state.stop {
                state = ready.wait(state).unwrap_or_else(|error| error.into_inner());
            }
            if state.stop {
                return;
            }
            let request = state.pending.take().expect("pending request");
            state.active = Some(Arc::clone(&request.cancel));
            request
        };
        let (candidates, truncated) = complete(
            &request.query,
            request.base.as_deref(),
            &request.recent,
            &request.cancel,
        );
        {
            let mut state = lock.lock().unwrap_or_else(|error| error.into_inner());
            state.active = None;
            if state.stop
                || request.cancel.load(Ordering::Acquire)
                || state.latest != request.serial
            {
                continue;
            }
            state.result = Some(Response {
                serial: request.serial,
                query: request.query.clone(),
                candidates,
                truncated,
            });
        }
        signal(&wake);
    }
}

fn absolute_query(query: &str, base: Option<&Path>) -> Option<String> {
    if query.starts_with('/') {
        return Some(query.to_owned());
    }
    let base = base?.to_str()?;
    if !base.starts_with('/') {
        return None;
    }
    if base == "/" {
        Some(format!("/{query}"))
    } else {
        Some(format!("{}/{}", base.trim_end_matches('/'), query))
    }
}

fn has_glob_meta(text: &str) -> bool {
    text.bytes()
        .any(|byte| matches!(byte, b'*' | b'?' | b'[' | b'{'))
}

fn path_key(text: &str) -> &str {
    let trimmed = text.trim_end_matches('/');
    if trimmed.is_empty() && text.starts_with('/') {
        "/"
    } else {
        trimmed
    }
}

struct SearchCtx<'a> {
    cancel: &'a AtomicBool,
    visited: usize,
    nodes: usize,
    deadline: Instant,
    limited: bool,
}

impl<'a> SearchCtx<'a> {
    fn new(cancel: &'a AtomicBool) -> Self {
        Self {
            cancel,
            visited: 0,
            nodes: 0,
            deadline: Instant::now() + SEARCH_DEADLINE,
            limited: false,
        }
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }

    fn visit(&mut self) -> bool {
        if self.cancelled() || self.visited >= MAX_VISITED || Instant::now() >= self.deadline {
            self.limited = true;
            return false;
        }
        self.visited += 1;
        true
    }

    fn enter_node(&mut self) -> bool {
        if self.cancelled()
            || self.nodes >= MAX_GLOB_NODES
            || self.visited >= MAX_VISITED
            || Instant::now() >= self.deadline
        {
            self.limited = true;
            return false;
        }
        self.nodes += 1;
        true
    }
}

fn rank_name(name: &str, fragment: &str, atom: &Atom, matcher: &mut Matcher) -> Option<(u8, u32)> {
    if name == fragment {
        return Some((3, u32::MAX));
    }
    let prefix = name.starts_with(fragment);
    let chars: Vec<char> = name
        .graphemes(true)
        .filter_map(|grapheme| grapheme.chars().next())
        .collect();
    let score = atom.score(Utf32Str::Unicode(&chars), matcher)?;
    Some((if prefix { 2 } else { 1 }, u32::from(score)))
}

fn admissible_path(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= crate::TEXT_INPUT_LIMIT
        && !text.chars().any(char::is_control)
        && bkpr_tui_framework::window::clean(text) == text
}

fn push_unique(results: &mut Vec<Candidate>, text: String, truncated: &mut bool) -> bool {
    if !admissible_path(&text) {
        return false;
    }
    let key = path_key(&text);
    if results
        .iter()
        .any(|candidate| path_key(&candidate.text) == key)
    {
        return false;
    }
    if results.len() >= MAX_RESULTS {
        *truncated = true;
        return false;
    }
    results.push(Candidate { text });
    true
}

fn history(recent: &[PathBuf], ctx: &mut SearchCtx) -> (Vec<Candidate>, bool) {
    let mut results = Vec::new();
    let mut truncated = false;
    for path in recent {
        if !ctx.visit() || ctx.cancelled() {
            break;
        }
        let Some(text) = path.to_str() else {
            continue;
        };
        if !path.is_absolute() || !admissible_path(text) || !path.is_dir() {
            continue;
        }
        push_unique(&mut results, text.to_owned(), &mut truncated);
        if results.len() >= MAX_RESULTS {
            truncated |= ctx.limited;
            break;
        }
    }
    if ctx.limited {
        truncated = true;
    }
    (results, truncated)
}

fn completion_path(dir_text: &str, name: &str) -> String {
    let mut text = String::with_capacity(dir_text.len() + name.len() + 2);
    if dir_text.is_empty() {
        text.push('/');
    } else {
        text.push_str(dir_text);
        if !dir_text.ends_with('/') {
            text.push('/');
        }
    }
    text.push_str(name);
    text.push('/');
    text
}

fn complete_plain(
    absolute: &str,
    recent: &[PathBuf],
    ctx: &mut SearchCtx,
) -> (Vec<Candidate>, bool) {
    let (dir_text, fragment) = match absolute.rsplit_once('/') {
        Some((dir, fragment)) => (dir, fragment),
        None => ("", absolute),
    };
    let dir = if dir_text.is_empty() {
        Path::new("/")
    } else {
        Path::new(dir_text)
    };
    let atom = (!fragment.is_empty()).then(|| {
        Atom::new(
            fragment,
            CaseMatching::Smart,
            Normalization::Smart,
            AtomKind::Fuzzy,
            false,
        )
    });
    let mut matcher = Matcher::default();
    let mut ranked = Vec::new();
    let mut limited = false;
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries {
            if !ctx.visit() {
                limited = ctx.limited;
                break;
            }
            let Ok(entry) = entry else {
                continue;
            };
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if name.starts_with('.') && !fragment.starts_with('.') {
                continue;
            }
            let rank = match &atom {
                Some(atom) => rank_name(&name, fragment, atom, &mut matcher),
                None => Some((2, 0)),
            };
            let Some((class, score)) = rank else {
                continue;
            };
            let path = entry.path();
            let file_type = entry.file_type().ok();
            let is_dir = file_type.is_some_and(|file_type| file_type.is_dir())
                || file_type.is_some_and(|file_type| file_type.is_symlink())
                    && fs::metadata(&path)
                        .map(|meta| meta.is_dir())
                        .unwrap_or(false);
            if !is_dir {
                continue;
            }
            ranked.push((class, score, name));
        }
    }
    ranked.sort_unstable_by(|left, right| {
        right
            .0
            .cmp(&left.0)
            .then_with(|| right.1.cmp(&left.1))
            .then_with(|| left.2.cmp(&right.2))
    });
    let mut truncated = limited;
    let mut results = Vec::with_capacity(ranked.len().min(MAX_RESULTS));
    for (_, _, name) in ranked {
        let text = completion_path(dir_text, &name);
        if !admissible_path(&text) {
            continue;
        }
        if results.len() >= MAX_RESULTS {
            truncated = true;
            break;
        }
        results.push(Candidate { text });
    }
    // Recents remain available when their completed prefix matches the query.
    for path in recent {
        if results.len() >= MAX_RESULTS {
            break;
        }
        if !ctx.visit() {
            truncated |= ctx.limited;
            break;
        }
        let Some(text) = path.to_str() else {
            continue;
        };
        if !path.is_absolute() || !admissible_path(text) || !path_starts_or_equals(text, absolute) {
            continue;
        }
        if results
            .iter()
            .any(|candidate| path_key(&candidate.text) == path_key(text))
        {
            continue;
        }
        if !path.is_dir() {
            continue;
        }
        push_unique(&mut results, text.to_owned(), &mut truncated);
    }
    (results, truncated)
}

fn path_starts_or_equals(path: &str, prefix: &str) -> bool {
    path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|rest| prefix.ends_with('/') || rest.starts_with('/'))
}

enum GlobPattern {
    Recursive,
    Component {
        matcher: GlobSet,
        allow_hidden: bool,
    },
}

fn complete_glob(
    pattern: &str,
    inherited: Option<&Path>,
    ctx: &mut SearchCtx,
) -> (Vec<Candidate>, bool) {
    let components: Vec<&str> = pattern
        .split('/')
        .filter(|component| !component.is_empty())
        .collect();
    if components.is_empty() || components.len() > MAX_COMPONENTS {
        return (Vec::new(), false);
    }
    let Some(first) = components
        .iter()
        .position(|component| has_glob_meta(component))
    else {
        return (Vec::new(), false);
    };
    let mut base = if pattern.starts_with('/') {
        PathBuf::from("/")
    } else {
        let Some(inherited) = inherited else {
            return (Vec::new(), false);
        };
        if !inherited.is_absolute() || inherited.to_str().is_none() {
            return (Vec::new(), false);
        }
        inherited.to_path_buf()
    };
    for component in &components[..first] {
        base.push(component);
    }
    if !fs::metadata(&base)
        .map(|meta| meta.is_dir())
        .unwrap_or(false)
    {
        return (Vec::new(), false);
    }
    let mut patterns = Vec::with_capacity(components.len() - first);
    for component in &components[first..] {
        if *component == "**" {
            patterns.push(GlobPattern::Recursive);
            continue;
        }
        if component.len() > 1024 {
            return (Vec::new(), false);
        }
        let Ok(glob) = GlobBuilder::new(component)
            .literal_separator(true)
            .backslash_escape(false)
            .build()
        else {
            return (Vec::new(), false);
        };
        let Ok(matcher) = GlobSet::new([glob]) else {
            return (Vec::new(), false);
        };
        patterns.push(GlobPattern::Component {
            matcher,
            allow_hidden: component.starts_with('.'),
        });
    }
    let mut results = Vec::new();
    let mut truncated = false;
    glob_walk(&base, &patterns, 0, 0, &mut results, &mut truncated, ctx);
    results.sort_unstable_by(|left, right| left.text.cmp(&right.text));
    (results, truncated || ctx.limited)
}

#[allow(clippy::too_many_arguments)]
fn glob_walk(
    current: &Path,
    patterns: &[GlobPattern],
    index: usize,
    depth: usize,
    results: &mut Vec<Candidate>,
    truncated: &mut bool,
    ctx: &mut SearchCtx,
) {
    if ctx.cancelled()
        || *truncated
        || index > patterns.len()
        || depth > MAX_GLOB_DEPTH
        || !ctx.enter_node()
    {
        if depth > MAX_GLOB_DEPTH {
            ctx.limited = true;
        }
        return;
    }
    if index == patterns.len() {
        push_glob_result(current, results, truncated, ctx);
        return;
    }
    match &patterns[index] {
        GlobPattern::Recursive => {
            if index + 1 == patterns.len() {
                push_glob_result(current, results, truncated, ctx);
            } else {
                glob_walk(current, patterns, index + 1, depth, results, truncated, ctx);
            }
            if *truncated || ctx.cancelled() {
                return;
            }
            let Ok(entries) = fs::read_dir(current) else {
                return;
            };
            for entry in entries {
                if !ctx.visit() {
                    break;
                }
                let Ok(entry) = entry else {
                    continue;
                };
                let Ok(file_type) = entry.file_type() else {
                    continue;
                };
                if !file_type.is_dir() {
                    continue;
                }
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                if name.starts_with('.') {
                    continue;
                }
                let path = entry.path();
                glob_walk(&path, patterns, index, depth + 1, results, truncated, ctx);
                if *truncated || ctx.cancelled() {
                    return;
                }
            }
        }
        GlobPattern::Component {
            matcher,
            allow_hidden,
        } => {
            let final_component = index + 1 == patterns.len();
            let Ok(entries) = fs::read_dir(current) else {
                return;
            };
            for entry in entries {
                if !ctx.visit() {
                    break;
                }
                let Ok(entry) = entry else {
                    continue;
                };
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                if name.starts_with('.') && !allow_hidden {
                    continue;
                }
                if !matcher.is_match(Path::new(&name)) {
                    continue;
                }
                let path = entry.path();
                let file_type = entry.file_type().ok();
                let is_dir = file_type.is_some_and(|file_type| file_type.is_dir())
                    || file_type.is_some_and(|file_type| file_type.is_symlink())
                        && fs::metadata(&path)
                            .map(|meta| meta.is_dir())
                            .unwrap_or(false);
                if !is_dir {
                    continue;
                }
                if final_component {
                    push_glob_result(&path, results, truncated, ctx);
                } else if file_type.is_some_and(|file_type| file_type.is_dir()) {
                    glob_walk(
                        &path,
                        patterns,
                        index + 1,
                        depth + 1,
                        results,
                        truncated,
                        ctx,
                    );
                }
                if *truncated || ctx.cancelled() {
                    break;
                }
            }
        }
    }
}

fn push_glob_result(
    path: &Path,
    results: &mut Vec<Candidate>,
    truncated: &mut bool,
    ctx: &mut SearchCtx,
) {
    if ctx.cancelled() {
        return;
    }
    let Some(mut text) = path.to_str().map(str::to_owned) else {
        return;
    };
    if !text.ends_with('/') {
        text.push('/');
    }
    push_unique(results, text, truncated);
}

/// Compute completions synchronously on the worker thread. `cancel` is polled
/// between entries so stale work stops without touching the UI or displaying
/// partial results once superseded.
pub(crate) fn complete(
    query: &str,
    base: Option<&Path>,
    recent: &[PathBuf],
    cancel: &AtomicBool,
) -> (Vec<Candidate>, bool) {
    let mut ctx = SearchCtx::new(cancel);
    if query.chars().any(char::is_control) {
        return (Vec::new(), false);
    }
    if query.is_empty() {
        return history(recent, &mut ctx);
    }
    if has_glob_meta(query) {
        return complete_glob(query, base, &mut ctx);
    }
    let Some(absolute) = absolute_query(query, base) else {
        return (Vec::new(), false);
    };
    complete_plain(&absolute, recent, &mut ctx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn cancel() -> AtomicBool {
        AtomicBool::new(false)
    }

    fn names(candidates: &[Candidate]) -> Vec<String> {
        candidates
            .iter()
            .map(|candidate| {
                Path::new(&candidate.text)
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect()
    }

    fn fixture() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        for directory in [
            "alpha",
            "alphabet",
            "beta",
            "nested/src",
            "nested/tests",
            "nested/deeper/src",
            ".hidden",
        ] {
            fs::create_dir_all(root.path().join(directory)).unwrap();
        }
        fs::write(root.path().join("alpha.txt"), "not a directory").unwrap();
        root
    }

    #[test]
    fn plain_completion_prefixes_fuzzy_matches_and_relative_paths() {
        let root = fixture();
        let base = root.path().to_path_buf();
        let query = format!("{}/al", base.display());
        let (candidates, truncated) = complete(&query, None, &[], &cancel());
        assert!(!truncated);
        let values: Vec<_> = candidates.iter().map(|c| c.text.as_str()).collect();
        assert!(values.contains(&format!("{}/alpha/", base.display()).as_str()));
        assert!(values.contains(&format!("{}/alphabet/", base.display()).as_str()));
        assert!(
            values.iter().all(|value| !value.ends_with("alpha.txt/")),
            "{values:?}"
        );
        assert!(values[0].ends_with("/alpha/"));

        let (fuzzy, _) = complete(&format!("{}/alpt", base.display()), None, &[], &cancel());
        assert!(
            fuzzy
                .iter()
                .any(|candidate| candidate.text.ends_with("/alphabet/")),
            "{fuzzy:?}"
        );

        let (relative, _) = complete("al", Some(&base), &[], &cancel());
        assert!(
            relative
                .iter()
                .any(|candidate| candidate.text.ends_with("/alphabet/")),
            "{relative:?}"
        );
        assert!(
            relative
                .iter()
                .all(|candidate| candidate.text.starts_with('/'))
        );

        let (trailing, _) = complete(&format!("{}/nested/", base.display()), None, &[], &cancel());
        let mut nested = names(&trailing);
        nested.sort();
        assert_eq!(nested, ["deeper", "src", "tests"]);
    }

    #[test]
    fn hidden_directories_require_an_explicit_dot_and_files_are_omitted() {
        let root = fixture();
        let base = root.path();
        let (plain, _) = complete(&format!("{}/", base.display()), None, &[], &cancel());
        assert!(
            plain
                .iter()
                .all(|candidate| !candidate.text.contains(".hidden"))
        );
        assert!(
            plain
                .iter()
                .all(|candidate| !candidate.text.ends_with(".txt/"))
        );
        let (hidden, _) = complete(&format!("{}/.h", base.display()), None, &[], &cancel());
        assert_eq!(hidden.len(), 1);
        assert!(hidden[0].text.ends_with("/.hidden/"));
    }

    #[test]
    fn glob_patterns_match_components_questions_classes_and_recursive_directories() {
        let root = fixture();
        let base = root.path();
        let (glob, _) = complete(&format!("{}/a*", base.display()), None, &[], &cancel());
        assert_eq!(names(&glob), ["alpha", "alphabet"]);

        let (question, _) = complete(&format!("{}/?eta", base.display()), None, &[], &cancel());
        assert_eq!(names(&question), ["beta"]);

        let (class, _) = complete(&format!("{}/[ab]*", base.display()), None, &[], &cancel());
        assert_eq!(names(&class), ["alpha", "alphabet", "beta"]);

        let (nested, _) = complete(
            &format!("{}/nested/*", base.display()),
            None,
            &[],
            &cancel(),
        );
        let mut nested_names = names(&nested);
        nested_names.sort();
        assert_eq!(nested_names, ["deeper", "src", "tests"]);

        let (recursive, _) = complete(&format!("{}/**/src", base.display()), None, &[], &cancel());
        let mut src_names = names(&recursive);
        src_names.sort();
        assert_eq!(src_names, ["src", "src"]);
        assert!(
            recursive
                .iter()
                .any(|candidate| candidate.text.ends_with("/nested/deeper/src/"))
        );
        assert!(
            recursive
                .iter()
                .any(|candidate| candidate.text.ends_with("/nested/src/"))
        );

        let (alternates, _) = complete(
            &format!("{}/{{alpha,beta}}", base.display()),
            None,
            &[],
            &cancel(),
        );
        let mut alternate_names = names(&alternates);
        alternate_names.sort();
        assert_eq!(alternate_names, ["alpha", "beta"]);

        let (invalid, _) = complete(&format!("{}/[abc", base.display()), None, &[], &cancel());
        assert!(invalid.is_empty());
    }

    #[test]
    fn history_preserves_recency_skips_stale_entries_and_deduplicates() {
        let root = fixture();
        let stale = root.path().join("missing");
        let alpha = root.path().join("alpha");
        let beta = root.path().join("beta");
        let recent = vec![stale, alpha.clone(), beta.clone(), alpha.clone()];
        let (candidates, truncated) = complete("", None, &recent, &cancel());
        assert!(!truncated);
        assert_eq!(
            candidates
                .iter()
                .map(|candidate| candidate.text.clone())
                .collect::<Vec<_>>(),
            vec![
                alpha.to_string_lossy().into_owned(),
                beta.to_string_lossy().into_owned()
            ]
        );
    }

    #[test]
    fn traversal_respects_cancellation_and_result_bounds() {
        let root = fixture();
        let cancelled = AtomicBool::new(true);
        let (candidates, _) = complete(
            &format!("{}/", root.path().display()),
            None,
            &[],
            &cancelled,
        );
        assert!(candidates.is_empty());

        let many = tempfile::tempdir().unwrap();
        for index in 0..80 {
            fs::create_dir(many.path().join(format!("dir-{index:02}"))).unwrap();
        }
        let (bounded, truncated) =
            complete(&format!("{}/", many.path().display()), None, &[], &cancel());
        assert_eq!(bounded.len(), MAX_RESULTS);
        assert!(truncated);
    }

    #[test]
    fn pathological_brace_pattern_fails_closed_without_panicking() {
        let root = fixture();
        let pattern = format!(
            "{}/{}a{}",
            root.path().display(),
            "{".repeat(251),
            "}".repeat(251)
        );
        let (candidates, truncated) = complete(&pattern, None, &[], &cancel());
        assert!(candidates.is_empty());
        assert!(!truncated);
    }

    #[test]
    fn relative_glob_keeps_glob_characters_in_the_inherited_directory_literal() {
        let root = fixture();
        let bracket = root.path().join("project[1]");
        fs::create_dir_all(bracket.join("s-one")).unwrap();
        fs::create_dir_all(bracket.join("s-two")).unwrap();
        let (candidates, _) = complete("s*", Some(&bracket), &[], &cancel());
        let values: Vec<_> = candidates.iter().map(|c| c.text.as_str()).collect();
        assert!(
            values.contains(&format!("{}/s-one/", bracket.display()).as_str()),
            "{values:?}"
        );
        assert!(
            values.contains(&format!("{}/s-two/", bracket.display()).as_str()),
            "{values:?}"
        );
    }

    #[test]
    fn candidates_never_contain_control_characters_or_uninsertable_paths() {
        let root = fixture();
        fs::create_dir(root.path().join("bad\nname")).unwrap();
        fs::create_dir(root.path().join("direction\u{200e}mark")).unwrap();
        let (candidates, _) =
            complete(&format!("{}/", root.path().display()), None, &[], &cancel());
        assert!(!candidates.is_empty());
        assert!(
            candidates
                .iter()
                .all(|candidate| !candidate.text.chars().any(char::is_control))
        );
        assert!(
            candidates.iter().all(
                |candidate| bkpr_tui_framework::window::clean(&candidate.text) == candidate.text
            )
        );
    }

    fn wait(worker: &mut Worker) -> Response {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let mut fd = libc::pollfd {
                fd: worker.wake_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let remaining = deadline.saturating_duration_since(Instant::now());
            let timeout = remaining.as_millis().min(i32::MAX as u128) as i32;
            let ready = unsafe { libc::poll(&mut fd, 1, timeout.max(1)) };
            assert!(ready > 0, "completion worker did not wake UI");
            if let Some(response) = worker.poll() {
                return response;
            }
            assert!(Instant::now() < deadline, "completion worker timed out");
        }
    }

    fn wait_ready(worker: &Worker) {
        let mut fd = libc::pollfd {
            fd: worker.wake_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut fd, 1, 2000) };
        assert!(ready > 0, "completion worker did not wake UI");
    }

    #[test]
    fn worker_keeps_only_the_latest_request_and_cancels_superseded_results() {
        let root = fixture();
        let mut worker = Worker::new().unwrap();
        let alpha = vec![root.path().join("alpha")];
        let beta = vec![root.path().join("beta")];
        let first = worker.request("".into(), None, alpha);
        let second = worker.request("".into(), None, beta);
        assert_ne!(first, second);
        let response = wait(&mut worker);
        assert_eq!(response.serial, second);
        assert_eq!(response.candidates.len(), 1);
        assert!(response.candidates[0].text.ends_with("/beta"));
    }

    #[test]
    fn cancellation_discards_an_unread_worker_result() {
        let root = fixture();
        let mut worker = Worker::new().unwrap();
        let _ = worker.request("".into(), None, vec![root.path().join("beta")]);
        wait_ready(&worker);
        worker.cancel();
        assert!(worker.poll().is_none());
    }

    #[test]
    fn closed_wake_descriptor_is_reported_and_never_spins() {
        let (wake, notify) = UnixStream::pair().unwrap();
        drop(notify);
        wake.set_nonblocking(true).unwrap();
        let mut worker = Worker {
            shared: Arc::new((
                Mutex::new(Shared {
                    pending: None,
                    active: None,
                    latest: 0,
                    result: None,
                    stop: false,
                }),
                Condvar::new(),
            )),
            wake,
            next: 0,
            closed: false,
        };
        assert!(worker.poll().is_none());
        assert!(worker.is_closed());
    }
}
