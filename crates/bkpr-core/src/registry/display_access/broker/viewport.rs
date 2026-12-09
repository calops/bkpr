use super::{
    ADMISSION, Access, Admission, Connection, ConnectionIo, FENCE_BEFORE, FENCE_REQUEST,
    GraphicalSource, Input, LIVENESS, State, send_fence,
};
use crate::{
    authority::{Authority, next_activity},
    registry::sessions::ClientLease,
};
use anyhow::{Context, Result, bail, ensure};
use bkpr_protocol::{
    Size, ViewSpec,
    display::{DisplayGeometry, DisplayViewportPacket, decode_viewport, viewport_pixels},
};
use std::{
    io,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};
use tokio::{
    io::AsyncReadExt,
    net::UnixStream,
    sync::Notify,
    time::{MissedTickBehavior, interval, sleep, timeout},
};
use tokio_util::sync::CancellationToken;

// Collapse drag updates to the latest owner and size before touching RandR.
const COALESCE: Duration = Duration::from_millis(32);

#[derive(Default)]
pub(super) struct Sizing {
    pub(super) resize_gate: tokio::sync::Mutex<()>,
    authority: Mutex<Authority>,
    pub(super) changed: Notify,
    failed: CancellationToken,
    started: OnceLock<()>,
}

pub(crate) struct Viewport {
    source: Arc<GraphicalSource>,
    client: Arc<ClientLease>,
    id: Option<String>,
    activity: u64,
}

impl Viewport {
    pub(super) fn new(source: Arc<GraphicalSource>, client: Arc<ClientLease>) -> Self {
        Self {
            source,
            client,
            id: None,
            activity: next_activity(),
        }
    }

    pub(crate) async fn serve(mut self, mut stream: UnixStream) -> Result<()> {
        let source = self.source.clone();
        let access = &source.access;
        let client = self.client.clone();
        let disconnected = async {
            let mut ticker = interval(LIVENESS);
            ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                if !client.role_connected() {
                    break;
                }
            }
        };
        tokio::select! {
            biased;
            _ = access.stopped.cancelled() => Ok(()),
            _ = access.sizing.failed.cancelled() => bail!("managed viewport resize path failed"),
            _ = disconnected => Ok(()),
            result = async {
                loop {
                    let mut packet: DisplayViewportPacket = [0; 12];
                    let count = stream.read(&mut packet).await?;
                    if count == 0 {
                        return Ok(());
                    }
                    stream.read_exact(&mut packet[count..]).await?;
                    let (size, activate) = decode_viewport(packet)?;
                    self.update(size, activate)?;
                }
            } => result,
        }
    }

    fn update_lease(
        authority: &mut Authority,
        client: &Arc<ClientLease>,
        id: &mut Option<String>,
        admission: u64,
        size: Size,
        activate: bool,
    ) -> Result<()> {
        if let Some(id) = id {
            authority.resize_without_activity(id, size)?;
            if activate {
                authority.activate_view(id, next_activity());
            }
        } else {
            *id = Some(authority.attach_at(
                ViewSpec {
                    size,
                    visible: true,
                    interactive: true,
                    input: false,
                    clipboard: false,
                    kitty_graphics: false,
                },
                Some(client.clone()),
                admission,
            )?);
        }
        Ok(())
    }

    fn update(&mut self, size: Size, activate: bool) -> Result<()> {
        ensure!(self.client.role_connected(), "display attachment ended");
        let sizing = &self.source.access.sizing;
        {
            let mut authority = sizing.authority.lock().unwrap();
            Self::update_lease(
                &mut authority,
                &self.client,
                &mut self.id,
                self.activity,
                size,
                activate,
            )?;
        }
        sizing.started.get_or_init(|| {
            let source = self.source.clone();
            tokio::spawn(async move {
                let access = &source.access;
                tokio::select! {
                    biased;
                    _ = access.stopped.cancelled() => {},
                    result = access.sizing.run(&source) => {
                        access.sizing.failed.cancel();
                        if let Err(error) = result {
                            eprintln!("bkprd: managed viewport sizing stopped: {error:#}");
                        }
                    },
                }
            });
        });
        sizing.changed.notify_one();
        Ok(())
    }
}

impl Drop for Viewport {
    fn drop(&mut self) {
        if let Some(id) = &self.id {
            let sizing = &self.source.access.sizing;
            let _ = sizing.authority.lock().unwrap().detach(id);
            sizing.changed.notify_one();
        }
    }
}

impl Sizing {
    pub(super) fn activate(&self, client: &Arc<ClientLease>, activity: u64) {
        if self
            .authority
            .lock()
            .unwrap()
            .activate_client(client, activity)
        {
            self.changed.notify_one();
        }
    }

    async fn run(&self, source: &GraphicalSource) -> Result<()> {
        let access = &source.access;
        let mut host = source.open_viewport_host()?;
        access
            .ensure_input(Admission::Viewport, source.connect_display())
            .await?;
        let mut applied = None;
        loop {
            self.changed.notified().await;
            sleep(COALESCE).await;
            let _admission = self.resize_gate.lock().await;
            if let Some(next) = self.apply(access, &mut host, applied).await? {
                applied = Some(next);
            }
        }
    }

    fn wanted(authority: &Authority) -> Option<(u16, u16)> {
        authority
            .owner()
            .and_then(|(_, wanted)| viewport_pixels(wanted).ok())
    }

    async fn apply(
        &self,
        access: &Access,
        host: &mut UnixStream,
        applied: Option<Resize>,
    ) -> Result<Option<Resize>> {
        let (size, before, mut fence) = {
            let authority = self.authority.lock().unwrap();
            let Some(size) = Self::wanted(&authority) else {
                return Ok(None);
            };
            match access.begin_resize(size, applied)? {
                ResizeAdmission::Skip => return Ok(None),
                ResizeAdmission::Fit(before) => (size, before, None),
                ResizeAdmission::Fenced(fence) => (size, fence.before, Some(fence)),
            }
        };
        let operation = async {
            if let Some(fence) = &fence {
                if !self.write_resize_fence(fence, size).await? {
                    return Ok(None);
                }
                access.wait_for_input_barrier(before).await?;
            }
            host.writable().await?;
            {
                let authority = self.authority.lock().unwrap();
                if Self::wanted(&authority) != Some(size) {
                    return Ok(None);
                }
                let [x1, x2] = size.0.to_be_bytes();
                let [y1, y2] = size.1.to_be_bytes();
                if !access.with_current(before, || match host.try_write(&[x1, x2, y1, y2])? {
                    4 => Ok(()),
                    _ => Err(io::Error::other("incomplete private Xvnc resize command")),
                })? {
                    self.changed.notify_one();
                    return Ok(None);
                }
            }
            ensure!(host.read_u8().await? == 1, "private Xvnc resize rejected");
            let applied = if fence.is_some() {
                access.wait_for_resize(size, before).await?
            } else {
                before
            };
            Ok(Some(applied))
        };
        let outcome = timeout(ADMISSION, operation)
            .await
            .context("private Xvnc resize timed out")
            .and_then(|result| result);
        if let Some(fence) = &mut fence {
            fence.keep_input = outcome.is_ok();
        }
        outcome
    }

    async fn write_resize_fence(
        &self,
        fence: &ResizeFence<'_>,
        size: (u16, u16),
    ) -> io::Result<bool> {
        loop {
            let wanted_changed = self.changed.notified();
            let geometry_changed = fence.access.geometry_changed.notified();
            tokio::pin!(geometry_changed);
            geometry_changed.as_mut().enable();
            let write = {
                let authority = self.authority.lock().unwrap();
                let wanted = Self::wanted(&authority);
                if wanted != Some(size) {
                    if wanted.is_some() {
                        self.changed.notify_one();
                    }
                    return Ok(false);
                }
                fence.access.with_current(fence.before, || {
                    send_fence(
                        &fence.io.write,
                        FENCE_REQUEST | FENCE_BEFORE,
                        &fence.before.geometry.revision.to_be_bytes(),
                    )
                })
            };
            match write {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    tokio::select! {
                        result = fence.io.write.writable() => result?,
                        _ = wanted_changed => {},
                        _ = &mut geometry_changed => {},
                    }
                }
                Ok(false) => {
                    self.changed.notify_one();
                    return Ok(false);
                }
                result => return result,
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Resize {
    generation: u64,
    geometry: DisplayGeometry,
}

impl From<&Connection> for Resize {
    fn from(connection: &Connection) -> Self {
        Self {
            generation: connection.generation,
            geometry: connection.geometry,
        }
    }
}

struct ResizeFence<'a> {
    access: &'a Access,
    before: Resize,
    io: Arc<ConnectionIo>,
    keep_input: bool,
}

impl Drop for ResizeFence<'_> {
    fn drop(&mut self) {
        let mut state = self.access.state.lock().unwrap();
        if !self.keep_input {
            state.retire_input(self.before.generation);
        }
        state.resizing = false;
        self.access.geometry_changed.notify_waiters();
    }
}

enum ResizeAdmission<'a> {
    Skip,
    Fit(Resize),
    Fenced(ResizeFence<'a>),
}

impl Access {
    fn begin_resize(
        &self,
        size: (u16, u16),
        applied: Option<Resize>,
    ) -> Result<ResizeAdmission<'_>> {
        let mut state = self.state.lock().unwrap();
        let State {
            control,
            input,
            resizing,
            input_barrier,
            ..
        } = &mut *state;
        let Input::Live(connection) = input else {
            bail!("managed display geometry observation ended");
        };
        let before = Resize::from(&*connection);
        if connection.release_pending.is_some() {
            return Ok(ResizeAdmission::Skip);
        }
        if (before.geometry.width, before.geometry.height) == size {
            return Ok(if applied == Some(before) {
                ResizeAdmission::Skip
            } else {
                ResizeAdmission::Fit(before)
            });
        }
        let release = control.resize(before.geometry, |event| Ok(connection.send(event)?));
        if release.as_ref().is_err_and(super::would_block) {
            connection.defer_release(control.revision, None);
            return Ok(ResizeAdmission::Skip);
        }
        if let Err(error) = release {
            state.retire_input(before.generation);
            self.geometry_changed.notify_waiters();
            return Err(error);
        }
        *input_barrier = None;
        *resizing = true;
        Ok(ResizeAdmission::Fenced(ResizeFence {
            access: self,
            before,
            io: Arc::clone(&connection.io),
            keep_input: false,
        }))
    }

    fn with_current(
        &self,
        expected: Resize,
        write: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<bool> {
        let state = self.state.lock().unwrap();
        let Input::Live(connection) = &state.input else {
            return Err(io::ErrorKind::BrokenPipe.into());
        };
        if connection.generation != expected.generation {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if connection.geometry != expected.geometry {
            return Ok(false);
        }
        write()?;
        Ok(true)
    }

    pub(super) fn observation_geometry(&self) -> Option<DisplayGeometry> {
        let state = self.state.lock().unwrap();
        match &state.input {
            Input::Live(connection) if !state.resizing => Some(connection.geometry),
            _ => None,
        }
    }

    async fn wait_for_input_barrier(&self, previous: Resize) -> io::Result<()> {
        self.wait_for_input(previous.generation, |state, _| {
            state.input_barrier == Some(previous.geometry.revision)
        })
        .await
        .map(|_| ())
    }

    async fn wait_for_resize(&self, size: (u16, u16), previous: Resize) -> io::Result<Resize> {
        self.wait_for_input(previous.generation, |_, geometry| {
            geometry.revision > previous.geometry.revision
                && (geometry.width, geometry.height) == size
        })
        .await
    }

    async fn wait_for_input(
        &self,
        generation: u64,
        ready: impl Fn(&State, DisplayGeometry) -> bool,
    ) -> io::Result<Resize> {
        loop {
            let changed = self.geometry_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let state = self.state.lock().unwrap();
                let Input::Live(connection) = &state.input else {
                    return Err(io::ErrorKind::BrokenPipe.into());
                };
                if connection.generation != generation {
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
                if ready(&state, connection.geometry) {
                    return Ok(Resize::from(connection));
                }
            }
            changed.await;
        }
    }
}

#[cfg(test)]
mod tests;
