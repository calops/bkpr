use super::*;
use crate::{drive_mux, open_stream};
use bkpr_protocol::{ClientAuthority, PROTOCOL_VERSION, Response, wire};
use futures::io::{AsyncRead, AsyncWrite};
use std::{
    future::poll_fn,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio_util::compat::{FuturesAsyncReadCompatExt as _, TokioAsyncReadCompatExt as _};

fn approval() -> bkpr_protocol::roles::RoleApproval {
    serde_json::from_value(serde_json::json!({
        "id": "request", "decision_generation": 1,
        "workspace_id": "workspace", "workspace_name": "Workspace", "role": "coordinator",
        "requester": {"participant_id": "agent", "launch_id": "launch", "binding_generation": 1},
        "participant": {"id": "agent", "kind": "agent", "display_name": "Requester"},
        "prior_holder": null, "expires_at_ms": 18446744073709551615u64
    }))
    .unwrap()
}

#[tokio::test]
async fn retired_role_consent_cannot_dispatch_after_waiting_for_a_stream() {
    for cancel_receipt in [false, true] {
        let source = Arc::new(AtomicBool::new(true));
        let (receipt, result) = oneshot::channel();
        let decision = Decision {
            approval: Approval::Role(approval()),
            approve: true,
            access: ConsentAccess::new(source.clone()),
            receipt,
        };
        let (opens, mut outgoing) = mpsc::channel(1);
        let (client_io, _server_io) = tokio::io::duplex(crate::MAX_ACK);
        let mut mux =
            yamux::Connection::new(client_io.compat(), Default::default(), yamux::Mode::Client);
        let authority = ClientAuthority {
            client_id: "observer".into(),
            token: "fixture".into(),
        };
        let mut client = NativeClient {
            opens: &opens,
            codec: bkpr_protocol::wire::Codec::new(),
            framed: Vec::new(),
            authority: &authority,
        };
        let (finished, held) = oneshot::channel();
        let dispatch = async {
            let outcome = decision.dispatch(&mut client).await;
            let _ = finished.send(());
            outcome
        };
        let retire = async move {
            let open = outgoing.recv().await.unwrap();
            let mut result = Some(result);
            if cancel_receipt {
                result.take();
            } else {
                source.store(false, Ordering::Release);
            }
            let stream = poll_fn(|cx| mux.poll_new_outbound(cx)).await.unwrap();
            assert!(open.send(stream).is_ok());
            if let Some(result) = result {
                assert!(result.await.unwrap().is_err());
            }
            held.await.unwrap();
            drop(mux);
        };
        let (outcome, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(dispatch, retire)
        })
        .await
        .expect("retired consent reached the native role exchange");
        assert!(outcome.is_err());
    }
}

/// Answer the next request as an idle daemon would, and return it.
async fn answer(mux: &mut yamux::Connection<impl AsyncRead + AsyncWrite + Unpin>) -> Operation {
    let stream = poll_fn(|cx| mux.poll_next_inbound(cx)).await;
    let mut stream = stream.unwrap().unwrap().compat();
    let reply = async {
        let mut header = [0; wire::HEADER_LEN];
        stream.read_exact(&mut header).await.unwrap();
        let length = wire::frame_payload_len(&header, wire::Kind::Request, crate::MAX_ACK).unwrap();
        let mut body = vec![0; length];
        stream.read_exact(&mut body).await.unwrap();
        let Operation::Client { request, .. } = wire::decode_request(&body).unwrap().operation
        else {
            panic!("expected a request of the attachment");
        };
        let payload = match &*request {
            Operation::Roles {
                request: RoleRequest::Activity { .. },
            } => Payload::Roles(RoleResponse::Activity {}),
            Operation::Roles { .. } => Payload::Roles(RoleResponse::Snapshot {
                revision: 1,
                grants: Vec::new(),
                approvals: Vec::new(),
                join_approvals: Vec::new(),
            }),
            Operation::ClientActivate { .. } => {
                Payload::Control(serde_json::json!({"activated": true}))
            }
            other => panic!("unexpected request: {other:?}"),
        };
        let response = Response {
            version: PROTOCOL_VERSION,
            ok: true,
            result: Some(payload),
            error: None,
            failure: None,
        };
        let mut codec = wire::Codec::new();
        let mut frame = Vec::new();
        let body = codec.encode_response(&response).unwrap();
        wire::write_frame(&mut frame, wire::Kind::Response, body).unwrap();
        stream.write_all(&frame).await.unwrap();
        stream.flush().await.unwrap();
        *request
    };
    tokio::select! {
        request = reply => request,
        _ = poll_fn(|cx| mux.poll_next_inbound(cx)) => panic!("unexpected stream"),
    }
}

#[tokio::test]
async fn agents_hear_whether_widgets_run_here_whenever_that_changes() {
    let (client_io, server_io) = tokio::io::duplex(crate::MAX_ACK);
    let (opens, requests) = mpsc::channel(1);
    let mux = yamux::Connection::new(client_io.compat(), Default::default(), yamux::Mode::Client);
    let mut daemon =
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
    let (updates, mut approvals) = mpsc::channel(1);
    let (_decisions, decided) = mpsc::channel(1);
    let (widgets, support) = watch::channel(true);
    let watching = async {
        let mut lifetime = open_stream(&opens).await.unwrap().compat();
        observe(&mut client, &mut lifetime, &updates, decided, support).await
    };
    let heard = async {
        for _ in 0..2 {
            assert!(matches!(answer(&mut daemon).await, Operation::Roles { .. }));
        }
        let mut heard = Vec::new();
        for next in [Some(false), None] {
            let request = answer(&mut daemon).await;
            let Operation::ClientActivate { widgets: said, .. } = request else {
                panic!("expected a widget report, got {request:?}");
            };
            heard.push(said);
            if let Some(next) = next {
                widgets.send_replace(next);
            }
        }
        heard
    };
    let heard = timeout(Duration::from_secs(5), async {
        tokio::select! {
            heard = heard => heard,
            result = watching => panic!("the watch ended: {result:?}"),
            result = drive_mux(mux, requests) => panic!("client transport ended: {result:?}"),
        }
    })
    .await
    .expect("no report");
    assert_eq!(heard, [true, false]);
    assert!(approvals.try_recv().is_ok());
}
