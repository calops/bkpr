//! Seed one verified file attachment and post through a registered user session endpoint.
//!
//! Usage: `channel_file_fixture SESSION_SOCKET SESSION_NAME WORKSPACE SOURCE DISPLAY_NAME MIME TEXT [--inline-image]`
//!
//! Prints one JSON record with the committed attachment descriptor. It never retries
//! an ambiguous upload receipt and detaches its own registration before exiting.
use anyhow::{Context, Result, bail, ensure};
use bkpr_client::{
    channel_files::{Source, TransferClient, UploadMetadata},
    transport::RegisteredClient,
};
use bkpr_protocol::{
    Operation, Payload,
    channels::{ChannelPost, ChannelRequest, ChannelResponse},
};
use std::{env, path::Path, time::SystemTime};
use tokio_util::sync::CancellationToken;

fn channel_request(
    endpoint: &bkpr_client::transport::Endpoint,
    request: ChannelRequest,
) -> Result<ChannelResponse> {
    match endpoint.checked_payload(Operation::Channels { request })? {
        Payload::Channels(response) => Ok(response),
        _ => bail!("expected a channel reply"),
    }
}

fn main() -> Result<()> {
    let arguments: Vec<_> = env::args().skip(1).collect();
    let inline = arguments
        .get(7)
        .is_some_and(|flag| flag == "--inline-image");
    ensure!(
        arguments.len() == 7 || arguments.len() == 8 && inline,
        "usage: channel_file_fixture SESSION_SOCKET SESSION_NAME WORKSPACE SOURCE DISPLAY_NAME MIME TEXT [--inline-image]"
    );
    let socket = Path::new(&arguments[0]);
    let session_name = arguments[1].as_str();
    let workspace = arguments[2].clone();
    let source_path = Path::new(&arguments[3]);
    let display_name = &arguments[4];
    let mime = &arguments[5];
    let text = &arguments[6];

    let mut client = RegisteredClient::register(socket)?;
    ensure!(
        client.info().name == session_name,
        "refusing a different fixture session"
    );
    client.activate_once(false)?;
    let result = seed(
        client.endpoint(),
        &workspace,
        source_path,
        display_name,
        mime,
        text,
        inline,
    );
    let detached = client.detach();
    let receipt = result?;
    detached?;
    println!("{}", serde_json::to_string(&receipt)?);
    Ok(())
}

fn seed(
    endpoint: &bkpr_client::transport::Endpoint,
    workspace: &str,
    source_path: &Path,
    display_name: &str,
    mime: &str,
    text: &str,
    inline: bool,
) -> Result<serde_json::Value> {
    let ChannelResponse::Listed { channels, .. } = channel_request(
        endpoint,
        ChannelRequest::List {
            workspace_id: workspace.into(),
            after: None,
            limit: 32,
        },
    )?
    else {
        bail!("expected channel list");
    };
    let channel = channels
        .into_iter()
        .find(|channel| channel.name == "#desk")
        .context("missing fixture #desk channel")?
        .id;
    let stamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .context("system clock before epoch")?
        .as_nanos();
    let key = format!("fixture-file-{stamp}-{}", std::process::id());
    let mut source = Source::open(source_path)?;
    let cancel = CancellationToken::new();
    let attachment = TransferClient::User(endpoint).upload(
        &channel,
        &key,
        &mut source,
        UploadMetadata {
            display_name,
            media_type: mime,
            alt_text: None,
        },
        &cancel,
        |_| {},
    )?;
    let text = if inline {
        format!(
            "{text}\n\n![Fixture illustration](attachment:{})",
            attachment.id.as_ref()
        )
    } else {
        text.into()
    };
    let post_key = format!("fixture-post-{stamp}-{}", std::process::id());
    let response = channel_request(
        endpoint,
        ChannelRequest::Post {
            channel_id: channel.clone(),
            post: ChannelPost {
                idempotency_key: post_key,
                text,
                intent: Default::default(),
                mentions: Vec::new(),
                reply_to: None,
                attachments: vec![attachment.id.clone()],
                mention_spans: Vec::new(),
                source: None,
                acknowledge_reply: false,
            },
        },
    )?;
    let file = attachment
        .file
        .as_ref()
        .context("upload omitted file metadata")?;
    Ok(serde_json::json!({
        "channel_id": channel,
        "attachment": attachment,
        "file": file,
        "post": response,
    }))
}
