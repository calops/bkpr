use super::*;
use bkpr_protocol::ClientAuthority;
use std::{
    future::poll_fn,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio_util::compat::TokioAsyncReadCompatExt as _;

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
