//! The processes that run and draw one widget, and what they answer.

use crate::area::{Area, Surface};
use anyhow::{Context, Result, bail, ensure};
use std::{
    ffi::{CString, OsStr},
    fs::File,
    io::{BufReader, ErrorKind, Read, Write},
    os::{
        fd::{AsRawFd, OwnedFd, RawFd},
        unix::{fs::MetadataExt, net::UnixStream},
    },
    path::Path,
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
use tokio::sync::SemaphorePermit;

/// Bytes that a pipe to or from a process holds, if the system allows that many.
pub(crate) const PIPE_BYTES: usize = 1 << 20;
/// Largest scene passed on to the GPU process, in bytes. That process checks its content.
pub(crate) const MAX_SCENE: usize = 20 << 20;
pub(crate) const MAX_ERROR_BYTES: usize = 4096;
pub(crate) const MAX_RECTS: u32 = 64;

/// Runs widgets where a client can't start programs of its own, such as in an Android service.
///
/// It takes the place of the checked host program, so what it starts must come with the client.
pub trait Launcher: Send + Sync {
    /// Let a new process speak the host's protocol over these pipe ends, which it reads from and
    /// writes to. It must lock itself in before it reads anything.
    ///
    /// Don't wait for it: a process that never comes up, or fails, closes its ends.
    ///
    /// # Errors
    ///
    /// When no process can be started. Its pipe ends are closed then.
    fn launch(&self, input: OwnedFd, output: OwnedFd) -> Result<Box<dyn Launched>>;
}

/// One process that a [`Launcher`] started.
pub trait Launched: Send {
    /// End the process, even if a script is stuck in it, and wait until it is gone or can't be
    /// waited for any longer. Called once, on one of the widget's own threads.
    fn end(&mut self);
}

/// A widget program that was checked, and stays the checked one until it is started.
pub struct Program(Start);

enum Start {
    Command {
        command: Box<Command>,
        /// The open file that `command` names, if that is how it is named.
        _file: Option<File>,
    },
    Launcher(Arc<dyn Launcher>),
}

/// Open a widget program and check that it can run and nobody else could have written it.
///
/// It must be an absolute path to a read-only file owned by root or this user. It is run
/// through the checked descriptor, so replacing the path afterwards has no effect.
pub fn trusted(path: &Path) -> Result<Program> {
    ensure!(
        path.is_absolute(),
        "a widget program isn't an absolute path"
    );
    let file = File::open(path).context("opening a widget program")?;
    let found = file.metadata()?;
    // SAFETY: has no preconditions.
    let user = unsafe { libc::geteuid() };
    ensure!(
        found.is_file() && [0, user].contains(&found.uid()) && found.mode() & 0o222 == 0,
        "a widget program must be a read-only file owned by you or root"
    );
    let path = format!("/proc/self/fd/{}", file.as_raw_fd());
    let checked = CString::new(path.as_str())?;
    // SAFETY: a terminated string that outlives the call. Unlike the mode, this also covers
    // a file system that lets nothing run.
    ensure!(
        unsafe { libc::access(checked.as_ptr(), libc::X_OK) } == 0,
        "a widget program can't be run"
    );
    Ok(Program(Start::Command {
        command: Box::new(Command::new(path)),
        _file: Some(file),
    }))
}

pub(crate) enum Process {
    Child(Child),
    Launched(Box<dyn Launched>),
}

/// One host process, ended on every exit path, and reaped if it is a child.
pub(crate) struct Host<'a> {
    pub(crate) process: Process,
    input: File,
    output: BufReader<File>,
    /// Becomes readable when the widget is dropped.
    cancel: HostCancel<'a>,
    startup_cancel: Option<UnixStream>,
    // Declared last: released only after `drop` has reaped the process.
    _permit: Option<SemaphorePermit<'static>>,
}

enum HostCancel<'a> {
    Borrowed(&'a UnixStream),
    Owned(UnixStream),
}

impl HostCancel<'_> {
    fn fd(&self) -> RawFd {
        match self {
            Self::Borrowed(stream) => stream.as_raw_fd(),
            Self::Owned(stream) => stream.as_raw_fd(),
        }
    }
}

impl<'a> Host<'a> {
    pub(crate) fn start(
        program: &mut Program,
        permit: Option<SemaphorePermit<'static>>,
        cancel: &'a UnixStream,
    ) -> Result<Self> {
        Self::spawn(program, permit, HostCancel::Borrowed(cancel))
    }

    fn spawn(
        program: &mut Program,
        permit: Option<SemaphorePermit<'static>>,
        cancel: HostCancel<'a>,
    ) -> Result<Self> {
        let (process, input, output) = program.start().context("starting the widget host")?;
        let host = Self {
            process,
            input: input.into(),
            output: BufReader::with_capacity(PIPE_BYTES, output.into()),
            cancel,
            startup_cancel: None,
            _permit: permit,
        };
        for fd in [host.input.as_raw_fd(), host.output.get_ref().as_raw_fd()] {
            // SAFETY: `host` owns both descriptors, and only this side's flags change.
            let set = unsafe {
                // Only saves switches between the processes, so it may be refused.
                #[cfg(target_os = "linux")]
                libc::fcntl(fd, libc::F_SETPIPE_SZ, PIPE_BYTES as libc::c_int);
                let flags = libc::fcntl(fd, libc::F_GETFL);
                flags >= 0 && libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) == 0
            };
            ensure!(set, "preparing the widget host's pipes");
        }
        Ok(host)
    }

    /// Wait until the descriptor is ready. Fails at the deadline or once canceled.
    fn wait(&self, fd: RawFd, events: libc::c_short, deadline: Instant) -> Result<()> {
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            ensure!(!left.is_zero(), "it took too long to draw");
            let mut polls = [
                libc::pollfd {
                    fd,
                    events,
                    revents: 0,
                },
                libc::pollfd {
                    fd: self.cancel.fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: self.startup_cancel.as_ref().map_or(-1, AsRawFd::as_raw_fd),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let descriptors = if self.startup_cancel.is_some() { 3 } else { 2 };
            // SAFETY: initialized entries whose descriptors outlive the call.
            let count =
                unsafe { libc::poll(polls.as_mut_ptr(), descriptors, left.as_millis() as i32 + 1) };
            ensure!(
                polls[1].revents == 0 && polls[2].revents == 0,
                "it was stopped"
            );
            if count > 0 {
                ensure!(Instant::now() < deadline, "it took too long to draw");
                return Ok(());
            }
        }
    }

    pub(crate) fn write(&mut self, mut bytes: &[u8], deadline: Instant) -> Result<()> {
        while !bytes.is_empty() {
            self.wait(self.input.as_raw_fd(), libc::POLLOUT, deadline)?;
            match self.input.write(bytes) {
                Ok(count) => bytes = &bytes[count..],
                Err(error) if retry(&error) => {}
                Err(_) => bail!("its process ended early"),
            }
        }
        Ok(())
    }

    pub(crate) fn read(&mut self, bytes: &mut [u8], deadline: Instant) -> Result<()> {
        let mut done = 0;
        while done < bytes.len() {
            if self.output.buffer().is_empty() {
                self.wait(self.output.get_ref().as_raw_fd(), libc::POLLIN, deadline)?;
            }
            match self.output.read(&mut bytes[done..]) {
                Ok(0) => bail!("its process ended early"),
                Ok(count) => done += count,
                Err(error) if retry(&error) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    fn number(&mut self, deadline: Instant) -> Result<u32> {
        let mut bytes = [0; 4];
        self.read(&mut bytes, deadline)?;
        Ok(u32::from_le_bytes(bytes))
    }
}

impl Program {
    /// Add an argument. A launcher has none.
    pub fn arg(&mut self, value: impl AsRef<OsStr>) {
        if let Start::Command { command, .. } = &mut self.0 {
            command.arg(value);
        }
    }

    pub(crate) fn launched(launcher: Arc<dyn Launcher>) -> Self {
        Self(Start::Launcher(launcher))
    }

    /// Start it. Returns the ends of its pipes to write to and to read from.
    fn start(&mut self) -> Result<(Process, OwnedFd, OwnedFd)> {
        match &mut self.0 {
            Start::Command { command, .. } => {
                let mut child = command
                    .env_clear()
                    .current_dir("/")
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()?;
                let input = child.stdin.take().expect("piped").into();
                let output = child.stdout.take().expect("piped").into();
                Ok((Process::Child(child), input, output))
            }
            Start::Launcher(launcher) => {
                let (its_input, input) = std::io::pipe()?;
                let (output, its_output) = std::io::pipe()?;
                let process = launcher.launch(its_input.into(), its_output.into())?;
                Ok((Process::Launched(process), input.into(), output.into()))
            }
        }
    }

    /// A program that nobody checked.
    #[cfg(test)]
    pub(crate) fn unchecked(command: Command) -> Self {
        Self(Start::Command {
            command: Box::new(command),
            _file: None,
        })
    }
}

fn retry(error: &std::io::Error) -> bool {
    matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted)
}

impl Drop for Host<'_> {
    fn drop(&mut self) {
        match &mut self.process {
            Process::Child(child) => {
                let _ = child.kill();
                let _ = child.wait();
            }
            Process::Launched(process) => process.end(),
        }
    }
}

/// How often a widget may start its GPU process. Graphics drivers do crash now and then,
/// but a widget that keeps causing it stays on the CPU.
const GPU_STARTS: u8 = 2;

/// The process that draws one widget on the GPU. It gets scenes, never the script.
pub(crate) struct Gpu {
    program: Option<Program>,
    pub(crate) starts_left: u8,
    pub(crate) state: GpuState,
    /// Why it isn't there.
    pub(crate) why: String,
}

pub(crate) enum GpuState {
    Off,
    Starting {
        ready: mpsc::Receiver<Option<GpuReady>>,
        _cancel: UnixStream,
    },
    Drawing(Host<'static>),
}

pub(crate) struct GpuReady {
    host: Host<'static>,
    fill_cache: bool,
}

impl Gpu {
    pub(crate) fn new(program: Option<Program>) -> Self {
        Self {
            starts_left: if program.is_some() { GPU_STARTS } else { 0 },
            program,
            state: GpuState::Off,
            why: "none is set up".into(),
        }
    }

    /// Start the process, unless it runs or was started often enough.
    pub(crate) fn start(&mut self, cancel: &UnixStream, deadline: Instant) {
        if let (GpuState::Off, Some(program), 1..) =
            (&self.state, &mut self.program, self.starts_left)
        {
            self.starts_left -= 1;
            match Self::startup(program, cancel, deadline) {
                Ok(state) => self.state = state,
                Err(error) => self.stop(format!("{error:#}")),
            }
        }
    }

    fn startup(program: &mut Program, cancel: &UnixStream, deadline: Instant) -> Result<GpuState> {
        let (stop, starting) = UnixStream::pair()?;
        let mut host = Host::spawn(program, None, HostCancel::Owned(cancel.try_clone()?))?;
        host.startup_cancel = Some(starting);
        let (send, ready) = mpsc::channel();
        // Startup must expire even when there are no frames or the frame pipeline is full.
        std::thread::Builder::new()
            .name("widget-gpu-start".into())
            .spawn(move || {
                let mut status = [1];
                let reply = if host.read(&mut status, deadline).is_ok() && matches!(status, [0 | 2])
                {
                    host.startup_cancel = None;
                    Some(GpuReady {
                        host,
                        fill_cache: status == [2],
                    })
                } else {
                    drop(host);
                    None
                };
                let _ = send.send(reply);
            })?;
        Ok(GpuState::Starting {
            ready,
            _cancel: stop,
        })
    }

    /// Let the next start be quick: a second run, which gets no widget data, stores what
    /// the driver compiled. It ends by itself.
    fn fill_cache(&self) {
        static DONE: AtomicBool = AtomicBool::new(false);
        let Some(Program(Start::Command {
            command: program, ..
        })) = &self.program
        else {
            return;
        };
        if DONE.swap(true, Ordering::Relaxed) {
            return;
        }
        let filling = Command::new(program.get_program())
            .args(program.get_args())
            .arg("fill")
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        if let Ok(mut child) = filling {
            // Only reaps it. Without a thread, it stays a zombie until this client exits.
            let _ = std::thread::Builder::new()
                .name("widget-cache".into())
                .spawn(move || child.wait());
        }
    }

    /// End the process.
    pub(crate) fn stop(&mut self, why: String) {
        self.state = GpuState::Off;
        self.why = why;
    }

    /// Finish starting. Returns whether it can draw from now on.
    pub(crate) fn finish(&mut self, wait: bool) -> bool {
        if let GpuState::Starting { ready, .. } = &self.state {
            let reply = if wait {
                ready.recv().ok().flatten()
            } else {
                match ready.try_recv() {
                    Ok(reply) => reply,
                    Err(mpsc::TryRecvError::Empty) => return false,
                    Err(mpsc::TryRecvError::Disconnected) => None,
                }
            };
            match reply {
                Some(GpuReady { host, fill_cache }) => {
                    self.state = GpuState::Drawing(host);
                    if fill_cache {
                        self.fill_cache();
                    }
                }
                None => self.stop("no usable graphics driver".into()),
            }
        }
        matches!(self.state, GpuState::Drawing(_))
    }
}

/// The changed parts of one frame, on their way to be encoded.
#[derive(Default)]
pub(crate) struct Picture {
    pub(crate) on_gpu: bool,
    /// A new surface, which starts empty, and the area it is for.
    pub(crate) surface: Option<(Area, Surface)>,
    pub(crate) revision: u64,
    pub(crate) rects: Vec<[u32; 4]>,
    /// RGBA pixels of all rectangles, one after the other.
    pub(crate) pixels: Vec<u8>,
}

/// What one frame said, besides its pixels.
pub(crate) struct Reply {
    /// Wanted delay before the next frame, unless the widget is at rest.
    pub(crate) next: Option<Duration>,
    /// Content height in layout points.
    pub(crate) height: f64,
    /// Pixel bytes received.
    pub(crate) bytes: u64,
}

/// Fail with the text a process sent after its failure status.
fn failure(host: &mut Host<'_>, deadline: Instant) -> Result<()> {
    let length = host.number(deadline)? as usize;
    ensure!(length <= MAX_ERROR_BYTES, "malformed widget reply");
    let mut error = vec![0; length];
    host.read(&mut error, deadline)?;
    bail!("{}", String::from_utf8_lossy(&error))
}

/// Read what comes before one frame's pixels, or instead of them its scene. `None` means
/// this way of drawing can't show the frame.
pub(crate) fn reply(
    host: &mut Host<'_>,
    scene: &mut Vec<u8>,
    deadline: Instant,
) -> Result<Option<Reply>> {
    let mut status = [0];
    host.read(&mut status, deadline)?;
    match status {
        [0 | 2] => {}
        [3] => return Ok(None),
        _ => failure(host, deadline)?,
    }
    let next = host.number(deadline)?;
    let height = f64::from(host.number(deadline)?) / 1000.0;
    if status == [2] {
        let length = host.number(deadline)? as usize;
        ensure!(length <= MAX_SCENE, "malformed widget reply");
        scene.resize(length, 0);
        host.read(scene, deadline)?;
    }
    Ok(Some(Reply {
        next: (next != u32::MAX).then(|| Duration::from_micros(next.into())),
        height,
        bytes: 0,
    }))
}

/// Draw a scene on the GPU and read what changed.
pub(crate) fn draw(
    gpu: &mut Host<'_>,
    scene: &[u8],
    whole: bool,
    size: (u32, u32),
    picture: &mut Picture,
    deadline: Instant,
) -> Result<()> {
    let header = [size.0, size.1, u32::from(whole), scene.len() as u32];
    gpu.write(header.map(u32::to_le_bytes).as_flattened(), deadline)?;
    gpu.write(scene, deadline)?;
    let mut status = [0];
    gpu.read(&mut status, deadline)?;
    if status != [0] {
        failure(gpu, deadline)?;
    }
    rectangles(gpu, size, picture, deadline)
}

/// Read the changed parts of one frame, replacing the ones in `picture`.
pub(crate) fn rectangles(
    host: &mut Host<'_>,
    (width, height): (u32, u32),
    picture: &mut Picture,
    deadline: Instant,
) -> Result<()> {
    picture.rects.clear();
    picture.pixels.clear();
    let count = host.number(deadline)?;
    ensure!(count <= MAX_RECTS, "malformed widget reply");
    // All rectangles of a frame together carry at most one full surface.
    let mut bytes_left = u64::from(width) * u64::from(height) * 4;
    for _ in 0..count {
        let mut rect = [0; 4];
        for side in &mut rect {
            *side = host.number(deadline)?;
        }
        let [x0, y0, x1, y1] = rect;
        ensure!(
            x0 < x1 && x1 <= width && y0 < y1 && y1 <= height,
            "malformed widget reply"
        );
        let bytes = u64::from(x1 - x0) * u64::from(y1 - y0) * 4;
        bytes_left = bytes_left
            .checked_sub(bytes)
            .context("malformed widget reply")?;
        let start = picture.pixels.len();
        picture.pixels.resize(start + bytes as usize, 0);
        host.read(&mut picture.pixels[start..], deadline)?;
        picture.rects.push(rect);
    }
    Ok(())
}

// The check goes through `/proc`, and only Linux runs these programs.
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn only_a_program_that_can_run_and_nobody_can_change_is_trusted() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("host");
        assert!(trusted(&path).is_err(), "absent");
        std::fs::write(&path, "").unwrap();
        for (mode, usable) in [
            (0o555, true),
            (0o500, true),
            (0o444, false),
            (0o755, false),
            (0o575, false),
        ] {
            std::fs::set_permissions(&path, PermissionsExt::from_mode(mode)).unwrap();
            assert_eq!(trusted(&path).is_ok(), usable, "{mode:o}");
        }
        assert!(trusted(directory.path()).is_err(), "a directory");
        assert!(trusted(Path::new("host")).is_err(), "relative");
    }

    /// The program that the next test starts: what it was given, as its only own output.
    #[test]
    #[ignore = "a program for another test"]
    fn tell_what_it_was_given() {
        let variables = std::env::vars_os().count();
        let directory = std::env::current_dir().unwrap();
        println!("given {variables} variables in {}", directory.display());
    }

    #[test]
    fn the_checked_file_runs_without_an_environment_even_if_its_path_is_replaced() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("host");
        // Another process copies it. A file that this one had open for writing can be busy, as
        // other tests start programs meanwhile.
        let copied = Command::new("cp")
            .arg(std::env::current_exe().unwrap())
            .arg(&path)
            .status();
        assert!(copied.unwrap().success());
        std::fs::set_permissions(&path, PermissionsExt::from_mode(0o500)).unwrap();
        let mut program = trusted(&path).unwrap();
        let other = directory.path().join("other");
        std::fs::write(&other, "not a program").unwrap();
        std::fs::rename(&other, &path).unwrap();
        for argument in [
            "--ignored",
            "--exact",
            "--nocapture",
            "process::tests::tell_what_it_was_given",
        ] {
            program.arg(argument);
        }
        let (_wake, cancel) = UnixStream::pair().unwrap();
        let mut host = Host::start(&mut program, None, &cancel).unwrap();
        let end = Instant::now() + Duration::from_secs(10);
        let (mut said, mut byte) = (Vec::new(), [0]);
        let ended = loop {
            match host.read(&mut byte, end) {
                Ok(()) => said.push(byte[0]),
                Err(error) => break error.to_string(),
            }
        };
        let said = String::from_utf8_lossy(&said);
        assert_eq!(ended, "its process ended early", "{said}");
        assert!(said.contains("given 0 variables in /\n"), "{said}");
    }
}
