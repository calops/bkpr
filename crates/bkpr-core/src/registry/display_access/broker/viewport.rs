use super::{
    ADMISSION, Access, Admission, FENCE_BEFORE, FENCE_REQUEST, GraphicalSource, Input, LIVENESS,
    State, send_fence,
};
use crate::{authority::Authority, registry::sessions::ClientLease};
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
    authority: Mutex<Authority>,
    pub(super) changed: Notify,
    failed: CancellationToken,
    started: OnceLock<()>,
}

pub(crate) struct Viewport {
    source: Arc<GraphicalSource>,
    client: Arc<ClientLease>,
    id: Option<String>,
}

impl Viewport {
    pub(super) fn new(source: Arc<GraphicalSource>, client: Arc<ClientLease>) -> Self {
        Self {
            source,
            client,
            id: None,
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
                    self.update(decode_viewport(packet)?)?;
                }
            } => result,
        }
    }

    fn update(&mut self, size: Size) -> Result<()> {
        ensure!(self.client.role_connected(), "display attachment ended");
        let sizing = &self.source.access.sizing;
        {
            let mut authority = sizing.authority.lock().unwrap();
            if let Some(id) = &self.id {
                authority.resize_without_activity(id, size)?;
            } else {
                self.id = Some(authority.attach_owned(
                    ViewSpec {
                        size,
                        visible: true,
                        interactive: true,
                        input: false,
                        clipboard: false,
                    },
                    Some(self.client.clone()),
                )?);
            }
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
            let (size, previous) = {
                let authority = self.authority.lock().unwrap();
                let Some((_, size)) = authority.owner() else {
                    continue;
                };
                let size = viewport_pixels(size)?;
                if applied == Some(size) {
                    continue;
                }
                let previous = match access.begin_resize(size)? {
                    ResizeAdmission::Releasing => continue,
                    ResizeAdmission::Current => None,
                    ResizeAdmission::Fenced(previous) => Some(previous),
                };
                (size, previous)
            };
            let operation = async {
                if let Some(previous) = previous {
                    access.wait_for_input_barrier(previous).await?;
                }
                host.writable().await?;
                {
                    let authority = self.authority.lock().unwrap();
                    if authority
                        .owner()
                        .and_then(|(_, wanted)| viewport_pixels(wanted).ok())
                        != Some(size)
                    {
                        return Ok(false);
                    }
                    let [x1, x2] = size.0.to_be_bytes();
                    let [y1, y2] = size.1.to_be_bytes();
                    ensure!(
                        host.try_write(&[x1, x2, y1, y2])? == 4,
                        "incomplete private Xvnc resize command"
                    );
                }
                ensure!(host.read_u8().await? == 1, "private Xvnc resize rejected");
                if let Some(previous) = previous {
                    access.wait_for_resize(size, previous).await?;
                }
                Ok::<_, anyhow::Error>(true)
            };
            let outcome = timeout(ADMISSION, operation)
                .await
                .context("private Xvnc resize timed out")
                .and_then(|result| result);
            if let Some(resize) = previous {
                access.finish_resize(resize, outcome.is_ok());
            }
            if outcome? {
                applied = Some(size);
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Resize {
    generation: u64,
    revision: u64,
}

enum ResizeAdmission {
    Releasing,
    Current,
    Fenced(Resize),
}

impl Access {
    fn begin_resize(&self, size: (u16, u16)) -> Result<ResizeAdmission> {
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
        if connection.release_pending.is_some() {
            return Ok(ResizeAdmission::Releasing);
        }
        let geometry = connection.geometry;
        let generation = connection.generation;
        if (geometry.width, geometry.height) == size {
            return Ok(ResizeAdmission::Current);
        }
        let release = control.resize(geometry, |event| Ok(connection.send(event)?));
        if release.as_ref().is_err_and(super::would_block) {
            connection.defer_release(control.revision, None);
            return Ok(ResizeAdmission::Releasing);
        }
        let result = release.and_then(|()| {
            Ok(send_fence(
                &connection.io.write,
                FENCE_REQUEST | FENCE_BEFORE,
                &geometry.revision.to_be_bytes(),
            )?)
        });
        if let Err(error) = result {
            if error
                .downcast_ref::<io::Error>()
                .is_none_or(|e| e.kind() != io::ErrorKind::WouldBlock)
            {
                state.retire_input(generation);
                self.geometry_changed.notify_waiters();
            }
            return Err(error);
        }
        *input_barrier = None;
        *resizing = true;
        Ok(ResizeAdmission::Fenced(Resize {
            generation,
            revision: geometry.revision,
        }))
    }

    fn finish_resize(&self, resize: Resize, committed: bool) {
        let mut state = self.state.lock().unwrap();
        if !committed {
            state.retire_input(resize.generation);
        }
        state.resizing = false;
        self.geometry_changed.notify_waiters();
    }

    pub(super) async fn observation_geometry(&self) -> Option<DisplayGeometry> {
        loop {
            let changed = self.geometry_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let state = self.state.lock().unwrap();
                match &state.input {
                    Input::Live(connection) if !state.resizing => return Some(connection.geometry),
                    Input::Live(_) => {}
                    _ => return None,
                }
            }
            changed.await;
        }
    }

    async fn wait_for_input_barrier(&self, previous: Resize) -> io::Result<()> {
        self.wait_for_input(previous.generation, |state, _| {
            state.input_barrier == Some(previous.revision)
        })
        .await
    }

    async fn wait_for_resize(&self, size: (u16, u16), previous: Resize) -> io::Result<()> {
        self.wait_for_input(previous.generation, |_, geometry| {
            geometry.revision > previous.revision && (geometry.width, geometry.height) == size
        })
        .await
    }

    async fn wait_for_input(
        &self,
        generation: u64,
        ready: impl Fn(&State, DisplayGeometry) -> bool,
    ) -> io::Result<()> {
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
                    return Ok(());
                }
            }
            changed.await;
        }
    }
}
