//! Seed inline illustrations through a registered user endpoint in the isolated Markdown fixture.
use anyhow::{Context, Result, bail, ensure};
use bkpr_client::{
    channel_files::{Source, TransferClient, UploadMetadata},
    transport::{Endpoint, RegisteredClient},
};
use bkpr_protocol::{
    Operation, Payload,
    channels::{
        AttachmentMediaType, AttachmentUpload, ChannelPost, ChannelRequest, ChannelResponse,
    },
};
use std::{env, fmt::Write as _, fs, path::Path};
use tokio_util::sync::CancellationToken;

fn request(endpoint: &Endpoint, request: ChannelRequest) -> Result<ChannelResponse> {
    match endpoint.checked_payload(Operation::Channels { request })? {
        Payload::Channels(response) => Ok(response),
        _ => bail!("expected a channel reply"),
    }
}

fn seed(endpoint: &Endpoint, workspace: String, images: &[String]) -> Result<serde_json::Value> {
    let ChannelResponse::Listed { channels, .. } = request(
        endpoint,
        ChannelRequest::List {
            workspace_id: workspace,
            after: None,
            limit: 8,
        },
    )?
    else {
        bail!("expected channel list");
    };
    let channel = channels
        .into_iter()
        .find(|channel| channel.name == "#desk")
        .context("missing fixture desk")?
        .id;
    let mut attachments = Vec::with_capacity(images.len());
    let mut text = String::from("Before illustration.\n\n");
    for (index, path) in images.iter().enumerate() {
        let attachment = if index == 0 {
            let ChannelResponse::AttachmentUploaded { attachment, .. } = request(
                endpoint,
                ChannelRequest::UploadAttachment {
                    channel_id: channel.clone(),
                    upload: AttachmentUpload {
                        media_type: AttachmentMediaType::Png,
                        alt_text: Some("Inline legacy illustration".into()),
                        bytes: fs::read(path)?,
                    },
                },
            )?
            else {
                bail!("expected uploaded attachment");
            };
            attachment
        } else {
            TransferClient::User(endpoint).upload(
                &channel,
                "markdown-inline-file",
                &mut Source::open(Path::new(path))?,
                UploadMetadata {
                    display_name: "Inline file illustration.png",
                    media_type: "image/png",
                    alt_text: None,
                },
                &CancellationToken::new(),
                |_| {},
            )?
        };
        write!(
            text,
            "![Illustration {} 界](attachment:{})\n\n",
            index + 1,
            attachment.id.as_ref()
        )?;
        attachments.push(attachment.id);
    }
    text.push_str("After illustration, before attachment cards.\n\nIllustration complete.");
    request(
        endpoint,
        ChannelRequest::Post {
            channel_id: channel,
            post: ChannelPost {
                attachment_spans: Vec::new(),
                idempotency_key: "markdown-inline-image".into(),
                text: text.clone(),
                intent: Default::default(),
                mentions: Vec::new(),
                reply_to: None,
                attachments,
                mention_spans: Vec::new(),
                source: None,
                acknowledge_reply: false,
                questions: Vec::new(),
            },
        },
    )?;
    Ok(serde_json::json!({"body":text, "syntax_profile":syntax_profile()}))
}

fn main() -> Result<()> {
    let arguments: Vec<_> = env::args().skip(1).collect();
    ensure!(
        arguments.len() == 4,
        "usage: markdown_fixture SESSION_SOCKET WORKSPACE PNG PNG"
    );
    let mut client = RegisteredClient::register(Path::new(&arguments[0]))?;
    ensure!(
        client.info().name == "markdown",
        "refusing a non-fixture session"
    );
    client.activate_once(false)?;
    let result = seed(client.endpoint(), arguments[1].clone(), &arguments[2..]);
    let detached = client.detach();
    let receipt = result?;
    detached?;
    println!("{}", serde_json::to_string(&receipt)?);
    Ok(())
}

fn syntax_profile() -> serde_json::Value {
    use bkpr_tui_framework::markdown::{Document, Layout};
    use std::{hint::black_box, time::Instant};
    let body = "fn value() -> u32 {\n    // representative code\n    let label = \"Café 界\";\n    42\n}\n".repeat(24);
    let source = format!("```rust\n{body}```");
    let sample = |highlight| {
        let start = Instant::now();
        let document = if highlight {
            Document::parse_highlighted(black_box(&source))
        } else {
            Document::parse(black_box(&source))
        };
        let mut layout = Layout::default();
        document.layout(40, &mut layout);
        black_box(layout.len());
        start.elapsed().as_micros()
    };
    let cold_us = sample(true);
    let warm_us: Vec<_> = (0..8).map(|_| sample(true)).collect();
    serde_json::json!({
        "endpoint":"parse and 40-column layout, not physical presentation",
        "source_bytes":source.len(), "cold_us":cold_us, "warm_us":warm_us, "inert_us":sample(false),
    })
}
