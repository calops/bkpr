use super::{
    Control, Holder,
    caller::Caller,
    observe::Observation,
    observe_source::{self, Greeting, Update},
};
use crate::{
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
    time::{MissedTickBehavior, interval, timeout},
};
use tokio_util::sync::CancellationToken;

const ADMISSION: Duration = Duration::from_secs(3);
const LIVENESS: Duration = Duration::from_millis(150);
// Request one pixel to keep DesktopSize notifications flowing without decoding a framebuffer.
const PIXEL: [u8; 10] = [3, 1, 0, 0, 0, 0, 0, 1, 0, 1];

pub(in crate::registry) struct Access {
    stopped: CancellationToken,
    starting: tokio::sync::Mutex<()>,
    state: Mutex<State>,
}

struct State {
    control: Control,
    input: Input,
}

enum Input {
    Unopened,
    Live {
        write: OwnedWriteHalf,
        geometry: DisplayGeometry,
    },
    Failed,
}

pub(crate) struct Resolved {
    source: Arc<GraphicalSource>,
    caller: Caller,
    action: DisplayAction,
    recipient: Option<Holder>,
}

pub(crate) struct Viewer {
    source: Arc<GraphicalSource>,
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

    pub(crate) async fn open(self) -> Result<Viewer> {
        let access = &self.source.access;
        let observation = tokio::select! {
            biased;
            _ = access.stopped.cancelled() => bail!("display source retired"),
            result = timeout(ADMISSION, async {
                let socket = self.source.connect_display().await?;
                Ok::<_, anyhow::Error>(Observation::admit(socket).await?)
            }) => result.context("display observation admission timed out")??,
        };
        self.caller.principal()?;
        Ok(Viewer {
            source: self.source,
            caller: self.caller,
            observation,
        })
    }

    pub(crate) async fn request(self) -> Result<DisplayResponse> {
        let access = &self.source.access;
        let inspect = matches!(self.action, DisplayAction::Inspect {});
        if !self.source.supports_control() {
            ensure!(inspect, "external display supports observation only");
            self.caller.principal()?;
            ensure!(!access.stopped.is_cancelled(), "display source retired");
            return Ok(DisplayResponse::Control {
                control: access.state.lock().unwrap().control.snapshot(),
            });
        }
        if inspect
            || matches!(
                self.action,
                DisplayAction::Grant { .. } | DisplayAction::Takeover { .. }
            )
        {
            access.ensure_input(&self.source).await?;
        }
        let mut state = access.state.lock().unwrap();
        ensure!(!access.stopped.is_cancelled(), "display source retired");
        let principal = self.caller.principal()?;
        let State { control, input } = &mut *state;
        let Input::Live { write, geometry } = input else {
            bail!("managed display input path is not available");
        };
        let mut send_failed = false;
        let mut send = |event| {
            send_event(write, event)
                .inspect_err(|_| send_failed = true)
                .map_err(Into::into)
        };
        let result = (|| {
            control.revoke_retired(*geometry, &mut send)?;
            let mut snapshot = match self.action {
                DisplayAction::Inspect {} => control.snapshot(),
                DisplayAction::Grant {
                    expected_revision, ..
                } => control.replace(expected_revision, self.recipient, *geometry, &mut send)?,
                DisplayAction::Revoke { expected_revision } => {
                    control.replace(expected_revision, None, *geometry, &mut send)?
                }
                DisplayAction::Takeover { expected_revision } => {
                    let Caller::Attachment(client) = &self.caller else {
                        bail!("display takeover requires a user attachment")
                    };
                    control.replace(
                        expected_revision,
                        Some(Holder::Attachment(client.clone())),
                        *geometry,
                        &mut send,
                    )?
                }
                DisplayAction::Input {
                    control_revision,
                    geometry: observed,
                    input,
                } => {
                    control.input(
                        principal,
                        control_revision,
                        observed,
                        *geometry,
                        input,
                        &mut send,
                    )?;
                    return Ok(DisplayResponse::Applied {});
                }
                DisplayAction::Release { control_revision } => {
                    control.release(principal, control_revision, *geometry, &mut send)?;
                    return Ok(DisplayResponse::Applied {});
                }
                DisplayAction::Open {} => bail!("observation requires a stream"),
            };
            snapshot.geometry = Some(*geometry);
            Ok(DisplayResponse::Control { control: snapshot })
        })();
        if send_failed {
            *input = Input::Failed;
        }
        result
    }
}

impl Viewer {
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
            result = self.observation.serve(client) => result,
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
            }),
        }
    }

    pub(in crate::registry) fn stop(&self) {
        self.stopped.cancel();
        self.state.lock().unwrap().input = Input::Failed;
    }

    async fn ensure_input(self: &Arc<Self>, source: &GraphicalSource) -> Result<()> {
        let _starting = self.starting.lock().await;
        match self.state.lock().unwrap().input {
            Input::Live { .. } => return Ok(()),
            Input::Failed => bail!("managed display input connection was lost"),
            Input::Unopened => {}
        }
        let (socket, greeting) = tokio::select! {
            biased;
            _ = self.stopped.cancelled() => bail!("display source retired"),
            result = timeout(ADMISSION, async {
                let mut socket = source.connect_display().await?;
                socket.write_all(&[1]).await?;
                let greeting = Greeting::read(&mut socket).await?;
                socket.write_all(&[0, 0, 0, 0, 32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0]).await?;
                socket.write_all(&[2, 0, 0, 1, 255, 255, 255, 33]).await?; // DesktopSize (-223).
                let mut first = PIXEL;
                first[1] = 0;
                socket.write_all(&first).await?;
                Ok::<_, anyhow::Error>((socket, greeting))
            }) => result.context("managed display input admission timed out")??,
        };
        let (width, height) = greeting.dimensions();
        let (read, write) = socket.into_split();
        {
            let mut state = self.state.lock().unwrap();
            ensure!(!self.stopped.is_cancelled(), "display source retired");
            state.input = Input::Live {
                write,
                geometry: DisplayGeometry {
                    revision: 1,
                    width,
                    height,
                },
            };
        }
        let access = self.clone();
        tokio::spawn(async move {
            let mut ticker = interval(LIVENESS);
            ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
            let watch = async {
                loop {
                    ticker.tick().await;
                    if access.revoke_retired().is_err() {
                        break;
                    }
                }
            };
            tokio::select! {
                _ = access.stopped.cancelled() => {},
                _ = watch => {},
                _ = observe_source::serve(read, sink(), greeting, |event| access.update(event)) => {},
            }
            access.state.lock().unwrap().input = Input::Failed;
        });
        Ok(())
    }

    fn revoke_retired(&self) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        let State { control, input } = &mut *state;
        let Input::Live { write, geometry } = input else {
            bail!("display input ended")
        };
        control.revoke_retired(*geometry, |event| Ok(send_event(write, event)?))
    }

    fn update(&self, event: Update) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        let State { control, input } = &mut *state;
        let Input::Live { write, geometry } = input else {
            return Err(io::ErrorKind::BrokenPipe.into());
        };
        match event {
            Update::Resize(width, height) => {
                let revision = geometry
                    .revision
                    .checked_add(1)
                    .ok_or_else(|| observe_source_error("display geometry revision exhausted"))?;
                let next = DisplayGeometry {
                    revision,
                    width,
                    height,
                };
                next.validate().map_err(io::Error::other)?;
                control
                    .resize(next, |event| Ok(send_event(write, event)?))
                    .map_err(io::Error::other)?;
                *geometry = next;
                Ok(())
            }
            Update::Complete => write_packet(write, &PIXEL),
        }
    }
}

fn send_event(write: &OwnedWriteHalf, event: DisplayInput) -> io::Result<()> {
    match event {
        DisplayInput::Key { keysym, down } => {
            let mut bytes = [4, u8::from(down), 0, 0, 0, 0, 0, 0];
            bytes[4..].copy_from_slice(&keysym.to_be_bytes());
            write_packet(write, &bytes)
        }
        DisplayInput::Pointer { x, y, buttons } => {
            let [x1, x2] = x.to_be_bytes();
            let [y1, y2] = y.to_be_bytes();
            write_packet(write, &[5, buttons, x1, x2, y1, y2])
        }
    }
}

fn write_packet(write: &OwnedWriteHalf, packet: &[u8]) -> io::Result<()> {
    // Never queue or retry a partial input write. Dropping this connection retires
    // its source-side input state; the broker rejects further input for this source.
    if write.try_write(packet)? != packet.len() {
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
