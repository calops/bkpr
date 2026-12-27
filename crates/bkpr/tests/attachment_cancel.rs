use anyhow::Result;
use bkpr_protocol::{
    AgentRequest, Operation, PROTOCOL_VERSION, Payload, Response, bulk,
    channels::{
        AttachmentDescriptor, AttachmentFile, AttachmentId, AttachmentMediaType, ChannelRequest,
        ChannelResponse,
    },
    wire::{self, Codec, Kind},
};
use serde_json::{Value, json};
use std::{
    io::{self, BufRead, BufReader, Write},
    os::{
        fd::OwnedFd,
        unix::net::{UnixListener, UnixStream},
    },
    process::{Child, Command, Stdio},
    time::Duration,
};

struct Mcp(Child);
impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn exchange(listener: &UnixListener, reply: Payload) -> Result<(UnixStream, Operation)> {
    let (mut stream, _) = listener.accept()?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let bytes = wire::read_frame(&mut stream, Kind::Request, wire::MAX_REQUEST)?;
    let request = wire::decode_request(&bytes)?.operation;
    respond(&mut stream, reply)?;
    Ok((stream, request))
}

fn respond(stream: &mut UnixStream, reply: Payload) -> Result<()> {
    let mut codec = Codec::new();
    wire::write_frame(
        stream,
        Kind::Response,
        codec.encode_response(&Response {
            version: PROTOCOL_VERSION,
            ok: true,
            result: Some(reply),
            error: None,
            failure: None,
        })?,
    )
}

fn send(mcp: &mut BufReader<UnixStream>, message: Value) -> Result<()> {
    serde_json::to_writer(mcp.get_mut(), &message)?;
    mcp.get_mut().write_all(b"\n")?;
    Ok(())
}

fn next(mcp: &mut BufReader<UnixStream>) -> Result<Value> {
    let mut line = String::new();
    mcp.read_line(&mut line)?;
    Ok(serde_json::from_str(&line)?)
}

#[test]
fn mcp_returns_committed_attachment_and_generated_key_after_cancellation() -> Result<()> {
    committed_after_cancel("pi")
}

#[test]
fn agy_preserves_the_original_binding_and_receipt_after_cancellation() -> Result<()> {
    committed_after_cancel("agy")
}

fn committed_after_cancel(harness: &str) -> Result<()> {
    let root = tempfile::tempdir_in("/tmp")?;
    let socket = root.path().join("agent.sock");
    let source = root.path().join("source.txt");
    std::fs::write(&source, b"abc")?;
    let server = UnixListener::bind(&socket)?;
    socket2::SockRef::from(&server).set_read_timeout(Some(Duration::from_secs(5)))?;
    let (client, child) = UnixStream::pair()?;
    client.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut mcp = BufReader::new(client);
    let executable = env!("CARGO_BIN_EXE_bkpr");
    let _process = Mcp(Command::new(executable)
        .args(["capture", "mcp", "--harness", harness])
        .env_clear()
        .env("HOME", root.path())
        .env("BKPR_CAPTURE_PROGRAM", executable)
        .env("BKPR_CAPTURE_LAUNCH_ID", "launch")
        .env("BKPR_CAPTURE_TOKEN", "fixture-private")
        .env("BKPR_CAPTURE_HARNESS", harness)
        .env("BKPR_PANE_ID", "pane")
        .env("BKPR_SOCKET", &socket)
        .stdin(Stdio::from(OwnedFd::from(child.try_clone()?)))
        .stdout(Stdio::from(OwnedFd::from(child)))
        .spawn()?);
    let root_id = "713d7a42-6019-4e31-8203-6cd0ade85b4c";
    let conversation = json!({"id":root_id,"generation":1,"source":"agy_mcp"});
    let context = json!({"harness":harness,"active":true,"launch_id":"launch"});
    let identity =
        json!({"harness":harness,"attached":true,"launch_id":"launch","notification_ready":true});
    let initial = if harness == "agy" {
        &context
    } else {
        &identity
    };
    if harness == "agy" {
        // Asks whether a client can show widgets.
        exchange(&server, Payload::Control(identity.clone()))?;
    }
    exchange(&server, Payload::Control(initial.clone()))?;
    send(
        &mut mcp,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize"}),
    )?;
    if harness == "agy" {
        exchange(&server, Payload::Control(context.clone()))?;
    }
    assert_eq!(next(&mut mcp)?["id"], 1);
    send(
        &mut mcp,
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
    )?;
    send(
        &mut mcp,
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"channel_upload","arguments":{"channel_id":"channel","path":source},"_meta":{"antigravity.google/root_conversation_id":root_id}}}),
    )?;
    if harness == "agy" {
        exchange(&server, Payload::Control(context))?;
        let (_, bind) = exchange(
            &server,
            Payload::Control(json!({"accepted":true,"binding":{"conversation":conversation}})),
        )?;
        assert!(
            matches!(bind, Operation::HarnessEvent { event: bkpr_protocol::CaptureEvent::Bind {conversation_id, ..}, .. } if conversation_id == root_id)
        );
    }
    exchange(&server, Payload::Control(identity))?;
    let (mut upload, request) = exchange(&server, bulk::Admission::Ready.into_payload())?;
    let Operation::Agent { request, guard, .. } = request else {
        panic!("expected launch-scoped file request")
    };
    if harness == "agy" {
        let guard = guard.expect("must preserve the AGY root and binding generation");
        assert_eq!(serde_json::to_value(guard.conversation)?, conversation);
        assert_eq!(guard.context_id, root_id);
    }
    let AgentRequest::Channels { request } = request else {
        panic!("expected a channel operation")
    };
    let ChannelRequest::BeginFile { key, spec, .. } = *request else {
        panic!("expected upload admission")
    };
    let digest = bulk::receive(&mut upload, &mut io::sink(), 3)?;
    send(
        &mut mcp,
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":2}}),
    )?;
    send(&mut mcp, json!({"jsonrpc":"2.0","id":3,"method":"ping"}))?;
    assert_eq!(
        next(&mut mcp)?["id"],
        3,
        "the MCP reader must consume cancellation before the receipt"
    );
    let attachment = AttachmentDescriptor {
        id: AttachmentId("published".into()),
        byte_len: 3,
        media_type: AttachmentMediaType::File,
        alt_text: None,
        file: Some(AttachmentFile {
            session_id: "session".into(),
            host_path: root.path().join("snapshot"),
            display_name: spec.display_name,
            mime_type: spec.mime_type,
            sha256: format!("{:x}", sha2::digest::Output::<sha2::Sha256>::from(digest)),
            download_only: false,
        }),
    };
    respond(
        &mut upload,
        Payload::Channels(ChannelResponse::AttachmentResolved { attachment }),
    )?;
    let result = next(&mut mcp)?;
    assert_eq!(result["result"]["isError"], false);
    let receipt = &result["result"]["structuredContent"];
    assert_eq!(receipt["attachment"]["id"], "published");
    assert_eq!(receipt["transfer_key"], key);
    Ok(())
}
