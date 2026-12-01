use anyhow::{Context, Result, anyhow, bail};
use std::{
    any::Any,
    collections::{HashMap, HashSet},
    io::{self, Read, Write},
    os::unix::net::UnixStream,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, Mutex, mpsc},
    thread::{self, JoinHandle},
};

pub(crate) struct Completion<T> {
    pub key: String,
    pub result: Result<T>,
}

struct Job<T> {
    key: String,
    run: Box<dyn FnOnce() -> Result<T> + Send + 'static>,
}

/// Fixed workers and bounded queues keep both running work and completed,
/// unconsumed results within the admission limit. Only shutdown joins workers.
pub(crate) struct Jobs<T: Send + 'static> {
    limit: usize,
    pending: HashSet<String>,
    sender: Option<mpsc::SyncSender<Job<T>>>,
    receiver: Option<mpsc::Receiver<Completion<T>>>,
    workers: Vec<JoinHandle<()>>,
    pub wake: UnixStream,
    notify: Arc<UnixStream>,
}

impl<T: Send + 'static> Jobs<T> {
    pub fn new(limit: usize) -> Result<Self> {
        Self::with_workers(limit, limit)
    }

    pub fn with_workers(limit: usize, workers: usize) -> Result<Self> {
        if limit == 0 {
            bail!("background job limit must be positive");
        }
        anyhow::ensure!(
            workers > 0 && workers <= limit,
            "invalid background worker count"
        );
        let (wake, notify) = UnixStream::pair().context("creating background job wake channel")?;
        wake.set_nonblocking(true)?;
        notify.set_nonblocking(true)?;
        let notify = Arc::new(notify);
        let (sender, jobs) = mpsc::sync_channel::<Job<T>>(limit);
        let (completed, receiver) = mpsc::sync_channel(limit);
        let jobs = Arc::new(Mutex::new(jobs));
        let mut dispatcher = Self {
            limit,
            pending: HashSet::new(),
            sender: Some(sender),
            receiver: Some(receiver),
            workers: Vec::new(),
            wake,
            notify: notify.clone(),
        };
        for _ in 0..workers {
            let jobs = Arc::clone(&jobs);
            let completed = completed.clone();
            let notify = notify.clone();
            let worker = thread::Builder::new()
                .spawn(move || {
                    loop {
                        // The receiver lock protects only queue access, never a job.
                        let job = {
                            let receiver = jobs.lock().unwrap_or_else(|error| error.into_inner());
                            receiver.recv()
                        };
                        let Ok(Job { key, run }) = job else {
                            return;
                        };
                        let result = match catch_unwind(AssertUnwindSafe(run)) {
                            Ok(result) => result,
                            Err(panic) => {
                                Err(crate::transport::mark_outcome_unknown(panic_error(panic)))
                            }
                        };
                        if completed.send(Completion { key, result }).is_err() {
                            // Drop closes the result receiver before joining. Still
                            // run accepted queued jobs, without blocking on results.
                            continue;
                        }
                        if signal(&notify).is_err() {
                            return;
                        }
                    }
                })
                .context("starting background job worker")?;
            dispatcher.workers.push(worker);
        }
        Ok(dispatcher)
    }

    pub fn contains(&self, key: &str) -> bool {
        self.pending.contains(key)
    }

    pub fn is_full(&self) -> bool {
        self.pending.len() >= self.limit
    }

    pub fn submit(
        &mut self,
        key: String,
        job: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> Result<()> {
        if self.contains(&key) {
            bail!("background job already pending: {key}");
        }
        if self.is_full() {
            bail!("background job limit reached");
        }
        self.check_workers()?;
        let sender = self
            .sender
            .as_ref()
            .context("background jobs are shut down")?;
        let queued = Job {
            key: key.clone(),
            run: Box::new(job),
        };
        match sender.try_send(queued) {
            Ok(()) => {
                self.pending.insert(key);
                Ok(())
            }
            Err(mpsc::TrySendError::Full(_)) => bail!("background job queue is full"),
            Err(mpsc::TrySendError::Disconnected(_)) => {
                bail!("background job workers disconnected")
            }
        }
    }

    /// Drain notifications before results: a concurrent publication either gets
    /// consumed here or leaves a readable notification for the next UI turn.
    pub fn latest(&mut self) -> Result<Vec<Completion<T>>> {
        self.drain_wake()?;
        self.collect()
    }

    fn drain_wake(&mut self) -> Result<()> {
        let mut bytes = [0u8; 256];
        loop {
            match self.wake.read(&mut bytes) {
                Ok(0) => bail!("background job wake channel closed"),
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => return Err(error).context("reading background job wake channel"),
            }
        }
        Ok(())
    }

    fn collect(&mut self) -> Result<Vec<Completion<T>>> {
        let mut completions = Vec::new();
        loop {
            let received = self
                .receiver
                .as_ref()
                .context("background jobs are shut down")?
                .try_recv();
            match received {
                Ok(completion) => {
                    if !self.pending.remove(&completion.key) {
                        bail!(
                            "completion for an unknown background job: {}",
                            completion.key
                        );
                    }
                    completions.push(completion);
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    bail!("background job workers disconnected")
                }
            }
        }
        self.check_workers()?;
        Ok(completions)
    }

    /// Shutdown is the only blocking path: close admission, collect every
    /// outstanding accepted result, then join the fixed worker pool.
    pub fn finish(mut self) -> Result<Vec<Completion<T>>> {
        self.sender.take();
        let mut completions = Vec::with_capacity(self.pending.len());
        let mut failure = None;
        while !self.pending.is_empty() {
            let received = self.receiver.as_ref().unwrap().recv();
            match received {
                Ok(completion) => {
                    if !self.pending.remove(&completion.key) {
                        failure = Some(anyhow!(
                            "completion for an unknown background job: {}",
                            completion.key
                        ));
                        break;
                    }
                    completions.push(completion);
                }
                Err(_) => {
                    failure = Some(anyhow!(
                        "background workers exited without completing accepted jobs"
                    ));
                    break;
                }
            }
        }
        // Even an internal failure must not leave a sender blocked on shutdown.
        self.receiver.take();
        let joined = self.join_workers();
        if let Some(error) = failure {
            return Err(error);
        }
        joined?;
        Ok(completions)
    }

    fn check_workers(&self) -> Result<()> {
        if self.workers.iter().any(JoinHandle::is_finished) {
            bail!("background job worker exited unexpectedly");
        }
        Ok(())
    }

    fn join_workers(&mut self) -> Result<()> {
        let mut failure = None;
        for worker in self.workers.drain(..) {
            if let Err(panic) = worker.join() {
                failure.get_or_insert_with(|| panic_error(panic));
            }
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

impl<T: Send + 'static> Drop for Jobs<T> {
    fn drop(&mut self) {
        self.sender.take();
        self.receiver.take();
        let _ = self.join_workers();
    }
}

struct Admission {
    remote: bool,
    upload: bool,
}

struct ScopedDispatcher<T: Send + 'static> {
    jobs: Jobs<T>,
    live: HashSet<u64>,
    ready: HashMap<u64, Vec<Completion<T>>>,
    admitted: HashMap<String, Admission>,
    next: u64,
}

impl<T: Send + 'static> ScopedDispatcher<T> {
    fn remote_limit(&self) -> usize {
        self.jobs.limit.saturating_sub(2).max(1)
    }

    fn remote_pending(&self) -> usize {
        self.admitted.values().filter(|job| job.remote).count()
    }

    fn full(&self) -> bool {
        self.jobs.pending.len() + self.ready.values().map(Vec::len).sum::<usize>()
            >= self.jobs.limit
    }

    fn collect(&mut self) -> Result<()> {
        for completion in self.jobs.collect()? {
            self.admitted.remove(&completion.key);
            let (scope, key) = completion
                .key
                .split_once(':')
                .context("invalid scoped job key")?;
            let scope = scope.parse::<u64>()?;
            if self.live.contains(&scope) {
                self.ready.entry(scope).or_default().push(Completion {
                    key: key.to_owned(),
                    result: completion.result,
                });
            }
        }
        Ok(())
    }
}

/// Generation-local handles share the terminal's eight management workers.
/// Keys and completions never escape their scope, even when native IDs repeat.
pub(crate) struct Scope<T: Send + 'static> {
    shared: Arc<Mutex<ScopedDispatcher<T>>>,
    id: u64,
    remote: bool,
    pub wake: UnixStream,
}

impl<T: Send + 'static> Scope<T> {
    pub fn new(limit: usize) -> Result<Self> {
        let jobs = Jobs::new(limit)?;
        let wake = jobs.wake.try_clone()?;
        Ok(Self {
            shared: Arc::new(Mutex::new(ScopedDispatcher {
                jobs,
                live: HashSet::from([0]),
                ready: HashMap::new(),
                admitted: HashMap::new(),
                next: 0,
            })),
            id: 0,
            remote: false,
            wake,
        })
    }

    pub fn scope(&self) -> Result<Self> {
        self.scope_for(false)
    }

    pub fn scope_for(&self, remote: bool) -> Result<Self> {
        let mut shared = self.shared.lock().unwrap();
        let wake = shared.jobs.wake.try_clone()?;
        shared.next = shared.next.checked_add(1).context("job scope exhausted")?;
        let id = shared.next;
        shared.live.insert(id);
        Ok(Self {
            shared: Arc::clone(&self.shared),
            id,
            remote,
            wake,
        })
    }

    /// Wake the existing poll loop after publishing intermediate job progress.
    pub fn progress_wake(&self) -> impl Fn() + Send + 'static {
        let notify = self.shared.lock().unwrap().jobs.notify.clone();
        move || {
            let _ = signal(&notify);
        }
    }
    fn key(&self, key: &str) -> String {
        format!("{}:{key}", self.id)
    }

    pub fn contains(&self, key: &str) -> bool {
        let shared = self.shared.lock().unwrap();
        shared.jobs.contains(&self.key(key))
            || shared
                .ready
                .get(&self.id)
                .is_some_and(|ready| ready.iter().any(|item| item.key == key))
    }

    pub fn is_full(&self) -> bool {
        let shared = self.shared.lock().unwrap();
        shared.full() || (self.remote && shared.remote_pending() >= shared.remote_limit())
    }

    pub fn submit(
        &mut self,
        key: String,
        job: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> Result<()> {
        self.submit_job(key, false, job)
    }

    /// Admit a long upload without using every overall or remote management slot.
    pub fn submit_upload(
        &mut self,
        key: String,
        job: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> Result<()> {
        self.submit_job(key, true, job)
    }

    fn submit_job(
        &mut self,
        key: String,
        upload: bool,
        job: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> Result<()> {
        let mut shared = self.shared.lock().unwrap();
        anyhow::ensure!(!shared.full(), "background job limit reached");
        anyhow::ensure!(
            !self.remote || shared.remote_pending() < shared.remote_limit(),
            "remote management capacity reached; local workers remain reserved"
        );
        if upload {
            const MAX_UPLOADS: usize = 2;
            let limit = shared.jobs.limit.saturating_sub(1).min(MAX_UPLOADS);
            anyhow::ensure!(
                shared.admitted.values().filter(|job| job.upload).count() < limit,
                "attachment upload capacity reached; management workers remain reserved"
            );
            anyhow::ensure!(
                !self.remote
                    || shared
                        .admitted
                        .values()
                        .filter(|job| job.remote && job.upload)
                        .count()
                        < shared.remote_limit().saturating_sub(1),
                "remote attachment upload capacity reached; remote management remains reserved"
            );
        }
        anyhow::ensure!(
            !shared
                .ready
                .get(&self.id)
                .is_some_and(|ready| ready.iter().any(|item| item.key == key)),
            "background job already pending: {key}"
        );
        let key = self.key(&key);
        if self.remote || upload {
            shared.jobs.submit(key.clone(), job)?;
            shared.admitted.insert(
                key,
                Admission {
                    remote: self.remote,
                    upload,
                },
            );
            Ok(())
        } else {
            shared.jobs.submit(key, job)
        }
    }

    pub fn latest(&mut self) -> Result<Vec<Completion<T>>> {
        let mut shared = self.shared.lock().unwrap();
        // The coordinator owns the descriptor. A child may collect a result
        // for an already serviced scope but must leave its wake for next turn.
        if self.id == 0 {
            shared.jobs.drain_wake()?;
        }
        shared.collect()?;
        Ok(shared.ready.remove(&self.id).unwrap_or_default())
    }

    /// Drain this scope outside the UI loop without consuming its poll wake.
    /// Never wait holding the shared dispatcher lock.
    pub fn finish(self) -> Result<Vec<Completion<T>>> {
        let prefix = format!("{}:", self.id);
        let mut completed = Vec::new();
        loop {
            {
                let mut shared = self.shared.lock().unwrap();
                shared.collect()?;
                completed.extend(shared.ready.remove(&self.id).unwrap_or_default());
                if !shared
                    .jobs
                    .pending
                    .iter()
                    .any(|key| key.starts_with(&prefix))
                {
                    return Ok(completed);
                }
            }
            thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}

impl<T: Send + 'static> Drop for Scope<T> {
    fn drop(&mut self) {
        let mut shared = self.shared.lock().unwrap();
        shared.live.remove(&self.id);
        shared.ready.remove(&self.id);
    }
}

fn panic_error(panic: Box<dyn Any + Send>) -> anyhow::Error {
    if let Some(message) = panic.downcast_ref::<String>() {
        anyhow!("background job panicked: {message}")
    } else if let Some(message) = panic.downcast_ref::<&str>() {
        anyhow!("background job panicked: {message}")
    } else {
        anyhow!("background job panicked with a non-string payload")
    }
}

fn signal(mut notify: &UnixStream) -> io::Result<()> {
    loop {
        match notify.write(&[1]) {
            Ok(1) => return Ok(()),
            Ok(_) => return Err(io::ErrorKind::WriteZero.into()),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            // A full nonblocking socket is already readable. The result was
            // queued first, so draining that wake cannot lose its completion.
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::net::UnixListener,
        sync::atomic::{AtomicBool, Ordering},
        time::Duration,
    };

    #[test]
    fn generation_scopes_keep_identical_native_job_keys_and_results_separate() {
        let shared = Scope::new(2).unwrap();
        let mut first = shared.scope().unwrap();
        let mut second = shared.scope().unwrap();
        first
            .submit("manage:window:same-id".into(), || Ok(11))
            .unwrap();
        second
            .submit("manage:window:same-id".into(), || Ok(22))
            .unwrap();
        let mut first = first.finish().unwrap();
        let mut second = second.finish().unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(second.len(), 1);
        assert_eq!(first.pop().unwrap().result.unwrap(), 11);
        assert_eq!(second.pop().unwrap().result.unwrap(), 22);
    }

    #[test]
    fn long_uploads_leave_local_and_remote_management_admission() {
        for remote_uploads in [false, true] {
            let shared = Scope::new(8).unwrap();
            let mut first = shared.scope_for(remote_uploads).unwrap();
            let mut second = shared.scope_for(remote_uploads).unwrap();
            let mut local = shared.scope().unwrap();
            let mut remote = shared.scope_for(true).unwrap();
            let (release_first, blocked_first) = mpsc::channel();
            let (release_second, blocked_second) = mpsc::channel();
            first
                .submit_upload("first".into(), move || {
                    blocked_first.recv()?;
                    Ok(1)
                })
                .unwrap();
            second
                .submit_upload("second".into(), move || {
                    blocked_second.recv()?;
                    Ok(2)
                })
                .unwrap();
            for scope in [&mut local, &mut remote] {
                assert!(scope.submit_upload("overflow".into(), || Ok(99)).is_err());
                let (progress, observed) = mpsc::channel();
                scope
                    .submit("manage".into(), move || {
                        progress.send(())?;
                        Ok(3)
                    })
                    .unwrap();
                observed.recv_timeout(Duration::from_secs(2)).unwrap();
            }
            release_first.send(()).unwrap();
            assert_eq!(first.finish().unwrap().pop().unwrap().result.unwrap(), 1);
            remote
                .submit_upload("now available".into(), || Ok(4))
                .unwrap();
            release_second.send(()).unwrap();
            assert_eq!(second.finish().unwrap().pop().unwrap().result.unwrap(), 2);
            assert_eq!(local.finish().unwrap().pop().unwrap().result.unwrap(), 3);
            assert_eq!(remote.finish().unwrap().len(), 2);
        }
    }

    #[test]
    fn long_remote_upload_cannot_fill_a_smaller_remote_quota() {
        let shared = Scope::new(4).unwrap();
        let mut uploading = shared.scope_for(true).unwrap();
        let mut managing = shared.scope_for(true).unwrap();
        let (release, blocked) = mpsc::channel();
        uploading
            .submit_upload("upload".into(), move || {
                blocked.recv()?;
                Ok(1)
            })
            .unwrap();
        assert!(
            managing
                .submit_upload("second upload".into(), || Ok(2))
                .is_err()
        );
        managing.submit("manage".into(), || Ok(3)).unwrap();
        assert_eq!(managing.finish().unwrap().pop().unwrap().result.unwrap(), 3);
        release.send(()).unwrap();
        assert_eq!(
            uploading.finish().unwrap().pop().unwrap().result.unwrap(),
            1
        );
    }

    #[test]
    fn retirement_drains_upload_receipt_without_draining_the_ui_wake() {
        let mut ui = Scope::new(8).unwrap();
        let mut retiring = ui.scope().unwrap();
        let mut observing = ui.scope().unwrap();
        let wake = retiring.progress_wake();
        let (cancel, canceled) = mpsc::channel();
        retiring
            .submit_upload("upload".into(), move || {
                wake();
                canceled.recv()?;
                bail!("upload canceled")
            })
            .unwrap();
        let mut fd = libc::pollfd {
            fd: std::os::fd::AsRawFd::as_raw_fd(&ui.wake),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(unsafe { libc::poll(&mut fd, 1, 2000) }, 1);
        assert!(observing.latest().unwrap().is_empty());
        assert_eq!(unsafe { libc::poll(&mut fd, 1, 0) }, 1);
        cancel.send(()).unwrap();
        let mut completed: Vec<Completion<()>> = retiring.finish().unwrap();
        assert_eq!(
            completed.pop().unwrap().result.unwrap_err().to_string(),
            "upload canceled"
        );
        assert_eq!(unsafe { libc::poll(&mut fd, 1, 0) }, 1);
        assert!(ui.latest().unwrap().is_empty());
    }

    #[test]
    fn stalled_remote_management_cannot_occupy_the_local_worker_reserve() {
        let shared = Scope::new(8).unwrap();
        let mut remote = shared.scope_for(true).unwrap();
        let mut local = shared.scope().unwrap();
        let mut release = Vec::new();
        for index in 0..6 {
            let (sender, receiver) = mpsc::channel();
            release.push(sender);
            remote
                .submit(format!("remote:{index}"), move || {
                    receiver.recv()?;
                    Ok(index)
                })
                .unwrap();
        }
        assert!(remote.is_full());
        assert!(!local.is_full());
        assert!(remote.submit("overflow".into(), || Ok(99)).is_err());
        let (progress, observed) = mpsc::channel();
        local
            .submit("local".into(), move || {
                progress.send(())?;
                Ok(42)
            })
            .unwrap();
        observed.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(local.finish().unwrap().pop().unwrap().result.unwrap(), 42);
        for sender in release {
            sender.send(()).unwrap();
        }
        assert_eq!(remote.finish().unwrap().len(), 6);
    }

    fn wait_for_wake<T: Send + 'static>(jobs: &mut Jobs<T>) {
        jobs.wake.set_nonblocking(false).unwrap();
        jobs.wake
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        jobs.wake.read_exact(&mut [0]).unwrap();
        jobs.wake.set_nonblocking(true).unwrap();
    }

    #[test]
    fn distinct_keys_progress_while_another_job_is_blocked() {
        let mut jobs = Jobs::new(2).unwrap();
        let (release, blocked) = mpsc::channel();
        let (started, running) = mpsc::channel();
        jobs.submit("blocked".into(), move || {
            started.send(())?;
            blocked.recv()?;
            Ok(1)
        })
        .unwrap();
        running.recv_timeout(Duration::from_secs(2)).unwrap();
        jobs.submit("ready".into(), || Ok(2)).unwrap();
        wait_for_wake(&mut jobs);
        let mut completed = jobs.latest().unwrap();
        assert_eq!(completed.len(), 1);
        let completion = completed.pop().unwrap();
        assert_eq!(completion.key, "ready");
        assert_eq!(completion.result.unwrap(), 2);
        assert!(!jobs.contains("ready"));
        assert!(jobs.contains("blocked"));
        release.send(()).unwrap();
        let mut completed = jobs.finish().unwrap();
        assert_eq!(completed.len(), 1);
        assert_eq!(completed.pop().unwrap().result.unwrap(), 1);
    }

    #[test]
    fn duplicate_and_limit_rejection_include_unconsumed_results() {
        let mut jobs = Jobs::new(2).unwrap();
        let (release_one, blocked_one) = mpsc::channel();
        let (release_two, blocked_two) = mpsc::channel();
        jobs.submit("one".into(), move || {
            blocked_one.recv()?;
            Ok(1)
        })
        .unwrap();
        jobs.submit("two".into(), move || {
            blocked_two.recv()?;
            Ok(2)
        })
        .unwrap();
        let rejected_ran = Arc::new(AtomicBool::new(false));
        for key in ["one", "three"] {
            let ran = Arc::clone(&rejected_ran);
            assert!(
                jobs.submit(key.into(), move || {
                    ran.store(true, Ordering::Relaxed);
                    Ok(99)
                })
                .is_err()
            );
        }
        release_one.send(()).unwrap();
        wait_for_wake(&mut jobs);
        assert!(jobs.contains("one"));
        assert!(jobs.is_full());
        assert!(jobs.submit("three".into(), || Ok(3)).is_err());
        let mut completed = jobs.latest().unwrap();
        assert_eq!(completed.len(), 1);
        assert_eq!(completed.pop().unwrap().result.unwrap(), 1);
        assert!(!jobs.contains("one"));
        assert!(!jobs.is_full());
        // Reusing a consumed key never depends on a worker exiting.
        jobs.submit("one".into(), || Ok(3)).unwrap();
        release_two.send(()).unwrap();
        let mut values: Vec<_> = jobs
            .finish()
            .unwrap()
            .into_iter()
            .map(|completion| completion.result.unwrap())
            .collect();
        values.sort_unstable();
        assert_eq!(values, [2, 3]);
        assert!(!rejected_ran.load(Ordering::Relaxed));
    }

    #[test]
    fn finish_collects_all_accepted_work() {
        let mut jobs = Jobs::new(2).unwrap();
        let (release_one, blocked_one) = mpsc::channel();
        let (release_two, blocked_two) = mpsc::channel();
        jobs.submit("one".into(), move || {
            blocked_one.recv()?;
            Ok(1)
        })
        .unwrap();
        jobs.submit("two".into(), move || {
            blocked_two.recv()?;
            Ok(2)
        })
        .unwrap();
        release_two.send(()).unwrap();
        release_one.send(()).unwrap();
        let mut completed = jobs.finish().unwrap();
        completed.sort_by(|left, right| left.key.cmp(&right.key));
        assert_eq!(completed.len(), 2);
        assert_eq!(completed.remove(0).result.unwrap(), 1);
        assert_eq!(completed.remove(0).result.unwrap(), 2);
    }

    #[test]
    fn unknown_outcome_marker_survives_worker_completion() {
        let mut jobs = Jobs::new(1).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("control.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let request = crate::transport::test_wire::read_request(&mut stream).unwrap();
            assert!(matches!(
                request.operation,
                bkpr_protocol::Operation::Shutdown
            ));
            // Accept the request but lose its reply: replay is not safe.
        });
        jobs.submit("unknown".into(), move || {
            crate::transport::checked(&socket, bkpr_protocol::Operation::Shutdown)
                .map(|_| ())
                .context("dispatching a background mutation")
        })
        .unwrap();
        let mut completed = jobs.finish().unwrap();
        server.join().unwrap();
        let error = completed.pop().unwrap().result.unwrap_err();
        assert!(crate::transport::outcome_unknown(&error), "{error:#}");
    }

    #[test]
    fn panic_is_an_explicit_failed_completion() {
        let mut jobs = Jobs::<()>::new(1).unwrap();
        jobs.submit("panic".into(), || panic!("controlled worker panic"))
            .unwrap();
        let mut completed = jobs.finish().unwrap();
        let completion = completed.pop().unwrap();
        assert_eq!(completion.key, "panic");
        let error = completion.result.unwrap_err();
        assert!(format!("{error:#}").contains("controlled worker panic"));
        assert!(crate::transport::outcome_unknown(&error), "{error:#}");
    }
}
