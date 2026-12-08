use super::{ConnectionPurpose, DetachedBeforeDispatch, Endpoint, Inflight, Lease};
use crate::transport::{
    DISPLAY_RECEIPT_LIMIT, RequestBusy, checked_payload_response, mark_outcome_unknown,
    request_frame_async,
};
use anyhow::{Context, Result, bail, ensure};
use bkpr_protocol::display::{
    DisplayAction, DisplayRequest, DisplayResponse, DisplayTarget, OBSERVER_RESERVATION_PREFIX,
};
use bkpr_protocol::{Operation, Payload, wire};
use std::{
    io,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context as TaskContext, Poll},
    time::Duration,
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;

const REBASELINE_TIMEOUT: Duration = Duration::from_secs(10);
const REBASELINE_BACKOFF: Duration = Duration::from_millis(25);
const REBASELINE_BACKOFF_MAX: Duration = Duration::from_millis(200);

/// Shared RFB observation through a registered Bkpr attachment.
///
/// RFB writes may negotiate observation and request framebuffer updates only.
/// Input uses [`Endpoint::display_request`]. Dropping this stream closes the
/// view; attachment revocation also closes it and never stops the source.
pub struct DisplayStream {
    stream: tokio::net::UnixStream,
    pub(crate) geometry: Option<bkpr_protocol::display::DisplayGeometry>,
    _inflight: Inflight<Arc<Lease>>,
}

impl AsyncRead for DisplayStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_read(cx, buffer)
    }
}

impl AsyncWrite for DisplayStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().stream).poll_write(cx, bytes)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_shutdown(cx)
    }
}

impl Endpoint {
    /// Open a read-only display stream on the worker's Tokio runtime.
    ///
    /// The request uses the existing local or SSH attachment. It cannot name
    /// a socket, forward a password, acquire input authority or replay an open.
    /// For an external source, the operator must first configure the server to
    /// honor shared connections. Bkpr cannot verify that before opening, and a
    /// misconfigured server may disconnect existing viewers.
    /// `cancellation` applies until admission; drop the result to close a view.
    pub async fn open_display(
        &self,
        target: DisplayTarget,
        cancellation: &CancellationToken,
    ) -> Result<DisplayStream> {
        self.open_display_stream(
            target,
            DisplayAction::Open {},
            ConnectionPurpose::Display { rebaseline: false },
            cancellation,
            None,
        )
        .await
    }

    pub(crate) async fn reopen_display(
        &self,
        target: DisplayTarget,
        cancellation: &CancellationToken,
    ) -> Result<DisplayStream> {
        self.reopen_display_until(target, cancellation, Instant::now() + REBASELINE_TIMEOUT)
            .await
    }

    pub(crate) async fn reopen_display_until(
        &self,
        target: DisplayTarget,
        cancellation: &CancellationToken,
        deadline: Instant,
    ) -> Result<DisplayStream> {
        let mut backoff = REBASELINE_BACKOFF;
        loop {
            let result = self
                .open_display_stream(
                    target.clone(),
                    DisplayAction::Open {},
                    ConnectionPurpose::Display { rebaseline: true },
                    cancellation,
                    Some(deadline),
                )
                .await;
            match result {
                Err(error)
                    if error.downcast_ref::<RequestBusy>().is_some_and(|busy| {
                        busy.target_id.strip_prefix(OBSERVER_RESERVATION_PREFIX)
                            == Some(target.source_id.as_str())
                    }) => {}
                other => return other,
            }
            tokio::select! {
                biased;
                _ = self.lease.cancellation.cancelled() => return Err(DetachedBeforeDispatch.into()),
                _ = cancellation.cancelled() => bail!("display rebaseline cancelled"),
                _ = sleep_until(deadline.min(Instant::now() + backoff)) => {}
            }
            backoff = (backoff * 2).min(REBASELINE_BACKOFF_MAX);
        }
    }

    pub(crate) async fn open_viewport(
        &self,
        target: DisplayTarget,
        cancellation: &CancellationToken,
    ) -> Result<DisplayStream> {
        self.open_display_stream(
            target,
            DisplayAction::Viewport {},
            ConnectionPurpose::Observation,
            cancellation,
            None,
        )
        .await
    }

    pub(crate) fn supports_wheel_notch(&self) -> bool {
        self.lease.supports_wheel_notch.load(Ordering::Relaxed)
    }

    async fn open_display_stream(
        &self,
        target: DisplayTarget,
        action: DisplayAction,
        purpose: ConnectionPurpose,
        cancellation: &CancellationToken,
        deadline: Option<Instant>,
    ) -> Result<DisplayStream> {
        let sizing = matches!(action, DisplayAction::Viewport {});
        self.ensure_live()?;
        let authority = self
            .lease
            .authority
            .as_ref()
            .context("display access requires registration")?;
        target.validate()?;
        let dispatched = AtomicBool::new(false);
        let open = async {
            let stream = self.connector.connect_async(purpose, cancellation).await?;
            let inflight = Inflight::new(self.lease.clone(), &stream, true)?;
            stream.set_nonblocking(true)?;
            let mut stream = tokio::net::UnixStream::from_std(stream)?;
            let operation = Operation::Display {
                request: DisplayRequest { target, action },
            };
            let frame = wire::encode_frame(
                wire::Kind::Request,
                wire::Codec::new().encode_client_request(authority, &operation)?,
            )?;
            self.ensure_live()?;
            dispatched.store(true, Ordering::Relaxed);
            let response = request_frame_async(&mut stream, frame, DISPLAY_RECEIPT_LIMIT).await?;
            let geometry = match (sizing, checked_payload_response(response)?) {
                (
                    false,
                    Payload::Display(DisplayResponse::Opened {
                        geometry,
                        supports_wheel_notch,
                    }),
                ) => {
                    if supports_wheel_notch {
                        self.lease
                            .supports_wheel_notch
                            .store(true, Ordering::Relaxed);
                    }
                    geometry
                }
                (true, Payload::Display(DisplayResponse::ViewportOpened {})) => None,
                _ => {
                    return Err(mark_outcome_unknown(anyhow::anyhow!(
                        "unexpected display admission receipt"
                    )));
                }
            };
            Ok(DisplayStream {
                stream,
                geometry,
                _inflight: inflight,
            })
        };
        tokio::select! {
            biased;
            _ = self.lease.cancellation.cancelled() => Err(if dispatched.load(Ordering::Relaxed) {
                mark_outcome_unknown(anyhow::anyhow!("attachment ended during display admission"))
            } else {
                DetachedBeforeDispatch.into()
            }),
            _ = cancellation.cancelled() => Err(if dispatched.load(Ordering::Relaxed) {
                mark_outcome_unknown(anyhow::anyhow!("display admission cancelled"))
            } else {
                anyhow::anyhow!("display admission cancelled before dispatch")
            }),
            _ = async {
                match deadline {
                    Some(deadline) => sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            } => Err(if dispatched.load(Ordering::Relaxed) {
                mark_outcome_unknown(anyhow::anyhow!("display rebaseline admission timed out"))
            } else {
                anyhow::anyhow!("display rebaseline admission timed out before dispatch")
            }),
            result = open => result,
        }
    }

    /// Inspect or change control, send typed input, or release held controls once.
    ///
    /// This is a blocking worker call, not a render/terminal event callback.
    /// Serialize input calls in source order. A lost receipt cannot be replayed.
    /// Use [`Self::open_display`] for observation streams.
    pub fn display_request(&self, request: DisplayRequest) -> Result<DisplayResponse> {
        self.display_request_if(request, || true)?
            .context("unconditional display request was not dispatched")
    }

    pub(crate) fn display_request_if(
        &self,
        request: DisplayRequest,
        admit: impl FnOnce() -> bool,
    ) -> Result<Option<DisplayResponse>> {
        ensure!(
            self.lease.authority.is_some(),
            "display access requires registration"
        );
        let control = match request.action {
            DisplayAction::Open {} | DisplayAction::Viewport {} => {
                bail!("display open requires the streaming endpoint")
            }
            DisplayAction::Inspect {}
            | DisplayAction::Grant { .. }
            | DisplayAction::Revoke { .. }
            | DisplayAction::Takeover { .. }
            | DisplayAction::Focus { .. }
            | DisplayAction::ModifiedFocus { .. } => true,
            DisplayAction::Input { .. } | DisplayAction::Release { .. } => false,
        };
        let Some(payload) = self.checked_payload_if(Operation::Display { request }, admit)? else {
            return Ok(None);
        };
        match (control, payload) {
            (true, Payload::Display(response @ DisplayResponse::Control { .. }))
            | (false, Payload::Display(response @ DisplayResponse::Applied {})) => {
                Ok(Some(response))
            }
            _ => Err(mark_outcome_unknown(anyhow::anyhow!(
                "unexpected display control receipt"
            ))),
        }
    }
}
