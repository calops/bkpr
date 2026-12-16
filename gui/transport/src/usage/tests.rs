use super::*;
use crate::drive_mux;
use bkpr_protocol::{ClientAuthority, PROTOCOL_VERSION, Payload, RequestFailure, Response, wire};
use std::{future::poll_fn, pin::pin};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::Instant,
};
use tokio_util::compat::{FuturesAsyncReadCompatExt as _, TokioAsyncReadCompatExt as _};

fn cursor(instance: &str, revision: u64) -> UsageCursor {
    UsageCursor {
        instance_id: instance.into(),
        revision,
    }
}

fn snapshot(instance: &str, revision: u64, reason: Option<&str>) -> UsageView {
    serde_json::from_value(serde_json::json!({
        "instance_id": instance, "revision": revision,
        "accounts": if reason.is_some() { vec![[0, 0]] } else { vec![] },
        "focus": if reason.is_some() { vec![vec![0]] } else { vec![] },
        "providers": reason.map(|_| vec![serde_json::json!({
            "multiple_accounts": false,
            "summary": [{"kind": "unverified", "accounts": [0], "reports": [[0, 0]],
                         "selected": [0, 0], "windows": [], "agents": 1}],
            "details": [{"accounts": [0], "reports": [[0, 0]],
                         "oldest_at_ms": 1, "agents": 1}]
        })]).unwrap_or_default(),
        "sources": reason.map(|reason| vec![serde_json::json!({
            "launch_id": "launch", "pane_id": "pane", "harness": "codex", "live": true,
            "observed_at_ms": 1,
            "report": { "sequence": revision, "active": [], "accounts": [{
                "account": { "provider_id": "provider", "provider_name": "Provider" },
                "observed_at_ms": 1, "observation": {"state": "unavailable", "reason": reason}
            }] }
        })]).unwrap_or_default()
    }))
    .unwrap()
}

fn success(snapshot: &UsageView) -> Response {
    Response {
        version: PROTOCOL_VERSION,
        ok: true,
        result: Some(Payload::Control(serde_json::to_value(snapshot).unwrap())),
        error: None,
        failure: None,
    }
}

fn failure(typed: bool) -> Response {
    Response {
        version: PROTOCOL_VERSION,
        ok: false,
        result: None,
        error: Some("busy diagnostic".into()),
        failure: typed.then(|| RequestFailure::Busy {
            target_id: "usage".into(),
        }),
    }
}

async fn reply(stream: yamux::Stream, expected: Option<UsageCursor>, response: Response) {
    let mut stream = stream.compat();
    let mut header = [0; wire::HEADER_LEN];
    stream.read_exact(&mut header).await.unwrap();
    let length = wire::frame_payload_len(&header, wire::Kind::Request, MAX_METADATA).unwrap();
    let mut bytes = vec![0; length];
    stream.read_exact(&mut bytes).await.unwrap();
    let Operation::Client { authority, request } = wire::decode_request(&bytes).unwrap().operation
    else {
        panic!("expected authenticated usage operation");
    };
    assert_eq!(authority.client_id, "observer");
    assert_eq!(authority.token, "fixture");
    let Operation::Usage {
        after,
        wait_ms,
        curated: true,
    } = *request
    else {
        panic!("unexpected operation")
    };
    assert_eq!(after, expected);
    assert_eq!(wait_ms, if after.is_some() { MAX_WAIT_MS } else { 0 });
    let mut codec = wire::Codec::new();
    let mut frame = Vec::new();
    wire::write_frame(
        &mut frame,
        wire::Kind::Response,
        codec.encode_response(&response).unwrap(),
    )
    .unwrap();
    stream.write_all(&frame).await.unwrap();
    stream.flush().await.unwrap();
}

async fn run(
    steps: Vec<(Option<UsageCursor>, Response)>,
    cancel_after_replies: bool,
) -> (anyhow::Error, Vec<UsageView>, Vec<Instant>) {
    let (client_io, server_io) = tokio::io::duplex(MAX_METADATA);
    let (opens, requests) = mpsc::channel(1);
    let client_mux =
        yamux::Connection::new(client_io.compat(), Default::default(), yamux::Mode::Client);
    let mut server_mux =
        yamux::Connection::new(server_io.compat(), Default::default(), yamux::Mode::Server);
    let authority = ClientAuthority {
        client_id: "observer".into(),
        token: "fixture".into(),
    };
    let mut client = NativeClient {
        opens: &opens,
        codec: wire::Codec::new(),
        framed: Vec::new(),
        authority: &authority,
    };
    let (updates, mut inbox) = mpsc::channel(1);
    let mut times = Vec::new();
    let (cancel, cancelled) = tokio::sync::oneshot::channel();
    let outcome = {
        let server = async {
            for (after, response) in steps {
                let stream = poll_fn(|cx| server_mux.poll_next_inbound(cx))
                    .await
                    .unwrap()
                    .unwrap();
                times.push(Instant::now());
                let response = pin!(reply(stream, after, response));
                tokio::select! {
                    biased;
                    () = response => {}
                    _ = poll_fn(|cx| server_mux.poll_next_inbound(cx)) => panic!("unexpected concurrent request"),
                }
            }
            let _retained = if cancel_after_replies {
                cancel.send(()).unwrap();
                None
            } else {
                Some(cancel)
            };
            let _ = poll_fn(|cx| server_mux.poll_next_inbound(cx)).await;
            panic!("retried a terminal failure");
        };
        let observer = async {
            let delivery = async {
                let mut observing = Box::pin(subscribe(&mut client, &updates));
                let error = tokio::select! {
                    biased;
                    result = &mut observing => result.unwrap_err(),
                    _ = cancelled => anyhow::anyhow!("fixture cancelled"),
                };
                drop(observing);
                if cancel_after_replies {
                    tokio::time::sleep(MAX_BUSY_BACKOFF * 2).await;
                }
                drop(updates);
                error
            };
            let collect = async {
                let mut received = Vec::new();
                while let Some(snapshot) = inbox.recv().await {
                    received.push(snapshot);
                }
                received
            };
            tokio::join!(delivery, collect)
        };
        timeout(Duration::from_secs(5), async {
            tokio::select! {
                outcome = observer => outcome,
                result = drive_mux(client_mux, requests) => panic!("native client ended: {result:?}"),
                () = server => unreachable!(),
            }
        }).await.expect("native usage observation stalled")
    };
    (outcome.0, outcome.1, times)
}

#[tokio::test(start_paused = true)]
async fn busy_preserves_baseline_idle_and_replacement_semantics() {
    let initial = snapshot("one", 1, Some("initial"));
    let changed = snapshot("one", 2, Some("changed"));
    let replacement = snapshot("two", 1, None);
    let (error, received, times) = run(
        vec![
            (None, failure(true)),
            (None, success(&initial)),
            (Some(cursor("one", 1)), failure(true)),
            (Some(cursor("one", 1)), failure(true)),
            (Some(cursor("one", 1)), success(&snapshot("one", 1, None))),
            (Some(cursor("one", 1)), success(&changed)),
            (Some(cursor("one", 2)), success(&replacement)),
            (Some(cursor("two", 1)), failure(false)),
        ],
        false,
    )
    .await;
    assert!(!error.is::<AuthorityChanged>());
    assert_eq!(received, [initial, changed, replacement]);
    assert!(times[1].duration_since(times[0]) >= BUSY_BACKOFF);
    assert!(times[3].duration_since(times[2]) >= BUSY_BACKOFF);
    assert!(times[4].duration_since(times[3]) >= BUSY_BACKOFF * 2);
}

#[tokio::test(start_paused = true)]
async fn invalid_projection_cannot_replace_the_last_valid_snapshot() {
    use bkpr_protocol::usage::{UsageReportRef, UsageWindowRef};
    let initial = snapshot("one", 1, Some("retained measurement"));
    let mut invalid = snapshot("one", 2, Some("no measured window"));
    invalid.providers[0].summary[0]
        .windows
        .push(UsageWindowRef(UsageReportRef(0, 0), 0));
    let (error, received, _) = run(
        vec![
            (None, success(&initial)),
            (Some(cursor("one", 1)), success(&invalid)),
        ],
        false,
    )
    .await;
    assert_eq!(error.to_string(), "invalid usage window reference");
    assert_eq!(received, [initial]);
}

#[tokio::test(start_paused = true)]
async fn an_untyped_busy_diagnostic_is_not_retried() {
    let (error, received, times) = run(vec![(None, failure(false))], false).await;
    assert!(!error.is::<AuthorityChanged>());
    assert!(received.is_empty());
    assert_eq!(times.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn continued_busy_has_a_bounded_backoff() {
    let initial = snapshot("one", 1, Some("retained measurement"));
    let mut steps = (0..8).map(|_| (None, failure(true))).collect::<Vec<_>>();
    steps.push((None, success(&initial)));
    steps.push((Some(cursor("one", 1)), failure(false)));
    let (_, received, times) = run(steps, false).await;
    assert_eq!(received, [initial]);
    for (index, times) in times.windows(2).take(8).enumerate() {
        let expected = BUSY_BACKOFF
            .saturating_mul(1 << index)
            .min(MAX_BUSY_BACKOFF);
        assert_eq!(times[1].duration_since(times[0]), expected);
    }
}

#[tokio::test(start_paused = true)]
async fn cancellation_after_busy_keeps_the_last_snapshot_without_retrying() {
    let initial = snapshot("one", 1, Some("retained measurement"));
    let (error, received, times) = run(
        vec![
            (None, success(&initial)),
            (Some(cursor("one", 1)), failure(true)),
        ],
        true,
    )
    .await;
    assert_eq!(error.to_string(), "fixture cancelled");
    assert_eq!(received, [initial]);
    assert_eq!(times.len(), 2);
}
