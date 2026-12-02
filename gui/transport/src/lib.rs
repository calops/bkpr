//! Foreground proof of embedded SSH and Bkpr native session attachment.

use anyhow::{Context, Result, bail, ensure};
use bkpr_protocol::{
    ClientAuthority, Operation, PROTOCOL_VERSION, PaneRequest, Payload, Request, SessionInfo, Size,
    remote_wire::{self, Control, Hello, Welcome},
    scene_wire,
    wire::{self, Kind},
};
use futures::future::poll_fn;
use russh::{ChannelId, ChannelMsg, Disconnect, Sig, client, keys};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    future::Future,
    net::{Shutdown, SocketAddr},
    path::Path,
    sync::Arc,
    task::Poll,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
    sync::{mpsc, oneshot},
    task::JoinSet,
    time::{Instant, MissedTickBehavior, interval_at, timeout},
};
use tokio_util::compat::{FuturesAsyncReadCompatExt, TokioAsyncReadCompatExt};

mod observer;
pub use observer::{PaneScene, watch_existing};

const MAX_METADATA: usize = 8 * 1024 * 1024;
const MAX_ACK: usize = 64 * 1024;

/// Explicit connection settings; no OpenSSH config, environment identity or DNS lookup.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Numeric SSH socket address, including port.
    pub address: SocketAddr,
    /// SSH account used for explicit public-key authentication.
    pub username: String,
    /// Absolute UTF-8 path to the remote Bkpr CLI executable.
    pub remote_bkpr_bin: String,
}

/// Native metadata receipt, returned only after attachment and helper closure are confirmed.
#[derive(Serialize)]
pub struct Inspection {
    /// Exact live session identity returned by both helper and native daemon.
    pub session: SessionInfo,
    /// Metadata from the authenticated native Inspect request.
    pub inspect: Value,
    /// Bounded visible scene sample, present only for an explicitly selected pane.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pane: Option<PaneSample>,
    /// The native daemon acknowledged detach of this attachment.
    pub detached: bool,
}

/// Geometry, revision and top-left text sampled from one decoded canonical scene.
#[derive(Serialize)]
pub struct PaneSample {
    /// Exact pane ID passed to the native read-only Inspect operation.
    pub pane_id: String,
    /// Canonical frame revision.
    pub scene_revision: u64,
    /// Canonical grid and cell-pixel geometry.
    pub size: Size,
    /// Text of up to four rows and 32 cells per row, excluding concealed text.
    pub sample: Vec<String>,
}

/// Attach once to an existing session, inspect it, and detach without creating or closing it.
///
/// Both keys use OpenSSH Ed25519 files; the private key must be unencrypted and is
/// loaded only after SSH host verification. This requires a Tokio I/O/time runtime.
/// Selecting a pane additionally reads its current scene without granting a view,
/// sizing rights, input or clipboard access. The deadline covers the exchange
/// from connect through detach. Timeout, error or dropping the future closes
/// the owned connection without retrying any request.
pub async fn inspect_existing(
    config: &Config,
    pin: &Path,
    private_key: &Path,
    session_name: String,
    pane: Option<String>,
    deadline: Duration,
) -> Result<Inspection> {
    let prepared = prepare(config, pin, session_name)?;
    let (session, (inspect, pane)) = timeout(
        deadline,
        exchange(
            config,
            private_key,
            prepared,
            None,
            async move |client, _| inspect(client, pane).await,
        ),
    )
    .await
    .context("foreground SSH transport deadline expired")??;
    Ok(Inspection {
        session,
        inspect,
        pane,
        detached: true,
    })
}

fn prepare(
    config: &Config,
    pin: &Path,
    session_name: String,
) -> Result<(String, keys::PublicKey, Hello)> {
    let command = helper_command(&config.remote_bkpr_bin)?;
    ensure!(!config.username.is_empty(), "SSH username is empty");
    let pin = keys::load_public_key(pin).context("reading explicit SSH host key pin")?;
    ensure!(
        pin.algorithm() == keys::Algorithm::Ed25519,
        "SSH host pin must be Ed25519"
    );
    let mut hello = Hello {
        session_name,
        native_family: PROTOCOL_VERSION,
        required_capabilities: wire::SUPPORTED_CAPABILITIES,
        connection_nonce: [0; remote_wire::NONCE_LEN],
        forward_agent: false,
    };
    hello.validate()?;
    getrandom::fill(&mut hello.connection_nonce)
        .map_err(|error| anyhow::anyhow!("obtaining remote handshake nonce: {error}"))?;
    Ok((command, pin, hello))
}

async fn exchange<T>(
    config: &Config,
    private_key: &Path,
    (command, pin, hello): (String, keys::PublicKey, Hello),
    shutdown_timeout: Option<Duration>,
    work: impl AsyncFnOnce(&mut NativeClient<'_>, &mut NativeStream) -> Result<T>,
) -> Result<(SessionInfo, T)> {
    let socket = TcpStream::connect(config.address)
        .await
        .context("connecting to SSH address")?;
    socket.set_nodelay(true)?;
    let socket = socket.into_std()?;
    let _owned = AbortSocket(socket.try_clone()?);
    let (exit, helper_exit) = oneshot::channel();
    let ssh_config = client::Config {
        preferred: russh::Preferred {
            key: std::borrow::Cow::Borrowed(&[keys::Algorithm::Ed25519]),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut ssh = client::connect_stream(
        Arc::new(ssh_config),
        TcpStream::from_std(socket)?,
        PinnedHost {
            pin,
            exit: Some(exit),
        },
    )
    .await
    .context("negotiating pinned SSH connection")?;
    let private_key =
        keys::load_secret_key(private_key, None).context("reading explicit SSH private key")?;
    ensure!(
        private_key.algorithm() == keys::Algorithm::Ed25519,
        "SSH private key must be Ed25519"
    );
    let authenticated = ssh
        .authenticate_publickey(
            config.username.as_str(),
            keys::PrivateKeyWithHashAlg::new(Arc::new(private_key), None),
        )
        .await
        .context("authenticating with the explicit SSH private key")?;
    ensure!(
        authenticated.success(),
        "SSH public-key authentication rejected"
    );
    let mut channel = ssh
        .channel_open_session()
        .await
        .context("opening SSH exec channel")?;
    channel
        .exec(true, command)
        .await
        .context("requesting existing-session helper")?;
    loop {
        match channel.wait().await {
            Some(ChannelMsg::Success) => break,
            // OpenSSH can expand the newly opened channel's send window
            // while processing the exec request, before its reply.
            Some(ChannelMsg::WindowAdjusted { .. }) => {}
            Some(ChannelMsg::Failure) => bail!("SSH server rejected helper exec"),
            None | Some(ChannelMsg::Close | ChannelMsg::Eof) => {
                bail!("SSH channel closed before helper exec reply")
            }
            Some(message) => bail!(
                "unexpected SSH channel message before helper exec reply: {:?}",
                std::mem::discriminant(&message)
            ),
        }
    }

    let mut mux_config = yamux::Config::default();
    mux_config
        .set_max_num_streams(8)
        .set_max_connection_receive_window(Some(4 * 1024 * 1024))
        .set_read_after_close(false);
    let (mut read, write) = channel.split();
    let (open, requests) = mpsc::channel(1);
    let mut workers = JoinSet::new();
    workers.spawn(async move {
        // Borrow the reader so Yamux EOF does not close the SSH channel
        // before OpenSSH has delivered the helper's exit-status message.
        let io = tokio::io::join(read.make_reader(), write.make_writer()).compat();
        let mux = yamux::Connection::new(io, mux_config, yamux::Mode::Client);
        drive_mux(mux, requests).await
    });
    let (mut control, session, result) = tokio::select! {
        biased;
        result = with_registration(&open, hello, shutdown_timeout, work) => result?,
        finished = workers.join_next() => {
            finished.context("missing SSH multiplexer driver")??.context("SSH multiplexer failed")?;
            bail!("SSH multiplexer stopped before native detach");
        }
    };
    during_shutdown(shutdown_timeout, async {
        send_control(&mut control, Control::Close)
            .await
            .context("closing the Bkpr helper lease")?;
        // Yamux flush is only local queueing; the helper's SSH exit status
        // confirms it consumed Close, not just that we queued it.
        helper_exit
            .await
            .context("missing Bkpr helper exit status")??;
        ssh.disconnect(Disconnect::ByApplication, "", "")
            .await
            .context("disconnecting SSH")?;
        // Russh reports channel teardown as Disconnect even after sending
        // our disconnect request. Here both detach and clean helper exit
        // have already been acknowledged; earlier disconnects still fail.
        match ssh.await {
            Ok(()) => {}
            Err(error)
                if matches!(
                    error.downcast_ref::<russh::Error>(),
                    Some(russh::Error::Disconnect)
                ) => {}
            Err(error) => return Err(error).context("waiting for SSH disconnect"),
        }
        Ok(())
    })
    .await?;
    Ok((session, result))
}

async fn during_shutdown<T>(
    deadline: Option<Duration>,
    work: impl Future<Output = Result<T>>,
) -> Result<T> {
    if let Some(deadline) = deadline {
        timeout(deadline, work)
            .await
            .context("foreground SSH shutdown deadline expired")?
    } else {
        work.await
    }
}

// Russh drives its socket in a task. Shut it down synchronously on cancellation
// even if the SSH handshake had not yet returned a session handle.
struct AbortSocket(std::net::TcpStream);

impl Drop for AbortSocket {
    fn drop(&mut self) {
        let _ = self.0.shutdown(Shutdown::Both);
    }
}

struct PinnedHost {
    pin: keys::PublicKey,
    exit: Option<oneshot::Sender<Result<()>>>,
}

impl client::Handler for PinnedHost {
    type Error = anyhow::Error;

    async fn check_server_key(&mut self, received: &keys::PublicKeyOrCertificate) -> Result<bool> {
        ensure!(
            matches!(received, keys::PublicKeyOrCertificate::PublicKey { key, .. } if key.key_data() == self.pin.key_data()),
            "SSH host key pin mismatch"
        );
        Ok(true)
    }

    async fn exit_status(
        &mut self,
        _: ChannelId,
        status: u32,
        _: &mut client::Session,
    ) -> Result<()> {
        if let Some(exit) = self.exit.take() {
            let _ = exit.send(if status == 0 {
                Ok(())
            } else {
                Err(anyhow::anyhow!("Bkpr helper exited with status {status}"))
            });
        }
        Ok(())
    }

    async fn exit_signal(
        &mut self,
        _: ChannelId,
        _: Sig,
        _: bool,
        _: &str,
        _: &str,
        _: &mut client::Session,
    ) -> Result<()> {
        if let Some(exit) = self.exit.take() {
            let _ = exit.send(Err(anyhow::anyhow!("Bkpr helper terminated by a signal")));
        }
        Ok(())
    }

    async fn channel_close(&mut self, _: ChannelId, _: &mut client::Session) -> Result<()> {
        if let Some(exit) = self.exit.take() {
            let _ = exit.send(Err(anyhow::anyhow!(
                "SSH channel closed before helper exit status"
            )));
        }
        Ok(())
    }
}

fn helper_command(executable: &str) -> Result<String> {
    ensure!(
        Path::new(executable).is_absolute() && !executable.chars().any(char::is_control),
        "remote_bkpr_bin must be an absolute path without control characters"
    );
    // Match the native helper's POSIX single-quote convention. Session names
    // travel only in Hello, never in the remote shell command.
    let mut command = String::with_capacity(executable.len() + 31);
    command.push_str("exec '");
    for ch in executable.chars() {
        if ch == '\'' {
            command.push_str("'\\''");
        } else {
            command.push(ch);
        }
    }
    command.push_str("' __remote-helper --stdio");
    Ok(command)
}

type Open = oneshot::Sender<yamux::Stream>;

async fn drive_mux(
    mut mux: yamux::Connection<impl futures::io::AsyncRead + futures::io::AsyncWrite + Unpin>,
    mut opens: mpsc::Receiver<Open>,
) -> Result<()> {
    let mut pending = None;
    loop {
        tokio::select! {
            open = opens.recv(), if pending.is_none() => {
                let Some(open) = open else { return Ok(()); };
                pending = Some(open);
            }
            opened = poll_fn(|cx| {
                match mux.poll_next_inbound(cx) {
                    Poll::Ready(Some(Ok(_))) => return Poll::Ready(Err(anyhow::anyhow!("helper opened an unsolicited Yamux stream"))),
                    Poll::Ready(Some(Err(error))) => return Poll::Ready(Err(error.into())),
                    Poll::Ready(None) => return Poll::Ready(Err(anyhow::anyhow!("helper closed Yamux transport"))),
                    Poll::Pending => {}
                }
                if pending.is_some() {
                    mux.poll_new_outbound(cx).map(|result| result.map_err(Into::into))
                } else {
                    Poll::Pending
                }
            }) => {
                let stream = opened?;
                if let Some(reply) = pending.take() {
                    let _ = reply.send(stream);
                }
            }
        }
    }
}

async fn open_stream(opens: &mpsc::Sender<Open>) -> Result<yamux::Stream> {
    let (reply, stream) = oneshot::channel();
    opens.send(reply).await.context("Yamux driver is closed")?;
    stream.await.context("Yamux stream open abandoned")
}

type NativeStream = tokio_util::compat::Compat<yamux::Stream>;

async fn with_registration<T>(
    opens: &mpsc::Sender<Open>,
    hello: Hello,
    shutdown_timeout: Option<Duration>,
    work: impl AsyncFnOnce(&mut NativeClient<'_>, &mut NativeStream) -> Result<T>,
) -> Result<(NativeStream, SessionInfo, T)> {
    let mut control = open_stream(opens).await?.compat();
    let hello = Control::Hello(hello);
    let mut codec = remote_wire::Codec::new();
    send_control_frame(&mut control, codec.encode(&hello)?)
        .await
        .context("sending Bkpr Hello")?;
    let welcome = match recv_control(&mut control)
        .await
        .context("reading Bkpr Welcome")?
    {
        Control::Welcome(welcome) => welcome,
        Control::Failure(failure) => bail!("remote helper rejected session: {}", failure.message),
        _ => bail!("remote helper did not return Welcome"),
    };
    let Control::Hello(hello) = hello else {
        unreachable!()
    };
    welcome.validate_for(&hello)?;
    let session = &welcome.session;
    let result = under_lease(&mut control, &welcome, async {
        let mut lifetime = open_stream(opens).await?.compat();
        let mut codec = wire::Codec::new();
        let mut framed = Vec::new();
        let register = Request::new(Operation::ClientRegister {
            session_id: session.session_id.clone(),
            daemon_id: session.daemon_id.clone(),
            session_instance_id: session.session_instance_id.clone(),
        });
        let registered: Registration = serde_json::from_value(control_payload(
            native_request(
                &mut lifetime,
                codec.encode_request(&register)?,
                &mut framed,
                MAX_ACK,
            )
            .await
            .context("registering exact native session")?,
        )?)
        .context("decoding native registration")?;
        ensure!(
            registered.session == *session,
            "native session changed during registration"
        );
        let authority = registered.client;
        ensure!(
            !authority.client_id.is_empty() && !authority.token.is_empty(),
            "native authority was empty"
        );

        let mut client = NativeClient {
            opens,
            codec,
            framed,
            authority,
        };
        let activated = control_payload(
            client
                .request(
                    &Operation::ClientActivate {
                        detach_others: false,
                        agent_socket: None,
                    },
                    MAX_ACK,
                )
                .await
                .context("activating native attachment")?,
        )?;
        ensure!(
            activated.get("activated").and_then(Value::as_bool) == Some(true),
            "missing native activation receipt"
        );
        let result = work(&mut client, &mut lifetime).await?;
        during_shutdown(shutdown_timeout, async {
            let detached = control_payload(
                client
                    .request(&Operation::ClientDetach, MAX_ACK)
                    .await
                    .context("detaching native attachment")?,
            )?;
            ensure!(
                detached.get("detached").and_then(Value::as_bool) == Some(true),
                "missing native detach receipt"
            );
            Ok(())
        })
        .await?;
        drop(lifetime);
        Ok(result)
    })
    .await?;
    Ok((control, welcome.session, result))
}

async fn inspect(
    client: &mut NativeClient<'_>,
    pane: Option<String>,
) -> Result<(Value, Option<PaneSample>)> {
    let inspect = control_payload(
        client
            .request(&Operation::Inspect, MAX_METADATA)
            .await
            .context("inspecting native session metadata")?,
    )?;
    ensure!(
        inspect.get("registry").is_some_and(Value::is_object),
        "missing native registry metadata"
    );
    let pane = if let Some(pane_id) = pane {
        let payload = client
            .pane(&pane_id, PaneRequest::Inspect, wire::MAX_RESPONSE)
            .await
            .context("inspecting native pane scene")?;
        Some(pane_sample(pane_id, payload)?)
    } else {
        None
    };
    Ok((inspect, pane))
}

fn pane_sample(pane_id: String, payload: Payload) -> Result<PaneSample> {
    let Payload::Pane(reply) = payload else {
        bail!("native pane inspection did not return pane metadata");
    };
    let bytes = reply
        .scene
        .context("native pane inspection did not return a canonical scene")?;
    let scene = scene_wire::decode(&bytes).context("decoding canonical pane scene")?;
    let mut scene_revision = 0;
    let mut frame = None;
    scene.apply(&mut scene_revision, &mut frame)?;
    let frame = frame.context("decoded pane scene did not install a frame")?;
    let sample = frame
        .rows
        .iter()
        .take(4)
        .map(|row| {
            let mut text = String::new();
            for cell in row.cells.iter().take(32) {
                if cell.width != 0 {
                    if cell.style.invisible || cell.text.is_empty() {
                        for _ in 0..cell.width {
                            text.push(' ');
                        }
                    } else {
                        text.push_str(&cell.text);
                    }
                }
            }
            text.truncate(text.trim_end_matches(' ').len());
            text
        })
        .collect();
    Ok(PaneSample {
        pane_id,
        scene_revision,
        size: frame.size,
        sample,
    })
}

#[derive(Deserialize)]
struct Registration {
    client: ClientAuthority,
    session: SessionInfo,
}

struct NativeClient<'a> {
    opens: &'a mpsc::Sender<Open>,
    codec: wire::Codec,
    framed: Vec<u8>,
    authority: ClientAuthority,
}

impl NativeClient<'_> {
    async fn request(&mut self, operation: &Operation, limit: usize) -> Result<Payload> {
        let mut stream = open_stream(self.opens).await?.compat();
        native_request(
            &mut stream,
            self.codec
                .encode_client_request(&self.authority, operation)?,
            &mut self.framed,
            limit,
        )
        .await
    }

    async fn pane(&mut self, pane_id: &str, request: PaneRequest, limit: usize) -> Result<Payload> {
        self.request(
            &Operation::Pane {
                pane_id: pane_id.to_owned(),
                request,
            },
            limit,
        )
        .await
    }
}

async fn native_request(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    payload: &[u8],
    framed: &mut Vec<u8>,
    limit: usize,
) -> Result<Payload> {
    framed.clear();
    framed.try_reserve_exact(wire::HEADER_LEN + payload.len())?;
    wire::write_frame(framed, Kind::Request, payload)?;
    stream.write_all(framed).await?;
    stream.flush().await?;
    // Do not half-close a native request: the helper interprets request EOF as cancellation.
    let mut header = [0; wire::HEADER_LEN];
    stream.read_exact(&mut header).await?;
    let length = wire::frame_payload_len(&header, Kind::Response, limit)?;
    let mut payload = vec![0; length];
    stream.read_exact(&mut payload).await?;
    let response = wire::decode_response_owned(payload)?;
    ensure!(
        response.ok,
        "native request failed: {:?}",
        response.error.as_deref().unwrap_or("no diagnostic")
    );
    ensure!(
        response.error.is_none() && response.failure.is_none(),
        "contradictory native success receipt"
    );
    response
        .result
        .context("native response omitted its payload")
}

fn control_payload(payload: Payload) -> Result<Value> {
    match payload {
        Payload::Control(value) => Ok(value),
        _ => bail!("native request did not return control metadata"),
    }
}

async fn under_lease<T>(
    control: &mut (impl AsyncRead + AsyncWrite + Unpin),
    welcome: &Welcome,
    work: impl Future<Output = Result<T>>,
) -> Result<T> {
    let heartbeat = Duration::from_millis(welcome.heartbeat_interval_ms.into());
    let lease = Duration::from_millis(welcome.lease_timeout_ms.into());
    let mut ticks = interval_at(Instant::now() + heartbeat, heartbeat);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut sequence = 0;
    tokio::pin!(work);
    loop {
        tokio::select! {
            result = &mut work => return result,
            _ = ticks.tick() => {
                sequence += 1;
                // Finish each round trip before returning so Close never follows
                // a partially written heartbeat on the same stream.
                timeout(lease, async {
                    send_control(control, Control::Ping { sequence }).await?;
                    ensure!(recv_control(control).await? == (Control::Pong { sequence }), "invalid remote heartbeat reply");
                    Ok::<_, anyhow::Error>(())
                }).await.context("remote heartbeat deadline expired")??;
            }
        }
    }
}

async fn recv_control(stream: &mut (impl AsyncRead + Unpin)) -> Result<Control> {
    let mut header = [0; remote_wire::HEADER_LEN];
    stream.read_exact(&mut header).await?;
    let mut payload = vec![0; remote_wire::frame_payload_len(&header)?];
    stream.read_exact(&mut payload).await?;
    remote_wire::decode(&payload)
}

async fn send_control(stream: &mut (impl AsyncWrite + Unpin), control: Control) -> Result<()> {
    let mut codec = remote_wire::Codec::new();
    send_control_frame(stream, codec.encode(&control)?).await
}

async fn send_control_frame(stream: &mut (impl AsyncWrite + Unpin), payload: &[u8]) -> Result<()> {
    stream
        .write_all(&remote_wire::encode_frame(payload)?)
        .await?;
    stream.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::helper_command;

    #[test]
    fn helper_uses_existing_session_mode_and_quotes_only_the_path() {
        assert_eq!(
            helper_command("/a b/c'd;$HOME").unwrap(),
            "exec '/a b/c'\\''d;$HOME' __remote-helper --stdio"
        );
        assert!(helper_command("relative/bkpr").is_err());
        assert!(helper_command("/no\nnewline").is_err());
    }
}
