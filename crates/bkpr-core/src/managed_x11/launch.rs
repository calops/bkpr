use anyhow::{Context, Result, bail, ensure};
use std::{
    io::Read,
    net::Shutdown,
    os::{fd::OwnedFd, unix::net::UnixStream},
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    sync::{Arc, Condvar, Mutex},
    thread,
    time::{Duration, Instant},
};

use super::{START_TIMEOUT, Startup};

const CLEANUP_TIMEOUT: Duration = Duration::from_secs(3);
const START_REPLY_BYTES: usize = 4096;

type ExitHandler = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct Completion {
    state: Mutex<ExitState>,
    changed: Condvar,
}

#[derive(Default)]
struct ExitState {
    status: Option<std::io::Result<ExitStatus>>,
    handler: Option<ExitHandler>,
}

pub(crate) struct ManagedX11 {
    socket: PathBuf,
    password: Arc<str>,
    control: UnixStream,
    completion: Arc<Completion>,
}

impl ManagedX11 {
    pub(crate) fn launch(
        cwd: &Path,
        geometry: (u16, u16),
        argv: &[impl AsRef<std::ffi::OsStr>],
    ) -> Result<Self> {
        let (control, child) =
            UnixStream::pair().context("creating private Xvnc control stream")?;
        control.set_read_timeout(Some(START_TIMEOUT + CLEANUP_TIMEOUT))?;
        let mut command = Command::new("/proc/self/exe");
        command
            .arg("--managed-x11-geometry")
            .arg(format!("{}x{}", geometry.0, geometry.1))
            .arg("--cwd")
            .arg(cwd)
            .arg("--")
            .args(argv)
            .stdin(Stdio::from(OwnedFd::from(child.try_clone()?)))
            .stdout(Stdio::from(OwnedFd::from(child)));
        let completion = Arc::new(Completion::default());
        let worker = completion.clone();
        thread::Builder::new()
            .name("bkpr-xvnc-wait".into())
            .spawn(move || {
                let status = match command.spawn() {
                    Ok(mut child) => {
                        // No daemon-side copy can keep the supervisor's end alive.
                        drop(command);
                        child.wait()
                    }
                    Err(error) => Err(error),
                };
                let handler = {
                    let mut state = worker.state.lock().unwrap();
                    state.status = Some(status);
                    state.handler.take()
                };
                worker.changed.notify_all();
                if let Some(handler) = handler {
                    handler();
                }
            })
            .context("starting Xvnc ownership worker")?;
        match read_startup(&control).or_else(|error| {
            let state = completion.state.lock().unwrap();
            if let Some(Err(spawn_error)) = &state.status {
                bail!("starting private Xvnc supervisor: {spawn_error}");
            }
            Err(error)
        })? {
            Startup::Ready { socket, password } => Ok(Self {
                socket,
                password: password.into(),
                control,
                completion,
            }),
            Startup::Failed(error) => bail!("private Xvnc startup failed: {error}"),
        }
    }

    pub(crate) fn endpoint(&self) -> (&Path, &Arc<str>) {
        (&self.socket, &self.password)
    }

    pub(crate) fn open_viewport_host(&self) -> Result<tokio::net::UnixStream> {
        let control = self.control.try_clone()?;
        control.set_nonblocking(true)?;
        Ok(tokio::net::UnixStream::from_std(control)?)
    }

    pub(crate) fn on_exit(&self, handler: impl FnOnce() + Send + 'static) {
        let mut state = self.completion.state.lock().unwrap();
        if state.status.is_some() {
            drop(state);
            handler();
        } else {
            assert!(state.handler.is_none(), "Xvnc exit already subscribed");
            state.handler = Some(Box::new(handler));
        }
    }

    pub(crate) fn exited(&self) -> bool {
        self.completion.state.lock().unwrap().status.is_some()
    }

    pub(crate) fn request_stop(&self) {
        let _ = self.control.shutdown(Shutdown::Write);
    }

    pub(crate) fn wait_stopped(&self, deadline: Instant) -> Result<()> {
        let state = self.completion.state.lock().unwrap();
        let (state, _) = self
            .completion
            .changed
            .wait_timeout_while(
                state,
                deadline.saturating_duration_since(Instant::now()),
                |state| state.status.is_none(),
            )
            .unwrap();
        match state
            .status
            .as_ref()
            .context("private Xvnc cleanup timed out")?
        {
            Ok(status) if status.success() => Ok(()),
            Ok(status) => bail!("private Xvnc supervisor did not finish cleanup ({status})"),
            Err(error) => bail!("reaping private Xvnc supervisor: {error}"),
        }
    }
}

fn read_startup(mut stream: &UnixStream) -> Result<Startup> {
    let mut bytes = [0; START_REPLY_BYTES];
    let mut used = 0;
    while used < bytes.len() {
        let n = stream
            .read(&mut bytes[used..])
            .context("waiting for private Xvnc startup")?;
        ensure!(n != 0, "private Xvnc supervisor did not report startup");
        if let Some(end) = bytes[used..used + n].iter().position(|byte| *byte == b'\n') {
            return serde_json::from_slice(&bytes[..used + end])
                .context("decoding private Xvnc startup receipt");
        }
        used += n;
    }
    bail!("private Xvnc supervisor startup receipt exceeded its size limit")
}
