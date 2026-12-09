use super::{
    Control, Holder, Principal,
    caller::Caller,
    observe::Observation,
    observe_source::{
        self, FENCE_AFTER, FENCE_BEFORE, FENCE_BYTES, FENCE_MESSAGE, FENCE_REQUEST, Greeting,
        RESIZE_WITH_FENCE, Update,
    },
};

mod viewport;
use crate::{
    authority::next_activity,
    control_lease::ControlLease,
    registry::{Registry, graphical::GraphicalSource},
};
use anyhow::{Context, Result, bail, ensure};
use bkpr_protocol::{
    GraphicalSourceIdentity,
    display::{
        DisplayAction, DisplayAgent, DisplayGeometry, DisplayInput, DisplayRequest, DisplayResponse,
    },
};
use std::{
    io,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncWriteExt, sink},
    net::{UnixStream, unix::OwnedWriteHalf},
    sync::{Notify, oneshot},
    time::{MissedTickBehavior, interval, timeout},
};
use tokio_util::sync::CancellationToken;
pub(crate) use viewport::Viewport;

const ADMISSION: Duration = Duration::from_secs(3);
const LIVENESS: Duration = Duration::from_millis(150);
// Request one pixel to keep DesktopSize notifications flowing without decoding a framebuffer.
const PIXEL: [u8; 10] = [3, 1, 0, 0, 0, 0, 0, 1, 0, 1];

pub(in crate::registry) struct Access {
    stopped: CancellationToken,
    starting: tokio::sync::Mutex<()>,
    state: Mutex<State>,
    sizing: viewport::Sizing,
    geometry_changed: tokio::sync::Notify,
}

struct State {
    control: Control,
    input: Input,
    geometry_revision: u64,
    resizing: bool,
    input_barrier: Option<u64>,
}

enum Input {
    Unopened,
    Live(Connection),
    Closed,
    Uncertain,
}

#[derive(Clone, Copy)]
enum Admission {
    Passive,
    Observation,
    Viewport,
    Focus,
    AtRevision(u64),
}

struct Connection {
    io: Arc<ConnectionIo>,
    generation: u64,
    geometry: DisplayGeometry,
    possible_input: bool,
    release_pending: Option<HeldRelease>,
    poll_after_release: bool,
}

struct ConnectionIo {
    write: OwnedWriteHalf,
    cleanup: Notify,
}

struct HeldRelease {
    revision: u64,
    receipt: Option<oneshot::Sender<()>>,
}

impl Connection {
    fn send(&mut self, event: DisplayInput) -> io::Result<()> {
        self.send_group(&[event])
    }

    fn send_group(&mut self, events: &[DisplayInput]) -> io::Result<()> {
        let result = send_events(&self.io.write, events);
        self.possible_input |= match &result {
            Ok(()) => true,
            Err(error) => error.kind() == io::ErrorKind::WriteZero,
        };
        result
    }

    fn require_released(&self) -> Result<()> {
        ensure!(
            self.release_pending.is_none(),
            "display release is still pending"
        );
        Ok(())
    }

    fn defer_release(&mut self, revision: u64, receipt: Option<oneshot::Sender<()>>) {
        self.release_pending = Some(HeldRelease { revision, receipt });
        self.io.cleanup.notify_one();
    }
}

impl State {
    fn retire_input(&mut self, generation: u64) {
        if let Input::Live(connection) = &self.input
            && connection.generation == generation
        {
            self.input = if connection.possible_input {
                Input::Uncertain
            } else {
                Input::Closed
            };
            self.control.retire_input();
            self.input_barrier = None;
        }
    }

    fn release(
        &mut self,
        principal: Principal<'_>,
        revision: u64,
    ) -> Result<Option<oneshot::Receiver<()>>> {
        let Input::Live(connection) = &mut self.input else {
            bail!("managed display input path is not available");
        };
        connection.require_released()?;
        let generation = connection.generation;
        let mut write_error = None;
        let result = self
            .control
            .release(principal, revision, connection.geometry, |event| {
                connection.send(event).map_err(|error| {
                    write_error = Some(error.kind());
                    error.into()
                })
            });
        match write_error {
            Some(io::ErrorKind::WouldBlock) => {
                let (receipt, result) = oneshot::channel();
                connection.defer_release(revision, Some(receipt));
                return Ok(Some(result));
            }
            Some(_) => self.retire_input(generation),
            None => {}
        }
        result?;
        Ok(None)
    }

    fn resume_release(&mut self, generation: u64) -> Result<bool> {
        let Input::Live(connection) = &mut self.input else {
            return Ok(true);
        };
        if connection.generation != generation {
            return Ok(true);
        }
        let Some(pending) = connection.release_pending.as_ref() else {
            return Ok(true);
        };
        ensure!(
            self.control.revision == pending.revision,
            "display release fence changed"
        );
        let result = self
            .control
            .resize(connection.geometry, |event| Ok(connection.send(event)?));
        if let Err(error) = result {
            return if would_block(&error) {
                Ok(false)
            } else {
                Err(error)
            };
        }
        if let Some(receipt) = connection.release_pending.as_mut().unwrap().receipt.take() {
            let _ = receipt.send(());
        }
        if connection.poll_after_release {
            match write_packet(&connection.io.write, &PIXEL) {
                Ok(()) => connection.poll_after_release = false,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(error) => return Err(error.into()),
            }
        }
        connection.release_pending = None;
        Ok(true)
    }
}

pub(crate) struct Resolved {
    source: Arc<GraphicalSource>,
    source_id: String,
    caller: Caller,
    action: DisplayAction,
    recipient: Option<Holder>,
}

pub(crate) struct Viewer {
    source: Arc<GraphicalSource>,
    geometry: Option<DisplayGeometry>,
    caller: Caller,
    observation: Observation<UnixStream>,
}

impl Registry {
    pub(crate) fn resolve_display(
        &self,
        caller: Caller,
        request: DisplayRequest,
    ) -> Result<Resolved> {
        let identity = GraphicalSourceIdentity {
            id: request.target.source_id,
            generation: request.target.source_generation,
        };
        let pane_id = request.target.pane_id;
        let workspace = {
            let state = self.inner.state.lock().unwrap();
            let pane = state
                .record
                .registry
                .graphical_panes
                .iter()
                .find(|pane| pane.id == pane_id && pane.source == identity)
                .context("graphical source registration is not current")?;
            caller.check_workspace(&pane.workspace_id)?;
            match &request.action {
                DisplayAction::Grant { .. } => Some(pane.workspace_id.clone()),
                _ => None,
            }
        };
        let source = self.resolve_graphical_source(
            &request.target.session_instance_id,
            &pane_id,
            &identity,
        )?;
        let recipient = match &request.action {
            DisplayAction::Grant { agent, .. } => Some(self.display_grant_recipient(
                workspace.as_deref().expect("grant workspace"),
                agent.clone(),
            )?),
            _ => None,
        };
        Ok(Resolved {
            source,
            source_id: identity.id,
            caller,
            action: request.action,
            recipient,
        })
    }
}

impl Resolved {
    pub(crate) fn is_open(&self) -> bool {
        matches!(self.action, DisplayAction::Open {})
    }

    pub(crate) fn source_id(&self) -> &str {
        &self.source_id
    }

    pub(crate) fn is_viewport(&self) -> bool {
        matches!(self.action, DisplayAction::Viewport {})
    }

    pub(crate) fn viewport(self) -> Result<Viewport> {
        ensure!(
            self.source.supports_control(),
            "external display cannot be resized"
        );
        self.caller.principal()?;
        let Caller::Attachment(client) = self.caller else {
            bail!("display sizing requires a user attachment");
        };
        Ok(Viewport::new(self.source, client))
    }

    pub(crate) async fn open(self) -> Result<Viewer> {
        let access = &self.source.access;
        let managed = self.source.supports_control();
        if managed {
            // Observation needs a geometry fence before its baseline, not a lease.
            // A broken managed input channel must not prevent read-only viewing.
            let _ = access
                .ensure_input(Admission::Observation, self.source.connect_display())
                .await;
        }
        let (geometry, observation) = tokio::select! {
            biased;
            _ = access.stopped.cancelled() => bail!("display source retired"),
            result = timeout(ADMISSION, async {
                let socket = self.source.connect_display().await?;
                // Xvnc can close a newly initialized client on RandR until it
                // has processed DesktopSize support. Exclude resize only from
                // this local handshake, never from the downstream viewer setup.
                let _resize = if managed {
                    Some(access.sizing.resize_gate.lock().await)
                } else {
                    None
                };
                let geometry = access.observation_geometry();
                Ok::<_, anyhow::Error>((geometry, Observation::admit(socket, managed).await?))
            }) => result.context("display observation admission timed out")??,
        };
        self.caller.principal()?;
        Ok(Viewer {
            source: self.source,
            geometry,
            caller: self.caller,
            observation,
        })
    }

    pub(crate) async fn request(self) -> Result<DisplayResponse> {
        let access = &self.source.access;
        let inspect = matches!(self.action, DisplayAction::Inspect {});
        let activity = matches!(
            &self.action,
            DisplayAction::Focus { .. } | DisplayAction::ModifiedFocus { .. }
        )
        .then(next_activity);
        if !self.source.supports_control() {
            ensure!(inspect, "external display supports observation only");
            self.caller.principal()?;
            ensure!(!access.stopped.is_cancelled(), "display source retired");
            return Ok(DisplayResponse::Control {
                control: access.state.lock().unwrap().control.snapshot(),
            });
        }
        if inspect && matches!(&self.caller, Caller::Agent { .. }) {
            // Capture publication shares the exact source and caller admission,
            // but must not depend on the input channel opening or accepting writes.
            let state = access.state.lock().unwrap();
            self.caller.principal()?;
            ensure!(!access.stopped.is_cancelled(), "display source retired");
            let mut control = state.control.snapshot();
            if let Some(holder) = &state.control.holder
                && holder.principal().ensure_live().is_err()
            {
                control.holder = None;
            }
            if let Input::Live(connection) = &state.input
                && connection.release_pending.is_none()
                && !state.resizing
            {
                control.geometry = Some(connection.geometry);
            }
            return Ok(DisplayResponse::Control { control });
        }
        let admission = match &self.action {
            DisplayAction::Inspect {} => Some(Admission::Passive),
            DisplayAction::Grant {
                expected_revision, ..
            }
            | DisplayAction::Takeover { expected_revision } => {
                Some(Admission::AtRevision(*expected_revision))
            }
            DisplayAction::Focus { .. } | DisplayAction::ModifiedFocus { .. }
                if matches!(&self.caller, Caller::Attachment(_)) =>
            {
                Some(Admission::Focus)
            }
            _ => None,
        };
        if let Some(admission) = admission {
            access
                .ensure_input(admission, self.source.connect_display())
                .await?;
        }
        if let DisplayAction::Release { control_revision } = self.action {
            let pending = {
                let mut state = access.state.lock().unwrap();
                ensure!(!access.stopped.is_cancelled(), "display source retired");
                state.release(self.caller.principal()?, control_revision)?
            };
            if let Some(receipt) = pending {
                receipt.await.map_err(|_| uncertain_previous_input())?;
            }
            return Ok(DisplayResponse::Applied {});
        }
        let mut state = access.state.lock().unwrap();
        ensure!(!access.stopped.is_cancelled(), "display source retired");
        let principal = self.caller.principal()?;
        let State {
            control,
            input,
            resizing,
            ..
        } = &mut *state;
        let connection = match input {
            Input::Live(connection) => connection,
            Input::Closed if inspect => {
                return Ok(DisplayResponse::Control {
                    control: control.snapshot(),
                });
            }
            Input::Uncertain => return Err(uncertain_previous_input()),
            _ => bail!("managed display input path is not available; take control to reconnect"),
        };
        if inspect && connection.release_pending.is_some() {
            let mut control = control.snapshot();
            control.geometry = (!*resizing).then_some(connection.geometry);
            return Ok(DisplayResponse::Control { control });
        }
        connection.require_released()?;
        let geometry = connection.geometry;
        let generation = connection.generation;
        let resizing = *resizing;
        let mut send_failed = false;
        let mut send = |events: &[DisplayInput]| {
            connection.send_group(events).map_err(|error| {
                if error.kind() == io::ErrorKind::WouldBlock {
                    anyhow::Error::new(error)
                        .context("display input busy; the blocked event was not sent")
                } else {
                    send_failed = true;
                    error.into()
                }
            })
        };
        let result = (|| {
            control.revoke_retired(geometry, |event| send(&[event]))?;
            let mut snapshot = match self.action {
                DisplayAction::Inspect {} => control.snapshot(),
                DisplayAction::Grant {
                    expected_revision, ..
                } => control.replace(expected_revision, self.recipient, geometry, |event| {
                    send(&[event])
                })?,
                DisplayAction::Revoke { expected_revision } => {
                    control.replace(expected_revision, None, geometry, |event| send(&[event]))?
                }
                DisplayAction::Takeover { expected_revision } => {
                    let Caller::Attachment(client) = &self.caller else {
                        bail!("display takeover requires a user attachment")
                    };
                    control.replace(
                        expected_revision,
                        Some(Holder::Attachment(client.clone())),
                        geometry,
                        |event| send(&[event]),
                    )?
                }
                focus @ (DisplayAction::Focus { .. } | DisplayAction::ModifiedFocus { .. }) => {
                    let Caller::Attachment(client) = &self.caller else {
                        bail!("display focus requires a user attachment")
                    };
                    let (observed, first) = match focus {
                        DisplayAction::Focus { geometry, input } => {
                            (geometry, input.map(|event| (Default::default(), event)))
                        }
                        DisplayAction::ModifiedFocus {
                            geometry,
                            modifiers,
                            input,
                        } => (Some(geometry), Some((modifiers, input))),
                        _ => unreachable!("focus action matched above"),
                    };
                    ensure!(observed.is_none() || !resizing, "stale display geometry");
                    control.focus(
                        client,
                        activity.expect("focus activity"),
                        observed,
                        geometry,
                        first,
                        &mut send,
                    )?
                }
                DisplayAction::Input {
                    control_revision,
                    geometry: observed,
                    input,
                } => {
                    ensure!(!resizing, "stale display geometry");
                    control.input(
                        principal,
                        control_revision,
                        observed,
                        geometry,
                        input,
                        |event| send(&[event]),
                    )?;
                    return Ok(DisplayResponse::Applied {});
                }
                DisplayAction::Release { .. } => unreachable!("release has its own cleanup path"),
                DisplayAction::Open {} => bail!("observation requires a stream"),
                DisplayAction::Viewport {} => bail!("sizing requires a viewport stream"),
            };
            snapshot.geometry = (!resizing).then_some(geometry);
            Ok(DisplayResponse::Control { control: snapshot })
        })();
        if send_failed {
            state.retire_input(generation);
            access.geometry_changed.notify_waiters();
        }
        drop(state);
        if result.is_ok()
            && let (Some(activity), Caller::Attachment(client)) = (activity, &self.caller)
        {
            access.sizing.activate(client, activity);
        }
        result
    }
}

impl Viewer {
    pub(crate) fn geometry(&self) -> Option<DisplayGeometry> {
        self.geometry
    }

    pub(crate) async fn serve(self, client: UnixStream) -> io::Result<()> {
        let live = async {
            let mut ticker = interval(LIVENESS);
            ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                if self.caller.principal().is_err() {
                    break;
                }
            }
        };
        tokio::select! {
            biased;
            _ = self.source.access.stopped.cancelled() => Ok(()),
            _ = live => Ok(()),
            result = self.observation.serve(client, ADMISSION) => result,
        }
    }
}

impl Access {
    pub(in crate::registry) fn new(creator: Option<(DisplayAgent, ControlLease)>) -> Self {
        Self {
            stopped: CancellationToken::new(),
            starting: tokio::sync::Mutex::new(()),
            state: Mutex::new(State {
                control: Control::new(creator),
                input: Input::Unopened,
                geometry_revision: 0,
                resizing: false,
                input_barrier: None,
            }),
            sizing: viewport::Sizing::default(),
            geometry_changed: tokio::sync::Notify::new(),
        }
    }

    pub(in crate::registry) fn stop(&self) {
        self.stopped.cancel();
        self.state.lock().unwrap().input = Input::Closed;
        self.geometry_changed.notify_waiters();
    }

    async fn ensure_input(
        self: &Arc<Self>,
        activation: Admission,
        connect: impl Future<Output = Result<UnixStream>>,
    ) -> Result<()> {
        if !self.needs_input(activation)? {
            return Ok(());
        }
        let _starting = match self.starting.try_lock() {
            Ok(starting) => starting,
            Err(_) if matches!(activation, Admission::Observation) => {
                // Join only the already admitted startup. A failed
                // initializer doesn't authorize a passive repair.
                let _finished = timeout(ADMISSION, self.starting.lock())
                    .await
                    .context("display input startup did not settle")?;
                return Ok(());
            }
            Err(_) if matches!(activation, Admission::Viewport) => self.starting.lock().await,
            Err(error) => return Err(error).context("display input is starting"),
        };
        if !self.needs_input(activation)? {
            return Ok(());
        }
        let (socket, greeting) = tokio::select! {
            biased;
            _ = self.stopped.cancelled() => bail!("display source retired"),
            result = timeout(ADMISSION, async {
                let mut socket = connect.await?;
                socket.write_all(&[1]).await?;
                let greeting = Greeting::read(&mut socket).await?;
                socket.write_all(&[0, 0, 0, 0, 32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0]).await?;
                socket.write_all(&RESIZE_WITH_FENCE).await?;
                let mut first = PIXEL;
                first[1] = 0;
                socket.write_all(&first).await?;
                Ok::<_, anyhow::Error>((socket, greeting))
            }) => result.context("managed display input admission timed out")??,
        };
        let (width, height) = greeting.dimensions();
        let (read, write) = socket.into_split();
        let io = Arc::new(ConnectionIo {
            write,
            cleanup: Notify::new(),
        });
        let generation = {
            let mut state = self.state.lock().unwrap();
            ensure!(!self.stopped.is_cancelled(), "display source retired");
            let revision = state
                .geometry_revision
                .checked_add(1)
                .context("display geometry revision exhausted")?;
            state.geometry_revision = revision;
            state.input = Input::Live(Connection {
                io: Arc::clone(&io),
                generation: revision,
                geometry: DisplayGeometry {
                    revision,
                    width,
                    height,
                },
                possible_input: false,
                release_pending: None,
                poll_after_release: false,
            });
            revision
        };
        let access = self.clone();
        tokio::spawn(async move {
            let mut ticker = interval(LIVENESS);
            ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
            let watch = async {
                loop {
                    ticker.tick().await;
                    if access.revoke_retired(generation).is_err() {
                        break;
                    }
                }
            };
            tokio::select! {
                _ = access.stopped.cancelled() => {},
                _ = watch => {},
                _ = access.release_when_writable(generation, &io) => {},
                _ = observe_source::serve(read, sink(), (width, height), true, || false, |event| access.update(generation, event)) => {},
            }
            access.state.lock().unwrap().retire_input(generation);
            access.geometry_changed.notify_waiters();
        });
        Ok(())
    }

    fn needs_input(&self, activation: Admission) -> Result<bool> {
        ensure!(!self.stopped.is_cancelled(), "display source retired");
        let state = self.state.lock().unwrap();
        match state.input {
            Input::Live(_) => Ok(false),
            Input::Unopened => Ok(true),
            Input::Uncertain => Err(uncertain_previous_input()),
            Input::Closed => match activation {
                Admission::Passive | Admission::Observation | Admission::Viewport => Ok(false),
                Admission::Focus => Ok(true),
                Admission::AtRevision(expected) => {
                    ensure!(
                        expected == state.control.revision,
                        "stale display control revision"
                    );
                    Ok(true)
                }
            },
        }
    }

    async fn release_when_writable(&self, generation: u64, io: &ConnectionIo) -> Result<()> {
        loop {
            io.cleanup.notified().await;
            timeout(ADMISSION, async {
                loop {
                    io.write.writable().await?;
                    let mut state = self.state.lock().unwrap();
                    if self.stopped.is_cancelled() || state.resume_release(generation)? {
                        self.sizing.changed.notify_one();
                        return Ok::<(), anyhow::Error>(());
                    }
                }
            })
            .await??;
        }
    }

    fn revoke_retired(&self, generation: u64) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        let State { control, input, .. } = &mut *state;
        let Input::Live(connection) = input else {
            bail!("display input ended");
        };
        ensure!(
            connection.generation == generation,
            "display input was replaced"
        );
        if connection.release_pending.is_some() {
            return Ok(());
        }
        let result =
            control.revoke_retired(connection.geometry, |event| Ok(connection.send(event)?));
        if result.as_ref().is_err_and(would_block) {
            connection.defer_release(control.revision, None);
            return Ok(());
        }
        result
    }

    fn update(&self, generation: u64, event: Update<'_>) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        let State {
            control,
            input,
            geometry_revision,
            input_barrier,
            ..
        } = &mut *state;
        let Input::Live(connection) = input else {
            return Err(io::ErrorKind::BrokenPipe.into());
        };
        if connection.generation != generation {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        match event {
            Update::Resize(width, height) => {
                let revision = geometry_revision
                    .checked_add(1)
                    .ok_or_else(|| observe_source_error("display geometry revision exhausted"))?;
                let next = DisplayGeometry {
                    revision,
                    width,
                    height,
                };
                next.validate().map_err(io::Error::other)?;
                if connection.release_pending.is_none() {
                    let result = control.resize(next, |event| Ok(connection.send(event)?));
                    if result.as_ref().is_err_and(would_block) {
                        connection.defer_release(control.revision, None);
                    } else {
                        result.map_err(io::Error::other)?;
                    }
                }
                *geometry_revision = revision;
                connection.geometry = next;
                self.geometry_changed.notify_waiters();
                Ok(())
            }
            Update::Complete if connection.release_pending.is_some() => {
                connection.poll_after_release = true;
                Ok(())
            }
            Update::Complete => write_packet(&connection.io.write, &PIXEL),
            Update::Fence(flags, data) if flags & FENCE_REQUEST != 0 => send_fence(
                &connection.io.write,
                flags & (FENCE_BEFORE | FENCE_AFTER),
                data,
            ),
            Update::Fence(FENCE_BEFORE, data) if data.len() == 8 => {
                *input_barrier = Some(u64::from_be_bytes(data.try_into().expect("resize barrier")));
                self.geometry_changed.notify_waiters();
                Ok(())
            }
            Update::Fence(_, _) => Ok(()),
        }
    }
}

fn would_block(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<io::Error>()
        .is_some_and(|error| error.kind() == io::ErrorKind::WouldBlock)
}

fn uncertain_previous_input() -> anyhow::Error {
    anyhow::anyhow!(
        "previous display input is uncertain; recreate the managed display to regain control"
    )
}

fn send_events(write: &OwnedWriteHalf, events: &[DisplayInput]) -> io::Result<()> {
    send_inputs(events, |packet| write.try_write(packet))
}

fn send_inputs(
    events: &[DisplayInput],
    write: impl FnOnce(&[u8]) -> io::Result<usize>,
) -> io::Result<()> {
    let mut packet = [0; super::DisplayModifiers::KEYSYMS.len() * 8 + 12];
    let mut len = 0;
    for &event in events {
        match event {
            DisplayInput::Key { keysym, down } => {
                packet[len..len + 4].copy_from_slice(&[4, u8::from(down), 0, 0]);
                packet[len + 4..len + 8].copy_from_slice(&keysym.to_be_bytes());
                len += 8;
            }
            DisplayInput::Pointer { x, y, buttons } => {
                let [x1, x2] = x.to_be_bytes();
                let [y1, y2] = y.to_be_bytes();
                packet[len..len + 6].copy_from_slice(&[5, buttons, x1, x2, y1, y2]);
                len += 6;
            }
            DisplayInput::Wheel {
                x,
                y,
                direction,
                buttons,
            } => {
                let [xh, xl] = x.to_be_bytes();
                let [yh, yl] = y.to_be_bytes();
                packet[len..len + 12].copy_from_slice(&[
                    5,
                    buttons | direction.button_mask(),
                    xh,
                    xl,
                    yh,
                    yl,
                    5,
                    buttons,
                    xh,
                    xl,
                    yh,
                    yl,
                ]);
                len += 12;
            }
        }
    }
    write_complete(write, &packet[..len])
}

fn send_fence(write: &OwnedWriteHalf, flags: u32, payload: &[u8]) -> io::Result<()> {
    let mut packet = [0; 9 + FENCE_BYTES];
    packet[0] = FENCE_MESSAGE;
    packet[4..8].copy_from_slice(&flags.to_be_bytes());
    packet[8] = payload.len() as u8;
    packet[9..9 + payload.len()].copy_from_slice(payload);
    write_packet(write, &packet[..9 + payload.len()])
}

fn write_packet(write: &OwnedWriteHalf, packet: &[u8]) -> io::Result<()> {
    write_complete(|packet| write.try_write(packet), packet)
}

fn write_complete(write: impl FnOnce(&[u8]) -> io::Result<usize>, packet: &[u8]) -> io::Result<()> {
    let written = write(packet)?;
    if written == 0 {
        return Err(io::Error::from(io::ErrorKind::WouldBlock));
    }
    if written != packet.len() {
        return Err(io::Error::new(
            io::ErrorKind::WriteZero,
            "partial display write; outcome unknown",
        ));
    }
    Ok(())
}

fn observe_source_error(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests;
