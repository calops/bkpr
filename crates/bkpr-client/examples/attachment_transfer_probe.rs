//! Product probe for the isolated attachment-transfer fixture. Stdout is one JSON record.
use anyhow::{Context, Result, bail, ensure};
use bkpr_client::{
    channel_files::{Source, TransferClient, UploadMetadata},
    remote::{RemoteSession, RemoteTarget},
    transport::{Endpoint, RegisteredClient, outcome_unknown},
};
use bkpr_protocol::{
    AttachResult, Frame, Operation, PaneRequest, Payload, RegistryResult, SOURCES_SCENE_ENCODING,
    Size, ViewSpec,
    bulk::Admission,
    channels::{AttachmentDescriptor, ChannelId, ChannelPost, ChannelRequest, ChannelResponse},
};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    env,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const READY: &str = "BKPR-BENCH-READY";
const PANE_DEADLINE: Duration = Duration::from_secs(5);
const SAMPLE_GAP: Duration = Duration::from_millis(25);
const MIME_TYPE: &str = "application/octet-stream";
const ALT_TEXT: &str = "Isolated attachment transfer fixture";
const POST_TEXT: &str = "Attachment transfer fixture";
const DESTINATION_SENTINEL: &[u8] = b"existing destination: do not clobber\n";
const REMOTE_PATH_SENTINEL: &[u8] = b"client-only exact-path trap\n";

#[derive(Default, Serialize)]
struct Report {
    outcome: &'static str,
    error: Option<String>,
    transport: &'static str,
    byte_len: u64,
    elapsed_ns: u64,
    stage_ns: BTreeMap<&'static str, u64>,
    checks: BTreeMap<&'static str, Value>,
    transfers: BTreeMap<&'static str, TransferOutcome>,
    latency: BTreeMap<&'static str, Latency>,
}

impl Report {
    fn timed<T>(&mut self, name: &'static str, operation: impl FnOnce() -> T) -> T {
        let start = Instant::now();
        let result = operation();
        self.stage_ns.insert(name, nanos(start.elapsed()));
        result
    }
}

fn main() -> ExitCode {
    let mut report = Report::default();
    let start = Instant::now();
    let result = run(&mut report);
    report.elapsed_ns = nanos(start.elapsed());
    report.outcome = if result.is_ok() { "ok" } else { "error" };
    report.error = result.err().map(|error| format!("{error:#}"));
    let mut stdout = io::stdout().lock();
    if let Err(error) = serde_json::to_writer(&mut stdout, &report) {
        eprintln!("writing attachment probe JSON: {error}");
        return ExitCode::FAILURE;
    }
    if let Err(error) = writeln!(stdout).and_then(|()| stdout.flush()) {
        eprintln!("flushing attachment probe JSON: {error}");
        return ExitCode::FAILURE;
    }
    if report.error.is_none() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

struct Fixture {
    host: String,
    session: String,
    source: PathBuf,
    destination: PathBuf,
    size: u64,
    shaped: bool,
}

impl Fixture {
    fn from_env() -> Result<Self> {
        let host = env::var("BKPR_BENCH_HOST").context("BKPR_BENCH_HOST must be set")?;
        let topology = env::var("BKPR_BENCH_TOPOLOGY").context("reading fixture topology")?;
        ensure!(
            matches!(
                (host.as_str(), topology.as_str()),
                ("", "local") | ("benchhost", "ssh-clear" | "ssh-shaped")
            ),
            "not an isolated fixture route"
        );
        let session = env::var("BKPR_BENCH_SESSION").context("reading fixture session name")?;
        let source = env_path("BKPR_BENCH_SOURCE")?;
        let destination = env_path("BKPR_BENCH_DESTINATION")?;
        let size = env::var("BKPR_BENCH_SIZE")?
            .parse()
            .context("reading fixture byte count")?;
        Ok(Self {
            host,
            session,
            source,
            destination,
            size,
            shaped: topology == "ssh-shaped",
        })
    }

    fn connect(&self) -> Result<Connection> {
        if self.host.is_empty() {
            let socket = env_path("BKPR_BENCH_SOCKET")?;
            let daemon_socket = env_path("BKPR_BENCH_DAEMON_SOCKET")?;
            ensure!(
                socket != daemon_socket
                    && fs::symlink_metadata(&socket)?.file_type().is_socket()
                    && fs::symlink_metadata(&daemon_socket)?
                        .file_type()
                        .is_socket(),
                "expected distinct isolated session and daemon sockets"
            );
            let mut client = RegisteredClient::register(&socket)?;
            ensure!(client.info().name == self.session, "wrong fixture session");
            client.activate_once(false)?;
            Ok(Connection::Local(client))
        } else {
            let client = RemoteSession::connect(RemoteTarget {
                destination: self.host.clone(),
                session_name: self.session.clone(),
                helper: Some(env_path("BKPR_BENCH_REMOTE_BKPR")?),
                ssh_config: Some(env_path("BKPR_BENCH_SSH_CONFIG")?),
                forward_agent: false,
                detach_others: false,
            })?;
            ensure!(
                client.info().name == self.session,
                "wrong remote fixture session"
            );
            Ok(Connection::Remote(client))
        }
    }
}

fn env_path(name: &str) -> Result<PathBuf> {
    let path = PathBuf::from(env::var_os(name).with_context(|| format!("{name} must be set"))?);
    ensure!(
        path.is_absolute(),
        "{name} must be an absolute fixture path"
    );
    Ok(path)
}

enum Connection {
    Local(RegisteredClient),
    Remote(RemoteSession),
}

impl Connection {
    fn endpoint(&self) -> Endpoint {
        match self {
            Self::Local(client) => client.endpoint().clone(),
            Self::Remote(session) => session.endpoint(),
        }
    }

    fn disconnect(&mut self) -> Result<()> {
        match self {
            Self::Local(client) => client.detach(),
            Self::Remote(session) => session.disconnect(),
        }
    }
}

fn run(report: &mut Report) -> Result<()> {
    let fixture = Fixture::from_env()?;
    report.transport = if fixture.host.is_empty() {
        "local"
    } else {
        "ssh"
    };
    report.byte_len = fixture.size;
    report.checks.insert(
        "latency_endpoint",
        json!("native pane input to visible pane scene (not physical display)"),
    );
    report
        .checks
        .insert("latency_sample_gap_ns", json!(nanos(SAMPLE_GAP)));
    report.checks.insert(
        "payload_progress_sources",
        json!({"upload": "source bytes read", "download": "private staged file length"}),
    );
    let mut connection = report.timed("connect", || fixture.connect())?;
    let endpoint = connection.endpoint();
    let result = run_connected(&fixture, &endpoint, report);
    let disconnected = report.timed("disconnect", || connection.disconnect());
    result.and(disconnected.context("disconnecting isolated attachment"))
}

fn run_connected(fixture: &Fixture, endpoint: &Endpoint, report: &mut Report) -> Result<()> {
    let (pane_id, workspace_id) = report.timed("locate_fixture", || fixture_pane(endpoint))?;
    let channels = report.timed("list_channels", || {
        fixture_channels(endpoint, &workspace_id)
    })?;
    let mut pane = report.timed("attach_pane", || VisiblePane::attach(endpoint, pane_id))?;
    let result = exercise(fixture, endpoint, &channels, &mut pane, report);
    let detached = report.timed("detach_pane", || pane.detach(endpoint));
    result.and(detached.context("detaching native probe view"))
}

fn fixture_pane(endpoint: &Endpoint) -> Result<(String, String)> {
    let pane = env::var("BKPR_BENCH_PANE").ok().filter(|id| !id.is_empty());
    let workspace = env::var("BKPR_BENCH_WORKSPACE")
        .ok()
        .filter(|id| !id.is_empty());
    if let (Some(pane), Some(workspace)) = (&pane, &workspace) {
        return Ok((pane.clone(), workspace.clone()));
    }
    let result: RegistryResult = serde_json::from_value(endpoint.checked(Operation::Inspect)?)?;
    let mut candidates = result.registry.panes.into_iter().filter_map(|candidate| {
        let owner = candidate.workspace_id?;
        (pane.as_ref().is_none_or(|id| *id == candidate.id)
            && workspace.as_ref().is_none_or(|id| *id == owner))
        .then_some((candidate.id, owner))
    });
    let selected = candidates.next().context("fixture pane was not found")?;
    ensure!(candidates.next().is_none(), "fixture pane is ambiguous");
    Ok(selected)
}

fn channel_request(endpoint: &Endpoint, request: ChannelRequest) -> Result<ChannelResponse> {
    let Payload::Channels(response) = endpoint.checked_payload(Operation::Channels { request })?
    else {
        bail!("fixture expected a typed channel reply");
    };
    Ok(response)
}

struct FixtureChannels {
    desk: ChannelId,
    team: ChannelId,
}

fn fixture_channels(endpoint: &Endpoint, workspace_id: &str) -> Result<FixtureChannels> {
    let mut after = None;
    let (mut desk, mut team) = (None, None);
    loop {
        let ChannelResponse::Listed {
            channels,
            next_after,
        } = channel_request(
            endpoint,
            ChannelRequest::List {
                workspace_id: workspace_id.into(),
                after,
                limit: 64,
            },
        )?
        else {
            bail!("channel list returned an unexpected reply");
        };
        for channel in channels {
            match channel.name.as_str() {
                "#desk" => desk = Some(channel.id),
                "#team" => team = Some(channel.id),
                _ => {}
            }
        }
        if desk.is_some() && team.is_some() {
            break;
        }
        let Some(next_after) = next_after else {
            break;
        };
        after = Some(next_after);
    }
    Ok(FixtureChannels {
        desk: desk.context("fixture workspace has no #desk channel")?,
        team: team.context("fixture workspace has no #team channel")?,
    })
}

fn exercise(
    fixture: &Fixture,
    endpoint: &Endpoint,
    channels: &FixtureChannels,
    pane: &mut VisiblePane,
    report: &mut Report,
) -> Result<()> {
    report.timed("pane_ready", || pane.wait_for(endpoint, READY))?;
    let idle = report.timed("pane_idle_sample", || {
        (0..12)
            .map(|_| {
                let sample = pane.sample(endpoint)?;
                Ok(nanos(sample.seen.duration_since(sample.sent)))
            })
            .collect::<Result<Vec<_>>>()
    })?;
    report
        .checks
        .insert("idle_input_to_visible_ns", json!(idle));

    let cancel = CancellationToken::new();
    let client = TransferClient::User(endpoint);
    let channel = &channels.desk;
    let upload_key = Uuid::new_v4().to_string();
    let display_name = fixture
        .source
        .file_name()
        .and_then(|name| name.to_str())
        .context("fixture source file name is not UTF-8")?;
    let (source_len, source_hash) = report.timed("hash_source", || hash_file(&fixture.source))?;
    ensure!(source_len == fixture.size, "fixture source size changed");
    report.checks.insert("source_sha256", json!(source_hash));
    let mut source = report.timed("open_source", || Source::open(&fixture.source))?;
    let missing = report.timed("status_before_upload", || {
        client.status(channel, &upload_key, &cancel)
    })?;
    ensure!(missing.is_none(), "fresh fixture upload key already exists");
    report
        .checks
        .insert("status_before_upload", json!("missing"));

    let upload_progress = AtomicU64::new(0);
    let uploaded = measured_transfer(
        pane,
        endpoint,
        report,
        fixture,
        "upload",
        || Ok(Some(upload_progress.load(Ordering::Relaxed))),
        || {
            client.upload(
                channel,
                &upload_key,
                &mut source,
                UploadMetadata {
                    display_name,
                    media_type: MIME_TYPE,
                    alt_text: Some(ALT_TEXT),
                },
                &cancel,
                |bytes| upload_progress.store(bytes, Ordering::Relaxed),
            )
        },
    );
    let upload_progress = upload_progress.load(Ordering::Relaxed);
    report.checks.insert(
        "last_upload_progress_bytes",
        json!((upload_progress > 0).then_some(upload_progress)),
    );
    let uploaded = uploaded.context("uploading fixture attachment")?;
    let file = uploaded
        .file
        .as_ref()
        .context("upload omitted file metadata")?;
    ensure!(
        u64::from(uploaded.byte_len) == source_len
            && file.sha256 == source_hash
            && file.display_name == display_name
            && file.mime_type == MIME_TYPE
            && !file.download_only
            && uploaded.alt_text.as_deref() == Some(ALT_TEXT),
        "upload descriptor does not match exact source content and metadata"
    );
    report.checks.insert("attachment_id", json!(uploaded.id));
    report
        .checks
        .insert("descriptor_sha256", json!(file.sha256));
    let status = report.timed("status_after_upload", || {
        client.status(channel, &upload_key, &cancel)
    })?;
    ensure!(
        status.as_ref() == Some(&uploaded),
        "explicit upload status differs from committed receipt"
    );
    report
        .checks
        .insert("status_after_upload", json!("committed"));
    post_and_read(endpoint, channel, &uploaded, report)?;
    if fixture.host.is_empty() {
        let status = report.timed("wrong_session", || {
            verify_wrong_session(fixture, channel, &upload_key, &uploaded)
        })?;
        report.checks.insert(
            "wrong_session",
            json!({"status": status, "resolve": "denied"}),
        );
    }

    let destination = &fixture.destination;
    let wrong_channel = report.timed("download_wrong_channel", || {
        client.download(&channels.team, &uploaded.id, destination, false, &cancel)
    });
    ensure!(
        wrong_channel.is_err_and(|error| !outcome_unknown(&error)),
        "wrong-channel download did not return a known rejection"
    );
    ensure!(
        fs::symlink_metadata(destination)
            .is_err_and(|error| error.kind() == io::ErrorKind::NotFound),
        "wrong-channel download created a destination"
    );
    report
        .checks
        .insert("download_wrong_channel", json!("denied_without_output"));

    create_sentinel(destination, DESTINATION_SENTINEL)?;
    let collision = report.timed("download_no_clobber", || {
        client.download(channel, &uploaded.id, destination, false, &cancel)
    });
    ensure!(
        collision.is_err_and(|error| !outcome_unknown(&error)
            && error
                .downcast_ref::<io::Error>()
                .is_some_and(|error| error.kind() == io::ErrorKind::AlreadyExists)),
        "download did not reject the occupied destination with a known outcome"
    );
    verify_sentinel(destination, DESTINATION_SENTINEL)?;
    report
        .checks
        .insert("download_no_clobber", json!("sentinel_preserved"));
    fs::remove_file(destination)?;

    let parent = destination
        .parent()
        .context("fixture download destination has no parent")?;
    let downloaded = measured_transfer(
        pane,
        endpoint,
        report,
        fixture,
        "download",
        || staged_download_bytes(parent),
        || client.download(channel, &uploaded.id, destination, false, &cancel),
    )
    .context("downloading fixture attachment")?;
    ensure!(
        downloaded == uploaded,
        "download resolved a different attachment"
    );
    let (download_len, downloaded_hash) =
        report.timed("hash_destination", || hash_file(destination))?;
    ensure!(
        download_len == source_len && downloaded_hash == source_hash,
        "download changed fixture bytes"
    );
    report
        .checks
        .insert("destination_sha256", json!(downloaded_hash));

    let remote = !fixture.host.is_empty();
    let cache = tempfile::Builder::new()
        .prefix("attachment-open-")
        .tempdir()?;
    verify_open(
        &client,
        channels,
        &uploaded,
        &cache.path().join("files"),
        remote,
        &cancel,
        report,
    )?;
    let scratch = tempfile::Builder::new()
        .prefix("attachment-edges-")
        .tempdir()?;
    verify_interruption_and_digest(&client, endpoint, channel, scratch.path(), remote, report)?;
    verify_empty_file(&client, channel, scratch.path(), &cancel, report)
}

fn verify_wrong_session(
    fixture: &Fixture,
    channel: &ChannelId,
    key: &str,
    attachment: &AttachmentDescriptor,
) -> Result<&'static str> {
    let mut other = RegisteredClient::register(&env_path("BKPR_BENCH_OTHER_SOCKET")?)?;
    ensure!(
        other.info().name != fixture.session
            && attachment
                .file
                .as_ref()
                .is_some_and(|file| file.session_id != other.info().session_id),
        "expected unrelated session"
    );
    other.activate_once(false)?;
    // Inspect the backend's raw replies before the transfer client's session guard.
    let status = other.endpoint().checked_payload(Operation::Channels {
        request: ChannelRequest::FileStatus {
            channel_id: channel.clone(),
            key: key.into(),
        },
    });
    let resolve = other.endpoint().checked_payload(Operation::Channels {
        request: ChannelRequest::ResolveAttachment {
            channel_id: channel.clone(),
            attachment_id: attachment.id.clone(),
        },
    });
    other.detach()?;
    let status = match status {
        Ok(Payload::Control(value)) if Admission::parse(&value) == Some(Admission::Missing) => {
            "missing"
        }
        Err(error) if known_rejection(&error, "channel unavailable") => "denied",
        Err(error) => return Err(error).context("querying upload status from the other session"),
        Ok(_) => bail!("another session recovered a foreign upload status"),
    };
    match resolve {
        Err(error) if known_rejection(&error, "channel unavailable") => Ok(status),
        Err(error) => Err(error).context("resolving an attachment from the other session"),
        Ok(_) => bail!("another session resolved a foreign attachment"),
    }
}

fn known_rejection(error: &anyhow::Error, reason: &str) -> bool {
    !outcome_unknown(error) && error.root_cause().to_string() == reason
}

fn verify_interruption_and_digest(
    client: &TransferClient<'_>,
    endpoint: &Endpoint,
    channel: &ChannelId,
    scratch: &Path,
    remote: bool,
    report: &mut Report,
) -> Result<()> {
    const LENGTH: u64 = 256 * 1024;
    let path = scratch.join("small-source");
    File::create_new(&path)?.set_len(LENGTH)?;
    let mut source = Source::open(&path)?;
    let metadata = || UploadMetadata {
        display_name: "small-source",
        media_type: MIME_TYPE,
        alt_text: None,
    };
    let key = Uuid::new_v4().to_string();
    let interrupted = CancellationToken::new();
    let cancel = CancellationToken::new();
    let mut cancelled_at = None;
    let mut second = Source::open(&path)?;
    let second_key = Uuid::new_v4().to_string();
    let mut concurrent = None;
    let stopped = report.timed("interrupt_upload", || {
        client.upload(
            channel,
            &key,
            &mut source,
            metadata(),
            &interrupted,
            |bytes| {
                if bytes > 64 * 1024 && cancelled_at.is_none() {
                    cancelled_at = Some(bytes);
                    concurrent = Some(client.upload(
                        channel,
                        &second_key,
                        &mut second,
                        metadata(),
                        &cancel,
                        |_| {},
                    ));
                    interrupted.cancel();
                }
            },
        )
    });
    ensure!(
        interrupted.is_cancelled()
            && cancelled_at.is_some_and(|bytes| bytes < LENGTH)
            && stopped.is_err_and(|error| !outcome_unknown(&error)),
        "expected an interrupted upload after native bulk began and before its commit"
    );
    let concurrent = concurrent.context("concurrent transfer did not start")??;
    ensure!(
        client.status(channel, &second_key, &cancel)?.as_ref() == Some(&concurrent),
        "cancelling the first transfer lost the concurrent upload receipt"
    );
    report
        .checks
        .insert("concurrent_upload", json!("committed_during_first_upload"));
    report
        .checks
        .insert("interrupted_upload_progress_bytes", json!(cancelled_at));
    report.timed("interrupted_upload_status", || {
        wait_for_interrupted_upload_cleanup(endpoint, channel, &key)
    })?;
    report
        .checks
        .insert("interrupted_upload", json!("not_committed"));

    if remote {
        let key = Uuid::new_v4().to_string();
        let small = report.timed("upload_cache_digest_fixture", || {
            client.upload(channel, &key, &mut source, metadata(), &cancel, |_| {})
        })?;
        let cache = scratch.join("cache");
        let first = report.timed("open_cache_digest_fixture", || {
            client.open_path(channel, &small, Some(&cache), &cancel)
        })?;
        let first_path = first.path()?;
        ensure!(
            first_path.starts_with(&cache),
            "digest fixture Open escaped its cache"
        );
        OpenOptions::new()
            .write(true)
            .open(first_path)?
            .write_all(&[1])?;
        let (len, wrong) = hash_file(first_path)?;
        let (_, expected) = hash_file(&path)?;
        ensure!(
            len == LENGTH && wrong != expected,
            "expected a same-length cache digest mismatch"
        );
        ensure!(
            first.path().is_err(),
            "Open accepted a changed verified path"
        );
        let repaired = report.timed("open_repair_cache_digest", || {
            client.open_path(channel, &small, Some(&cache), &cancel)
        })?;
        let repaired = repaired.path()?;
        ensure!(
            repaired == first_path && hash_file(repaired)? == (LENGTH, expected),
            "Open reused a corrupt digest or failed to refresh its private cache"
        );
        report
            .checks
            .insert("corrupt_cache_digest", json!("rejected_and_replaced"));
    }
    Ok(())
}

fn wait_for_interrupted_upload_cleanup(
    endpoint: &Endpoint,
    channel: &ChannelId,
    key: &str,
) -> Result<()> {
    let start = Instant::now();
    loop {
        let status = endpoint.checked_payload(Operation::Channels {
            request: ChannelRequest::FileStatus {
                channel_id: channel.clone(),
                key: key.into(),
            },
        })?;
        let admission = match status {
            Payload::Control(value) => Admission::parse(&value),
            _ => None,
        };
        match admission {
            Some(Admission::Missing) => return Ok(()),
            Some(Admission::Active) => {
                ensure!(
                    start.elapsed() < PANE_DEADLINE,
                    "interrupted upload remained active"
                );
                thread::sleep(SAMPLE_GAP);
            }
            _ => bail!("interrupted upload was not discarded"),
        }
    }
}

fn verify_empty_file(
    client: &TransferClient<'_>,
    channel: &ChannelId,
    scratch: &Path,
    cancel: &CancellationToken,
    report: &mut Report,
) -> Result<()> {
    let source = scratch.join("empty-source");
    File::create_new(&source)?;
    let mut source = Source::open(&source)?;
    let key = Uuid::new_v4().to_string();
    let empty = report.timed("upload_empty", || {
        client.upload(
            channel,
            &key,
            &mut source,
            UploadMetadata {
                display_name: "empty-source",
                media_type: MIME_TYPE,
                alt_text: None,
            },
            cancel,
            |_| {},
        )
    })?;
    let destination = scratch.join("empty-destination");
    let downloaded = report.timed("download_empty", || {
        client.download(channel, &empty.id, &destination, false, cancel)
    })?;
    let (len, digest) = hash_file(&destination)?;
    ensure!(
        downloaded == empty
            && empty.byte_len == 0
            && len == 0
            && empty
                .file
                .as_ref()
                .is_some_and(|file| file.sha256 == digest),
        "zero-byte upload and download did not agree on the empty attachment"
    );
    report.checks.insert("empty_sha256", json!(digest));
    Ok(())
}

fn post_and_read(
    endpoint: &Endpoint,
    channel: &ChannelId,
    attachment: &AttachmentDescriptor,
    report: &mut Report,
) -> Result<()> {
    let ChannelResponse::Posted {
        channel_id,
        message,
        ..
    } = report.timed("post_attachment_id", || {
        channel_request(
            endpoint,
            ChannelRequest::PostUser {
                channel_id: channel.clone(),
                post: ChannelPost {
                    attachment_spans: Vec::new(),
                    idempotency_key: Uuid::new_v4().to_string(),
                    text: POST_TEXT.into(),
                    intent: Default::default(),
                    mentions: Vec::new(),
                    mention_spans: Vec::new(),
                    reply_to: None,
                    attachments: vec![attachment.id.clone()],
                    source: None,
                    acknowledge_reply: false,
                    questions: Vec::new(),
                },
                bindings: Vec::new(),
            },
        )
    })?
    else {
        bail!("post returned an unexpected reply");
    };
    ensure!(
        channel_id.as_ref() == Some(channel)
            && message.attachments.as_slice() == std::slice::from_ref(&attachment.id),
        "post receipt omitted the exact attachment ID or owning channel"
    );
    report.checks.insert("message_id", json!(message.id));
    let ChannelResponse::Message { message: read } = report.timed("read_post", || {
        channel_request(
            endpoint,
            ChannelRequest::Read {
                supports_attachment_spans: false,
                supports_events: false,
                supports_questions: false,
                channel_id: channel.clone(),
                message_id: message.id.clone(),
                supports_file_attachments: true,
            },
        )
    })?
    else {
        bail!("post read returned an unexpected reply");
    };
    ensure!(
        read.message == message
            && read.text == POST_TEXT
            && read.attachments.as_slice() == std::slice::from_ref(attachment),
        "post read differs from the exact committed attachment transaction"
    );
    Ok(())
}

fn verify_open(
    client: &TransferClient<'_>,
    channels: &FixtureChannels,
    attachment: &AttachmentDescriptor,
    cache: &Path,
    remote: bool,
    cancel: &CancellationToken,
    report: &mut Report,
) -> Result<()> {
    let channel = &channels.desk;
    let file = attachment
        .file
        .as_ref()
        .context("open requires file metadata")?;
    let poisoned = if remote {
        let poisoned = report.timed("prepare_remote_open", || {
            poison_remote_path(&file.host_path)
        })?;
        report.checks.insert(
            "remote_identical_path_poison",
            json!(if poisoned {
                "sentinel_created"
            } else {
                "not_run_shared_filesystem_namespace"
            }),
        );
        poisoned
    } else {
        false
    };
    let target = report.timed("open", || {
        client.open_path(channel, attachment, Some(cache), cancel)
    })?;
    let opened = target.path()?;
    if !remote {
        ensure!(
            opened == file.host_path && opened.is_file(),
            "local Open did not return the managed host path"
        );
        ensure!(
            !cache.try_exists()? || fs::read_dir(cache)?.next().is_none(),
            "local Open wrote a cache copy"
        );
        report.checks.insert(
            "managed_allocated_bytes",
            json!(opened.metadata()?.blocks() * 512),
        );
        report
            .checks
            .insert("open_mode", json!("managed_host_path_no_cache_copy"));
        return Ok(());
    }

    let client_host_inode = match fs::metadata(&file.host_path) {
        Ok(metadata) => Some((metadata.dev(), metadata.ino())),
        Err(error) if error.kind() == io::ErrorKind::NotFound && !poisoned => None,
        Err(error) => return Err(error).context("stat of remote host path on the client"),
    };
    let cache_inode = inode(opened)?;
    report.checks.insert(
        "cache_allocated_bytes",
        json!(opened.metadata()?.blocks() * 512),
    );
    ensure!(
        opened.starts_with(cache)
            && opened != file.host_path
            && client_host_inode != Some(cache_inode),
        "remote Open did not materialize a distinct client cache file"
    );
    let (len, digest) = report.timed("hash_open_cache", || hash_file(opened))?;
    ensure!(
        len == u64::from(attachment.byte_len) && digest == file.sha256,
        "remote Open cache changed fixture content"
    );
    let reopened = report.timed("open_cached", || {
        client.open_path(channel, attachment, Some(cache), cancel)
    })?;
    let reopened = reopened.path()?;
    ensure!(
        reopened == opened && inode(reopened)? == cache_inode,
        "remote second Open did not reuse the cache file"
    );
    report
        .checks
        .insert("open_mode", json!("distinct_client_cache_reused"));
    report.checks.insert("open_cache_sha256", json!(digest));
    let denied = report.timed("open_cached_wrong_channel", || {
        client.open_path(&channels.team, attachment, Some(cache), cancel)
    });
    match denied {
        Err(error) if known_rejection(&error, "channel attachment unavailable") => {}
        Err(error) => {
            return Err(error).context("opening a warm attachment through another channel");
        }
        Ok(_) => bail!("wrong-channel Open reused an authorized cache file"),
    }
    ensure!(
        inode(opened)? == cache_inode && hash_file(opened)? == (len, digest),
        "wrong-channel Open changed the original cache file"
    );
    report.checks.insert(
        "open_cached_wrong_channel",
        json!("denied_with_cache_preserved"),
    );
    if poisoned {
        verify_sentinel(&file.host_path, REMOTE_PATH_SENTINEL)?;
        report
            .checks
            .insert("remote_identical_path_poison", json!("sentinel_preserved"));
    }
    Ok(())
}

fn poison_remote_path(host_path: &Path) -> Result<bool> {
    let Some(root) = env::var_os("BKPR_BENCH_REMOTE_POISON_ROOT") else {
        return Ok(false);
    };
    let root = PathBuf::from(root);
    let relative = host_path
        .strip_prefix(&root)
        .context("remote attachment is outside the fixture's remapped state root")?;
    ensure!(
        root.is_absolute()
            && fs::canonicalize(&root)? == root
            && fs::read_dir(&root)?.next().is_none()
            && !relative.as_os_str().is_empty()
            && relative
                .components()
                .all(|part| matches!(part, std::path::Component::Normal(_))),
        "expected a new private client state mount containing the remote attachment path"
    );
    fs::create_dir_all(
        host_path
            .parent()
            .context("remote attachment has no parent")?,
    )?;
    create_sentinel(host_path, REMOTE_PATH_SENTINEL)?;
    Ok(true)
}

fn create_sentinel(path: &Path, bytes: &[u8]) -> Result<()> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?
        .write_all(bytes)?;
    Ok(())
}

fn verify_sentinel(path: &Path, expected: &[u8]) -> Result<()> {
    let mut file = File::open(path)?;
    let mut buffer = [0; 64];
    let contents = &mut buffer[..expected.len()];
    file.read_exact(contents)?;
    ensure!(
        contents == expected && file.read(&mut buffer[..1])? == 0,
        "probe operation modified a pre-existing sentinel"
    );
    Ok(())
}

fn hash_file(path: &Path) -> Result<(u64, String)> {
    let mut file =
        File::open(path).with_context(|| format!("opening {} to hash", path.display()))?;
    let mut bytes = [0; 64 * 1024];
    let mut hasher = Sha256::new();
    let mut len = 0;
    loop {
        let read = file.read(&mut bytes)?;
        if read == 0 {
            return Ok((len, format!("{:x}", hasher.finalize())));
        }
        len += read as u64;
        hasher.update(&bytes[..read]);
    }
}

fn inode(path: &Path) -> Result<(u64, u64)> {
    let metadata = fs::metadata(path)?;
    Ok((metadata.dev(), metadata.ino()))
}

fn staged_download_bytes(parent: &Path) -> Result<Option<u64>> {
    // Only this fixture writes attachment stages in the destination directory.
    let mut bytes = None;
    for entry in fs::read_dir(parent)? {
        let entry = entry?;
        if !entry
            .file_name()
            .as_encoded_bytes()
            .starts_with(b".bkpr-attachment-")
        {
            continue;
        }
        match fs::symlink_metadata(entry.path().join("payload")) {
            Ok(metadata) => {
                ensure!(
                    metadata.is_file() && bytes.is_none(),
                    "fixture expected one regular staged download"
                );
                bytes = Some(metadata.len());
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("stat of staged fixture download"),
        }
    }
    Ok(bytes)
}

struct VisiblePane {
    pane_id: String,
    view_id: String,
    frame_revision: u64,
    snapshot_revision: u64,
    event_sequence: u64,
    frame: Option<Frame>,
    sequence: u64,
    nonce: u32,
}

impl VisiblePane {
    fn attach(endpoint: &Endpoint, pane_id: String) -> Result<Self> {
        let attached: AttachResult =
            serde_json::from_value(endpoint.checked(Operation::Pane {
                pane_id: pane_id.clone(),
                request: PaneRequest::Attach {
                    spec: ViewSpec {
                        size: Size {
                            cols: 80,
                            rows: 24,
                            cell_width: 8,
                            cell_height: 16,
                        },
                        interactive: false,
                        visible: true,
                        input: true,
                        clipboard: false,
                        kitty_graphics: false,
                    },
                },
            })?)?;
        Ok(Self {
            pane_id,
            view_id: attached.view_id,
            frame_revision: 0,
            snapshot_revision: 0,
            event_sequence: 0,
            frame: None,
            sequence: 0,
            nonce: Uuid::new_v4().as_u128() as u32,
        })
    }

    fn wait_for(&mut self, endpoint: &Endpoint, marker: &str) -> Result<()> {
        let start = Instant::now();
        loop {
            ensure!(
                start.elapsed() < PANE_DEADLINE,
                "visible fixture pane did not produce {marker}"
            );
            let (snapshot, scene) = endpoint.checked_scene(Operation::Pane {
                pane_id: self.pane_id.clone(),
                request: PaneRequest::Poll {
                    view_id: self.view_id.clone(),
                    after: self.event_sequence,
                    frame_after: self.frame_revision,
                    resources: Vec::new(),
                    snapshot_after: self.snapshot_revision,
                    wait_ms: 100,
                    row_deltas: true,
                    scene_encoding: Some(SOURCES_SCENE_ENCODING.into()),
                },
            })?;
            self.event_sequence = snapshot.event_sequence;
            self.snapshot_revision = snapshot.snapshot_revision;
            let Some(scene) = scene else {
                continue;
            };
            scene.apply(&mut self.frame_revision, &mut self.frame)?;
            if self.frame.as_ref().is_some_and(|frame| {
                frame.rows.iter().any(|row| {
                    let mut text = row.cells.iter().flat_map(|cell| cell.text.bytes());
                    text.by_ref().take(marker.len()).eq(marker.bytes())
                        && text.all(|byte| byte == b' ')
                })
            }) {
                return Ok(());
            }
        }
    }

    fn sample(&mut self, endpoint: &Endpoint) -> Result<Sample> {
        self.sequence += 1;
        let marker = format!("BKPR-{:08x}-{:x}", self.nonce, self.sequence);
        let request = Operation::Pane {
            pane_id: self.pane_id.clone(),
            request: PaneRequest::Input {
                view_id: self.view_id.clone(),
                data: format!("{marker}\n").into_bytes(),
            },
        };
        let sent = Instant::now();
        endpoint.checked(request)?;
        self.wait_for(endpoint, &marker)?;
        Ok(Sample {
            sent,
            seen: Instant::now(),
        })
    }

    fn detach(&self, endpoint: &Endpoint) -> Result<()> {
        endpoint.checked(Operation::Pane {
            pane_id: self.pane_id.clone(),
            request: PaneRequest::Detach {
                view_id: self.view_id.clone(),
            },
        })?;
        Ok(())
    }
}

struct Sample {
    sent: Instant,
    seen: Instant,
}

#[derive(Serialize)]
struct TransferOutcome {
    outcome: &'static str,
    error: Option<String>,
}

#[derive(Serialize)]
struct Latency {
    samples: Vec<LatencySample>,
    overlapping_count: usize,
    fully_within_count: usize,
    fully_within_ns: Option<Quantiles>,
    fully_within_payload_count: usize,
    fully_within_payload_ns: Option<Quantiles>,
    error: Option<String>,
}

#[derive(Serialize)]
struct LatencySample {
    sent_offset_ns: i64,
    visible_offset_ns: i64,
    latency_ns: u64,
    fully_within_payload: bool,
    payload_progress: PayloadProgress,
}

#[derive(Serialize)]
struct PayloadProgress {
    before_bytes: Option<u64>,
    after_bytes: Option<u64>,
}

impl PayloadProgress {
    fn advanced_interior(&self, len: u64) -> bool {
        matches!((self.before_bytes, self.after_bytes), (Some(before), Some(after))
            if 0 < before && before < after && after < len)
    }
}

#[derive(Serialize)]
struct Quantiles {
    min: u64,
    p50: u64,
    p95: u64,
    max: u64,
}

impl Quantiles {
    fn for_samples(samples: &mut [u64]) -> Option<Self> {
        samples.sort_unstable();
        let count = samples.len();
        samples.first().map(|&min| Self {
            min,
            p50: samples[(count * 50).div_ceil(100) - 1],
            p95: samples[(count * 95).div_ceil(100) - 1],
            max: samples[count - 1],
        })
    }
}

fn measured_transfer<T>(
    pane: &mut VisiblePane,
    endpoint: &Endpoint,
    report: &mut Report,
    fixture: &Fixture,
    stage: &'static str,
    progress: impl Fn() -> Result<Option<u64>> + Send,
    operation: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let (started, finished, result, samples, error) = thread::scope(|scope| {
        let (start, wait_to_start) = mpsc::sync_channel(0);
        let (stop, wait_to_stop) = mpsc::channel();
        let sampler = scope.spawn(move || {
            let mut samples = Vec::new();
            wait_to_start
                .recv()
                .expect("transfer starts before sampling");
            let mut sample = || -> Result<_> {
                let before_bytes = progress()?;
                let sample = pane.sample(endpoint)?;
                let after_bytes = progress()?;
                Ok((
                    sample,
                    PayloadProgress {
                        before_bytes,
                        after_bytes,
                    },
                ))
            };
            loop {
                match sample() {
                    Ok(sample) => samples.push(sample),
                    Err(error) => return (samples, Some(format!("{error:#}"))),
                }
                if !matches!(
                    wait_to_stop.recv_timeout(SAMPLE_GAP),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ) {
                    return (samples, None);
                }
            }
        });
        start.send(()).expect("scoped latency sampler is alive");
        let started = Instant::now();
        let result = operation();
        let finished = Instant::now();
        let _ = stop.send(());
        let (samples, error) = sampler.join().expect("latency sampler did not panic");
        (started, finished, result, samples, error)
    });
    report
        .stage_ns
        .insert(stage, nanos(finished.duration_since(started)));
    report.transfers.insert(
        stage,
        match &result {
            Ok(_) => TransferOutcome {
                outcome: "ok",
                error: None,
            },
            Err(error) => TransferOutcome {
                outcome: if outcome_unknown(error) {
                    "unknown"
                } else {
                    "error"
                },
                error: Some(format!("{error:#}")),
            },
        },
    );
    let mut overlapping_count = 0;
    let mut within = Vec::new();
    let mut within_payload = Vec::new();
    let samples = samples
        .into_iter()
        .map(|(sample, payload_progress)| {
            let latency_ns = nanos(sample.seen.duration_since(sample.sent));
            if sample.sent < finished && sample.seen >= started {
                overlapping_count += 1;
            }
            let fully_within = sample.sent >= started && sample.seen <= finished;
            let fully_within_payload =
                fully_within && payload_progress.advanced_interior(fixture.size);
            if fully_within {
                within.push(latency_ns);
            }
            if fully_within_payload {
                within_payload.push(latency_ns);
            }
            LatencySample {
                sent_offset_ns: offset_ns(sample.sent, started),
                visible_offset_ns: offset_ns(sample.seen, started),
                latency_ns,
                fully_within_payload,
                payload_progress,
            }
        })
        .collect();
    let fully_within_count = within.len();
    let fully_within_payload_count = within_payload.len();
    let latency_error = error
        .as_ref()
        .map(|error| anyhow::anyhow!("{stage} pane latency sample: {error}"));
    report.latency.insert(
        stage,
        Latency {
            samples,
            overlapping_count,
            fully_within_count,
            fully_within_ns: Quantiles::for_samples(&mut within),
            fully_within_payload_count,
            fully_within_payload_ns: Quantiles::for_samples(&mut within_payload),
            error,
        },
    );
    let value = result?;
    if let Some(error) = latency_error {
        return Err(error);
    }
    ensure!(
        fully_within_count > 0,
        "pane made no complete input-to-scene round trip during {stage}"
    );
    ensure!(
        !fixture.shaped || fully_within_payload_count > 0,
        "pane made no complete input-to-scene round trip bracketed by payload progress during shaped {stage}"
    );
    Ok(value)
}

fn nanos(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).expect("fixture duration fits in nanoseconds")
}

fn offset_ns(time: Instant, start: Instant) -> i64 {
    let (duration, sign) = if time >= start {
        (time.duration_since(start), 1)
    } else {
        (start.duration_since(time), -1)
    };
    i64::try_from(duration.as_nanos()).expect("fixture time offset fits in nanoseconds") * sign
}
