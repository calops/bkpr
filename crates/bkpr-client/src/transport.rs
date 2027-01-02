use anyhow::{Context, Result, bail};
use bkpr_protocol::{
    ClientAuthority, Operation, PROTOCOL_VERSION, Payload, Request, RequestFailure, RequestOutcome,
    Response,
    wire::{self, Codec, Kind},
};
use serde_json::Value;
use std::{io::Write, os::unix::net::UnixStream, path::Path, time::Duration};

#[path = "client_lifetime.rs"]
pub(crate) mod client_lifetime;
pub use client_lifetime::{
    DisplayStream, Endpoint, Lifecycle, RegisteredClient, detached_before_dispatch,
};

/// Run on an admission worker, never the terminal thread. Cancellation drops
/// only this request's socket. Session and daemon identity probes do not mutate
/// native state; cancelling other requests after dispatch leaves their outcome unknown.
pub fn checked_cancellable(
    socket: &Path,
    operation: Operation,
    cancellation: &tokio_util::sync::CancellationToken,
) -> Result<Value> {
    let tracks_outcome = tracks_outcome(&operation);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("creating cancellable native request runtime")?
        .block_on(async {
            let dispatched = std::cell::Cell::new(false);
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => {
                    let error = anyhow::anyhow!("native request cancelled");
                    Err(if tracks_outcome && dispatched.get() { mark_outcome_unknown(error) } else { error })
                },
                response = async {
                    let mut stream = tokio::net::UnixStream::connect(socket)
                        .await
                        .with_context(|| format!("connecting to {}", socket.display()))?;
                    dispatched.set(true);
                    request_async(&mut stream, &Request::new(operation), Codec::new(), wire::MAX_RESPONSE).await
                } => checked_response(response?),
            }
        })
}

fn tracks_outcome(operation: &Operation) -> bool {
    !matches!(operation, Operation::SessionInfo | Operation::DaemonInfo)
}

/// Reads exactly one frame, leaving a coalesced lifetime event on the socket.
pub(crate) async fn request_async(
    stream: &mut tokio::net::UnixStream,
    request: &Request,
    mut codec: Codec,
    response_limit: usize,
) -> Result<Response> {
    let frame = wire::encode_frame(Kind::Request, codec.encode_request(request)?)?;
    if tracks_outcome(&request.operation) {
        request_frame_async(stream, frame, response_limit).await
    } else {
        exchange_frame_async(stream, frame, response_limit).await
    }
}

pub(crate) async fn request_client_async(
    stream: &mut tokio::net::UnixStream,
    authority: &ClientAuthority,
    operation: &Operation,
    mut codec: Codec,
) -> Result<Response> {
    let frame = wire::encode_frame(
        Kind::Request,
        codec.encode_client_request(authority, operation)?,
    )?;
    request_frame_async(stream, frame, wire::MAX_RESPONSE).await
}

async fn request_frame_async(
    stream: &mut tokio::net::UnixStream,
    frame: Vec<u8>,
    response_limit: usize,
) -> Result<Response> {
    exchange_frame_async(stream, frame, response_limit)
        .await
        .map_err(mark_outcome_unknown)
}

async fn exchange_frame_async(
    stream: &mut tokio::net::UnixStream,
    frame: Vec<u8>,
    response_limit: usize,
) -> Result<Response> {
    use tokio::io::AsyncWriteExt;
    tokio::time::timeout(Duration::from_secs(15), async {
        stream.write_all(&frame).await?;
        read_response_async(stream, response_limit).await
    })
    .await
    .context("native response deadline")?
}

async fn read_response_async(
    stream: &mut tokio::net::UnixStream,
    limit: usize,
) -> Result<Response> {
    use tokio::io::AsyncReadExt;
    let mut header = [0; wire::HEADER_LEN];
    stream.read_exact(&mut header).await?;
    let length = wire::frame_payload_len(&header, Kind::Response, limit)?;
    let mut payload = vec![0; length];
    stream.read_exact(&mut payload).await?;
    validate_response(wire::decode_response_owned(payload)?)
}

#[derive(Debug)]
struct OutcomeUnknown;
impl std::fmt::Display for OutcomeUnknown {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("request outcome unknown; do not replay")
    }
}
impl std::error::Error for OutcomeUnknown {}

/// Whether the error leaves a dispatched request's outcome unresolved; never replay it.
pub fn outcome_unknown(error: &anyhow::Error) -> bool {
    error.is::<OutcomeUnknown>()
}

/// A proven pre-dispatch reservation conflict, not authorization to replay.
#[derive(Debug)]
pub struct RequestBusy {
    /// Backend identity whose request reservation could not be acquired.
    pub target_id: String,
}
impl std::fmt::Display for RequestBusy {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "target {} is busy", self.target_id)
    }
}
impl std::error::Error for RequestBusy {}

/// Preserve that a dispatched native operation may have changed state without a verified outcome.
pub fn mark_outcome_unknown(error: anyhow::Error) -> anyhow::Error {
    error.context(OutcomeUnknown)
}

#[derive(Debug)]
struct SessionClosing(RequestOutcome);
impl std::fmt::Display for SessionClosing {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("session is shutting down")
    }
}
impl std::error::Error for SessionClosing {}

#[derive(Debug)]
struct InterruptedObservation;
impl std::fmt::Display for InterruptedObservation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("observational request interrupted")
    }
}
impl std::error::Error for InterruptedObservation {}

pub(crate) fn shutdown_not_dispatched(error: &anyhow::Error) -> bool {
    !outcome_unknown(error)
        && (detached_before_dispatch(error)
            || matches!(
                error.downcast_ref::<SessionClosing>(),
                Some(SessionClosing(RequestOutcome::NotDispatched))
            ))
}

pub(crate) fn server_closing(error: &anyhow::Error) -> bool {
    error.is::<SessionClosing>()
}

pub(crate) fn expected_shutdown(error: &anyhow::Error, session_ended: bool) -> bool {
    shutdown_not_dispatched(error)
        || (error.is::<InterruptedObservation>() && (session_ended || error.is::<SessionClosing>()))
}

fn observation_error(error: anyhow::Error) -> anyhow::Error {
    let interrupted = error.is::<SessionClosing>()
        || error.chain().any(|cause| {
            cause.downcast_ref::<std::io::Error>().is_some_and(|error| {
                matches!(
                    error.kind(),
                    std::io::ErrorKind::UnexpectedEof
                        | std::io::ErrorKind::BrokenPipe
                        | std::io::ErrorKind::ConnectionAborted
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::ConnectionRefused
                        | std::io::ErrorKind::NotConnected
                        | std::io::ErrorKind::NotFound
                )
            })
        });
    if interrupted {
        error.context(InterruptedObservation)
    } else {
        error
    }
}

/// Every request is sent once. A disconnected mutation is never replayed.
pub fn request(socket: &Path, request: &Request) -> Result<Response> {
    request_using(socket, request, Codec::new())
}

/// Send one native request using the caller's response capabilities.
/// A lost or ambiguous response does not authorize replay.
pub fn request_using(socket: &Path, request: &Request, mut codec: Codec) -> Result<Response> {
    let mut stream = UnixStream::connect(socket)
        .with_context(|| format!("connecting to {}", socket.display()))?;
    stream.set_read_timeout(Some(Duration::from_secs(15)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    request_encoded_stream(&mut stream, codec.encode_request(request)?)
}

/// A caller-owned connection allows cancellation by shutting down a cloned socket.
/// Configure read/write deadlines before dispatch; no request is replayed.
pub fn request_stream(stream: &mut UnixStream, request: &Request) -> Result<Response> {
    request_stream_using(stream, request, Codec::new())
}

fn request_stream_using(
    stream: &mut UnixStream,
    request: &Request,
    mut codec: Codec,
) -> Result<Response> {
    request_encoded_stream(stream, codec.encode_request(request)?)
}

fn request_client_stream(
    stream: &mut UnixStream,
    authority: &ClientAuthority,
    operation: &Operation,
    mut codec: Codec,
    admit: impl FnOnce() -> bool,
) -> Result<Option<Response>> {
    let payload = codec.encode_client_request(authority, operation)?;
    if admit() {
        request_encoded_stream(stream, payload).map(Some)
    } else {
        Ok(None)
    }
}

const FILE_RECEIPT_LIMIT: usize = 16 * 1024;
pub(crate) const FILE_STREAM_TIMEOUT: Duration = Duration::from_secs(30);

/// Dispatch one file admission and read a bounded native reply on the caller's socket.
/// `None` uses the ordinary operation envelope (for example, launch-authenticated agents);
/// `Some` uses registered client authority. Set socket deadlines before dispatch.
/// A ready reply leaves the socket positioned for bulk I/O; no request is replayed.
pub fn file_admission(
    stream: &mut UnixStream,
    authority: Option<&ClientAuthority>,
    operation: Operation,
) -> Result<Payload> {
    let mut codec = Codec::new();
    let payload = match authority {
        Some(authority) => codec.encode_client_request(authority, &operation)?,
        None => codec.encode_request(&Request::new(operation))?,
    };
    checked_payload_response(request_encoded_limited(
        stream,
        payload,
        FILE_RECEIPT_LIMIT,
    )?)
}

/// The caller has written the complete FIN. Drain a bounded reply even after
/// cancellation; a validated rejection is known, but a lost response is not.
pub(crate) async fn file_receipt(stream: &mut tokio::net::UnixStream) -> Result<Payload> {
    let response = tokio::time::timeout(
        FILE_STREAM_TIMEOUT,
        read_response_async(stream, FILE_RECEIPT_LIMIT),
    )
    .await
    .context("file upload receipt deadline")
    .and_then(|response| response)
    .context(OutcomeUnknown)?;
    checked_payload_response(response)
}

fn read_response(stream: &mut UnixStream, limit: usize) -> Result<Response> {
    let bytes = wire::read_frame(stream, Kind::Response, limit)?;
    validate_response(wire::decode_response_owned(bytes).context("decoding server response")?)
}

fn request_encoded_stream(stream: &mut UnixStream, payload: &[u8]) -> Result<Response> {
    request_encoded_limited(stream, payload, wire::MAX_RESPONSE)
}

fn request_encoded_limited(
    stream: &mut UnixStream,
    payload: &[u8],
    limit: usize,
) -> Result<Response> {
    anyhow::ensure!(
        payload.len() <= wire::MAX_REQUEST,
        "native request exceeds frame limit"
    );
    // A missing or invalid reply cannot establish whether a mutation executed.
    // Keep that uncertainty typed through caller error contexts.
    let response = (|| -> Result<Response> {
        {
            let mut writer = std::io::BufWriter::new(&mut *stream);
            wire::write_frame(&mut writer, Kind::Request, payload)?;
            writer.flush()?;
        }
        read_response(stream, limit)
    })();
    response.context(OutcomeUnknown)
}
/// Dispatch once, returning diagnostic JSON or the daemon's rejection.
pub fn checked(socket: &Path, operation: Operation) -> Result<Value> {
    checked_payload(socket, operation)?.into_json()
}

/// Preserve native pane scene bytes for callers that do not need diagnostic JSON.
pub fn checked_payload(socket: &Path, operation: Operation) -> Result<Payload> {
    checked_payload_response(request(socket, &Request::new(operation))?)
}

/// Dispatch once with the caller's response capabilities and retain the typed reply.
pub fn checked_payload_using(socket: &Path, operation: Operation, codec: Codec) -> Result<Payload> {
    checked_payload_response(request_using(socket, &Request::new(operation), codec)?)
}

pub(crate) const DISPLAY_RECEIPT_LIMIT: usize = 16 * 1024;

/// Send one authenticated agent display request on a caller-owned async socket.
///
/// The caller owns cancellation and must drop the stream after cancellation or
/// failure. A successful `Opened` reply leaves the socket ready for read-only
/// RFB. The daemon authenticates the launch, binding, workspace and action.
pub async fn agent_display_request(
    stream: &mut tokio::net::UnixStream,
    operation: Operation,
) -> Result<bkpr_protocol::display::DisplayResponse> {
    anyhow::ensure!(
        matches!(
            &operation,
            Operation::Agent {
                guard: Some(_),
                request: bkpr_protocol::AgentRequest::Display { .. },
                ..
            }
        ),
        "expected a binding-guarded display request"
    );
    let response = request_async(
        stream,
        &Request::new(operation),
        Codec::new(),
        DISPLAY_RECEIPT_LIMIT,
    )
    .await?;
    match checked_payload_response(response)? {
        Payload::Display(reply) => Ok(reply),
        _ => Err(mark_outcome_unknown(anyhow::anyhow!(
            "unexpected display receipt"
        ))),
    }
}

/// Dispatch once on a connection whose lifetime and deadlines the caller owns.
pub fn checked_stream(stream: &mut UnixStream, operation: Operation) -> Result<Value> {
    checked_stream_payload(stream, operation)?.into_json()
}

/// Dispatch once on a caller-owned connection and retain the typed native payload.
pub fn checked_stream_payload(stream: &mut UnixStream, operation: Operation) -> Result<Payload> {
    checked_payload_response(request_stream(stream, &Request::new(operation))?)
}

fn validate_response(response: Response) -> Result<Response> {
    if response.version != PROTOCOL_VERSION {
        bail!("unsupported server protocol version");
    }
    match (
        response.ok,
        response.result.is_some(),
        response.error.is_some(),
    ) {
        (true, true, false) if response.failure.is_none() => Ok(response),
        (false, false, true) => Ok(response),
        _ => bail!("incomplete or contradictory server response"),
    }
}

fn checked_response(response: Response) -> Result<Value> {
    checked_payload_response(response)?.into_json()
}

fn checked_payload_response(response: Response) -> Result<Payload> {
    if !response.ok {
        let message = response.error.expect("validated rejection has an error");
        let ambiguous = message.contains("outcome unknown");
        let error = match response.failure {
            Some(RequestFailure::SessionClosing { outcome }) => {
                let unknown = outcome == RequestOutcome::Unknown;
                let error = anyhow::Error::msg(message).context(SessionClosing(outcome));
                return Err(if unknown {
                    error.context(OutcomeUnknown)
                } else {
                    error
                });
            }
            Some(RequestFailure::Busy { target_id }) => {
                return Err(anyhow::Error::msg(message).context(RequestBusy { target_id }));
            }
            Some(
                RequestFailure::AuthorityChanged { .. }
                | RequestFailure::ManagedLaunchRejected { .. },
            ) => {
                return Err(anyhow::Error::msg(message));
            }
            None => anyhow::Error::msg(message),
        };
        return Err(if ambiguous {
            error.context(OutcomeUnknown)
        } else {
            error
        });
    }
    response
        .result
        .context("successful response omitted result")
}

#[cfg(test)]
pub(crate) mod test_wire {
    use super::*;
    use std::io::Read;

    pub(crate) fn read_request(stream: &mut impl Read) -> Result<Request> {
        wire::decode_request(&wire::read_frame(stream, Kind::Request, wire::MAX_REQUEST)?)
    }

    pub(crate) fn write_response(stream: &mut impl Write, response: &Response) -> Result<()> {
        let mut codec = Codec::new();
        wire::write_frame(stream, Kind::Response, codec.encode_response(response)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{os::unix::net::UnixListener, thread};

    #[test]
    fn invalid_channel_mutation_has_known_outcome_before_dispatch() {
        use bkpr_protocol::channels::{ChannelId, ChannelPost, ChannelRequest};

        let (mut client, mut peer) = UnixStream::pair().unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let authority = ClientAuthority {
            client_id: "client".into(),
            token: "token".into(),
        };
        let error = request_client_stream(
            &mut client,
            &authority,
            &Operation::Channels {
                request: ChannelRequest::Post {
                    channel_id: ChannelId("channel".into()),
                    post: ChannelPost {
                        attachment_spans: Vec::new(),
                        idempotency_key: "request".into(),
                        text: String::new(),
                        intent: Default::default(),
                        mentions: vec![],
                        mention_spans: vec![],
                        reply_to: None,
                        attachments: vec![],
                        source: None,
                        acknowledge_reply: false,
                        questions: Vec::new(),
                    },
                },
            },
            Codec::new(),
            || true,
        )
        .unwrap_err();
        assert!(!outcome_unknown(&error));
        drop(client);
        assert_eq!(std::io::Read::read(&mut peer, &mut [0u8; 1]).unwrap(), 0);
    }

    fn reply(response: Response) -> Vec<u8> {
        let mut codec = Codec::new();
        wire::encode_frame(Kind::Response, codec.encode_response(&response).unwrap()).unwrap()
    }

    fn rejected_reply(reply: Vec<u8>) -> anyhow::Error {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("control.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let bytes = wire::read_frame(&mut stream, Kind::Request, wire::MAX_REQUEST).unwrap();
            // The fixture has accepted a real mutation before losing/corrupting
            // its reply; the client cannot infer that it is safe to replay.
            assert!(matches!(
                wire::decode_request(&bytes).unwrap().operation,
                Operation::Shutdown
            ));
            stream.write_all(&reply).unwrap();
        });
        let error = checked(&socket, Operation::Shutdown).unwrap_err();
        server.join().unwrap();
        error
    }

    #[test]
    fn lost_or_invalid_mutation_replies_keep_unknown_outcome_through_context() {
        let success = Response {
            version: PROTOCOL_VERSION,
            ok: true,
            result: Some(serde_json::json!({}).into()),
            error: None,
            failure: None,
        };
        let mut truncated = reply(success.clone());
        truncated.pop();
        let mut wrong_family = reply(success.clone());
        wrong_family[4..8].copy_from_slice(&(PROTOCOL_VERSION + 1).to_le_bytes());
        let cases = [
            Vec::new(),
            wire::encode_frame(Kind::Response, &[0]).unwrap(),
            wire::encode_frame(Kind::Request, &[0]).unwrap(),
            truncated,
            wrong_family,
            reply(Response {
                result: None,
                ..success.clone()
            }),
            reply(Response {
                error: Some("contradiction".into()),
                ..success
            }),
        ];
        for reply in cases {
            let error = rejected_reply(reply).context("dispatching the user's command");
            assert!(outcome_unknown(&error), "{error:#}");
        }
    }

    #[test]
    fn explicit_rejection_and_native_timeout_have_distinct_outcomes() {
        for (message, unknown) in [
            ("only current size owner may seed terminal colors", false),
            (
                "pane command timed out; outcome unknown, do not retry input",
                true,
            ),
        ] {
            let reply = reply(Response {
                version: PROTOCOL_VERSION,
                ok: false,
                result: None,
                error: Some(message.into()),
                failure: None,
            });
            let error = rejected_reply(reply);
            assert_eq!(outcome_unknown(&error), unknown, "{error:#}");
        }
    }

    #[test]
    fn connection_failure_is_known_not_dispatched() {
        let directory = tempfile::tempdir().unwrap();
        let error =
            checked(&directory.path().join("absent.sock"), Operation::Shutdown).unwrap_err();
        assert!(!outcome_unknown(&error));
    }
    #[test]
    fn typed_shutdown_rejection_does_not_hide_unknown_or_untyped_failures() {
        for (failure, unknown, clean) in [
            (None, false, false),
            (
                Some(RequestFailure::SessionClosing {
                    outcome: RequestOutcome::NotDispatched,
                }),
                false,
                true,
            ),
            (
                Some(RequestFailure::SessionClosing {
                    outcome: RequestOutcome::Unknown,
                }),
                true,
                false,
            ),
        ] {
            let error = rejected_reply(reply(Response {
                version: PROTOCOL_VERSION,
                ok: false,
                result: None,
                error: Some("session is shutting down".into()),
                failure,
            }));
            assert_eq!(outcome_unknown(&error), unknown);
            assert_eq!(expected_shutdown(&error, true), clean);
        }
        let error = rejected_reply(reply(Response {
            version: PROTOCOL_VERSION,
            ok: true,
            result: Some(serde_json::json!({"committed":true}).into()),
            error: None,
            failure: Some(RequestFailure::SessionClosing {
                outcome: RequestOutcome::NotDispatched,
            }),
        }));
        assert!(outcome_unknown(&error));
        assert!(!expected_shutdown(&error, true));
    }

    #[test]
    fn typed_busy_preserves_target_and_is_known_even_with_ambiguous_error_words() {
        let error = rejected_reply(reply(Response {
            version: PROTOCOL_VERSION,
            ok: false,
            result: None,
            error: Some("outcome unknown is a target label, not a dispatch outcome".into()),
            failure: Some(RequestFailure::Busy {
                target_id: "window-exact".into(),
            }),
        }));
        assert!(!outcome_unknown(&error));
        assert!(!expected_shutdown(&error, true));
        assert_eq!(
            error.downcast_ref::<RequestBusy>().unwrap().target_id,
            "window-exact"
        );
    }
}
