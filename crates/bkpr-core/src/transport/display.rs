use super::{PendingResponse, Registry, authenticated_peer, peer_connected, send_native};
use anyhow::{Context, Result, bail, ensure};
use bkpr_protocol::{
    AgentRequest, Operation, Payload,
    display::{DisplayResponse, OBSERVER_RESERVATION_PREFIX},
};
use std::{io, os::unix::net::UnixStream, sync::LazyLock};
use tokio::{
    runtime::{Builder, Runtime},
    sync::Semaphore,
};

#[derive(Debug)]
pub(super) struct ObservationBusy(pub(super) String);

impl std::fmt::Display for ObservationBusy {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("graphical display stream capacity reached")
    }
}

impl std::error::Error for ObservationBusy {}

pub(super) struct Workers {
    runtime: LazyLock<io::Result<Runtime>>,
    observers: Semaphore,
    viewports: Semaphore,
    controls: Semaphore,
}

impl Default for Workers {
    fn default() -> Self {
        Self {
            runtime: LazyLock::new(|| {
                Builder::new_multi_thread()
                    .worker_threads(2)
                    .thread_name("bkpr-display")
                    .enable_all()
                    .build()
            }),
            observers: Semaphore::new(16),
            viewports: Semaphore::new(16),
            controls: Semaphore::new(8),
        }
    }
}

pub(super) fn matches(operation: &Operation) -> bool {
    match operation {
        Operation::Client { request, .. } => matches!(request.as_ref(), Operation::Display { .. }),
        Operation::Agent { request, .. } => matches!(request, AgentRequest::Display { .. }),
        _ => false,
    }
}

pub(super) fn serve(
    registry: &Registry,
    stream: &UnixStream,
    operation: Operation,
    workers: &Workers,
    enter_stream: impl FnOnce(),
    track_receipt: &dyn Fn() -> Result<PendingResponse>,
) -> Result<Option<Payload>> {
    let (caller, request) = match operation {
        Operation::Client { authority, request } => {
            let Operation::Display { request } = *request else {
                bail!("invalid display request")
            };
            registry.display_attachment(&authority, request, stream)?
        }
        Operation::Agent {
            launch_id,
            token,
            guard,
            request: AgentRequest::Display { request },
        } => {
            let peer = authenticated_peer(stream)?;
            let caller = registry.display_agent(&launch_id, &token, guard, &peer, &request)?;
            (caller, *request)
        }
        _ => bail!("invalid display request"),
    };
    let resolved = registry.resolve_display(caller, request)?;
    let sizing = resolved.is_viewport();
    let open = resolved.is_open();
    let slots = if sizing {
        &workers.viewports
    } else if open {
        &workers.observers
    } else {
        &workers.controls
    };
    let _slot = match slots.try_acquire() {
        Ok(slot) => slot,
        Err(tokio::sync::TryAcquireError::NoPermits) if open => {
            return Err(ObservationBusy(format!(
                "{OBSERVER_RESERVATION_PREFIX}{}",
                resolved.source_id()
            ))
            .into());
        }
        Err(error) => return Err(error).context("graphical display stream capacity reached"),
    };
    ensure!(
        peer_connected(stream),
        "display connection ended before admission"
    );
    let runtime = workers
        .runtime
        .as_ref()
        .map_err(|error| anyhow::anyhow!("starting graphical display workers: {error}"))?;
    if sizing {
        let viewport = resolved.viewport()?;
        return serve_stream(
            runtime,
            stream,
            enter_stream,
            track_receipt,
            DisplayResponse::ViewportOpened {},
            move |stream| viewport.serve(stream),
        );
    }
    if !open {
        return Ok(Some(Payload::Display(
            runtime.block_on(resolved.request())?,
        )));
    }
    let viewer = runtime.block_on(resolved.open())?;
    let response = DisplayResponse::Opened {
        geometry: viewer.geometry(),
        supports_wheel_notch: true,
    };
    serve_stream(
        runtime,
        stream,
        enter_stream,
        track_receipt,
        response,
        move |stream| async move { Ok(viewer.serve(stream).await?) },
    )
}

fn serve_stream<F: Future<Output = Result<()>>>(
    runtime: &Runtime,
    stream: &UnixStream,
    enter_stream: impl FnOnce(),
    track_receipt: &dyn Fn() -> Result<PendingResponse>,
    response: DisplayResponse,
    serve: impl FnOnce(tokio::net::UnixStream) -> F,
) -> Result<Option<Payload>> {
    ensure!(
        peer_connected(stream),
        "display connection ended during admission"
    );
    let io = stream.try_clone()?;
    enter_stream();
    {
        let _receipt = track_receipt()?;
        if send_native(stream, Ok(Payload::Display(response))).is_err() {
            return Ok(None);
        }
    }
    // Both subprotocols own the socket after admission; never append a native error.
    let _ = runtime.block_on(async {
        io.set_nonblocking(true)?;
        serve(tokio::net::UnixStream::from_std(io)?).await
    });
    Ok(None)
}
