use super::pane_input::{PaneInputReceiver, pane_view_spec};
use super::{
    AuthorityChanged, Config, HostPin, MAX_ACK, NativeClient, NativeStream, PreparedNative,
    SessionFence, UserIdentity, control_payload, exchange, prepare, validate_identity,
};
use anyhow::{Context, Result, bail, ensure};
use bkpr_protocol::{
    ClipboardPending, ImageKey, Operation, PaneRequest, Payload, SOURCES_SCENE_ENCODING,
    SessionInfo, Size, scene_wire,
    wire::{self, Kind},
};
use futures::FutureExt as _;
use std::{collections::HashSet, sync::Arc, time::Duration};
use tokio::{
    io::AsyncReadExt,
    sync::{mpsc, oneshot, watch},
    time::timeout,
};

const WATCH_START_TIMEOUT: Duration = Duration::from_secs(30);
const WATCH_IO_TIMEOUT: Duration = Duration::from_secs(10);
const POLL_WAIT_MS: u64 = 1000;
const MAX_IMAGE_RECEIPTS: usize = 1024;

/// One canonical scene update, decoded once by the transport task.
pub struct PaneScene {
    /// Strictly advancing native revision, checked against the snapshot metadata.
    pub revision: u64,
    /// Full scene or changed rows relative to the preceding delivered scene.
    pub scene: scene_wire::DecodedScene,
    /// Send only after successful projection, retaining every active image generation
    /// until the next successful projection. Dropping this receipt ends the watch.
    pub projected: oneshot::Sender<()>,
}

/// How to resolve the session for a pane watch.
#[derive(Clone, Debug)]
pub enum WatchSession {
    /// Resolve the explicitly chosen name against the current remote session.
    Named(String),
    /// Require the same logical session, daemon and runtime found during discovery.
    Exact(SessionInfo),
}

impl From<String> for WatchSession {
    fn from(name: String) -> Self {
        Self::Named(name)
    }
}

impl From<SessionInfo> for WatchSession {
    fn from(session: SessionInfo) -> Self {
        Self::Exact(session)
    }
}

/// Observe one exact pane in an existing session without size, input or clipboard authority.
///
/// The caller must supply a dedicated `mpsc::channel(1)` and acknowledge each scene
/// after projection. While the consumer is backed up, the transport waits without
/// a projection timeout, and native changes may coalesce. Only the last projected
/// scene's active image generations may be omitted on the wire.
/// The keys and runtime requirements match [`inspect_existing`](super::inspect_existing).
/// Pass the catalog's [`SessionInfo`] for a discovered pane; a replacement is
/// rejected before any native pane attach. An explicit name instead targets
/// the session currently open under that name.
///
/// A true stop signal, a dropped stop sender, a closed scene receiver or an
/// abandoned projection receipt stops the watch. Once registered, the transport
/// attempts a bounded clean detach. Dropping the future immediately shuts down
/// its owned socket. A finished pane ends this watch; transport or pane faults
/// are returned without reconnecting.
pub async fn watch_existing(
    config: &Config,
    pin: &HostPin,
    identity: &UserIdentity,
    session: impl Into<WatchSession>,
    pane_id: String,
    stop: watch::Receiver<bool>,
    scenes: mpsc::Sender<PaneScene>,
) -> Result<()> {
    watch_pane(
        config,
        pin,
        identity,
        session.into(),
        pane_id,
        stop,
        scenes,
        None,
    )
    .await
}

/// Observe a pane in the exact discovered runtime, permitting deliberate input after projection.
///
/// The watch initially attaches without input or sizing authority. The sender's
/// viewport updates independently opt into focused sizing; clipboard consent is
/// also independent. Enable grants keyboard input only. Stop, failed projection
/// or lost attachment revokes every view grant.
#[allow(clippy::too_many_arguments)]
pub async fn watch_existing_with_input(
    config: &Config,
    pin: &HostPin,
    identity: &UserIdentity,
    session: SessionInfo,
    pane_id: String,
    stop: watch::Receiver<bool>,
    scenes: mpsc::Sender<PaneScene>,
    commands: PaneInputReceiver,
) -> Result<()> {
    watch_pane(
        config,
        pin,
        identity,
        session.into(),
        pane_id,
        stop,
        scenes,
        Some(commands),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn watch_pane(
    config: &Config,
    pin: &HostPin,
    identity: &UserIdentity,
    mut session: WatchSession,
    pane_id: String,
    stop: watch::Receiver<bool>,
    scenes: mpsc::Sender<PaneScene>,
    commands: Option<PaneInputReceiver>,
) -> Result<()> {
    validate_identity(&pane_id, "pane ID")?;
    ensure!(
        scenes.max_capacity() == 1,
        "scene channel capacity must be one"
    );
    if *stop.borrow() || stop.has_changed().is_err() || scenes.is_closed() {
        return Ok(());
    }
    let (name, fence) = match &mut session {
        WatchSession::Named(name) => (std::mem::take(name), None),
        WatchSession::Exact(session) => (
            std::mem::take(&mut session.name),
            Some(SessionFence {
                session_id: &session.session_id,
                daemon_id: &session.daemon_id,
                session_instance_id: Some(&session.session_instance_id),
            }),
        ),
    };
    let prepared = prepare(config, pin, name, fence)?;
    let scenes = &scenes;
    watch_registered(
        config,
        identity,
        prepared,
        stop,
        scenes,
        async move |client| observe(client, &pane_id, scenes, commands).await,
    )
    .await
}

pub(super) async fn watch_registered<T: Send>(
    config: &Config,
    identity: &UserIdentity,
    prepared: PreparedNative<'_>,
    stop: watch::Receiver<bool>,
    updates: &mpsc::Sender<T>,
    work: impl AsyncFnOnce(&mut NativeClient<'_>) -> Result<()>,
) -> Result<()> {
    watch_registered_with_events(
        config,
        identity,
        prepared,
        stop,
        updates,
        async move |client, lifetime| {
            tokio::select! {
                biased;
                result = native_detached(lifetime) => result,
                result = work(client) => result,
            }
        },
    )
    .await
}

/// Observe a read-only watch, preserving a ready typed refusal over lifetime EOF.
pub(super) async fn watch_read_result(
    lifetime: impl Future<Output = Result<()>>,
    work: impl Future<Output = Result<()>>,
) -> Result<()> {
    let mut work = std::pin::pin!(work);
    tokio::select! {
        biased;
        result = lifetime => {
            if result.as_ref().is_err_and(|error| error.is::<AuthorityChanged>()) {
                return result;
            }
            // A plain EOF/invalid lifetime event is not authority evidence. Do not
            // let it mask a ready typed refusal from the work stream.
            match work.as_mut().now_or_never() {
                Some(Err(error)) if error.is::<AuthorityChanged>() => Err(error),
                _ => result,
            }
        }
        result = &mut work => result,
    }
}

/// Run a registered foreground watch whose consumer handles native lifetime events.
pub(super) async fn watch_registered_with_events<T: Send>(
    config: &Config,
    identity: &UserIdentity,
    prepared: PreparedNative<'_>,
    mut stop: watch::Receiver<bool>,
    updates: &mpsc::Sender<T>,
    work: impl AsyncFnOnce(&mut NativeClient<'_>, &mut NativeStream) -> Result<()>,
) -> Result<()> {
    let mut startup_stop = stop.clone();
    let mut stopped = std::pin::pin!(watch_stopped(&mut startup_stop, updates));
    let (ready, active) = oneshot::channel();
    let mut observing = std::pin::pin!(exchange(
        config,
        identity,
        prepared,
        Some(WATCH_IO_TIMEOUT),
        async move |client, lifetime| {
            let _ = ready.send(());
            tokio::select! {
                biased;
                _ = watch_stopped(&mut stop, updates) => Ok(()),
                result = work(client, lifetime) => result,
            }
        },
    ));
    tokio::select! {
        biased;
        result = &mut observing => return result.map(|_| ()),
        started = timeout(WATCH_START_TIMEOUT, active) => {
            started.context("foreground watch startup deadline expired")?
                .context("foreground watch abandoned before activation")?;
        }
        _ = &mut stopped => return Ok(()),
    }
    tokio::select! {
        biased;
        result = &mut observing => result.map(|_| ()),
        _ = &mut stopped => timeout(WATCH_IO_TIMEOUT, &mut observing)
            .await
            .context("foreground watch detach deadline expired")?
            .map(|_| ()),
    }
}

async fn watch_stopped<T>(stop: &mut watch::Receiver<bool>, updates: &mpsc::Sender<T>) {
    tokio::select! {
        _ = stop.wait_for(|requested| *requested) => {}
        _ = updates.closed() => {}
    }
}

/// Wait for positive native attachment revocation or a lifetime transport error.
pub(super) async fn native_detached(lifetime: &mut NativeStream) -> Result<()> {
    let event = read_client_event(lifetime).await?;
    ensure!(
        event.event == "client_detached",
        "unexpected native watch lifetime event"
    );
    Err(anyhow::anyhow!("native watch detached: {}", event.reason)
        .context(AuthorityChanged("native attachment was revoked")))
}

/// Decode one bounded native lifetime event, retaining its read future across selects.
pub(super) async fn read_client_event(
    lifetime: &mut NativeStream,
) -> Result<bkpr_protocol::ClientEvent> {
    let mut header = [0; wire::HEADER_LEN];
    lifetime
        .read_exact(&mut header)
        .await
        .context("native watch lifetime closed")?;
    let length = wire::frame_payload_len(&header, Kind::ClientEvent, wire::MAX_CLIENT_EVENT)?;
    let mut frame = vec![0; length];
    timeout(WATCH_IO_TIMEOUT, lifetime.read_exact(&mut frame))
        .await
        .context("native client event deadline expired")??;
    wire::decode_client_event(&frame)
}

async fn observe(
    client: &mut NativeClient<'_>,
    pane_id: &str,
    scenes: &mpsc::Sender<PaneScene>,
    commands: Option<PaneInputReceiver>,
) -> Result<()> {
    let clipboard = commands
        .as_ref()
        .and_then(|commands| commands.clipboard.as_ref())
        .map(|clipboard| clipboard.pending.clone());
    let attach = PaneRequest::Attach {
        spec: pane_view_spec(false, clipboard.is_some()),
    };
    let receipt = control_payload(
        timeout(WATCH_IO_TIMEOUT, client.pane(pane_id, attach, MAX_ACK))
            .await
            .context("native pane attach deadline expired")?
            .context("attaching read-only native pane view")?,
    )?;
    ensure!(
        receipt["pane_id"].as_str() == Some(pane_id),
        "native attach returned a different pane"
    );
    let view_id = receipt["view_id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .context("native attach omitted view ID")?
        .to_owned();
    drop(receipt);
    let Some(commands) = commands else {
        return poll_scenes(client, pane_id, &view_id, scenes, None, None).await;
    };
    let running = commands.running.clone();
    let input_client = client.fork();
    let mut observing = std::pin::pin!(poll_scenes(
        client,
        pane_id,
        &view_id,
        scenes,
        Some(&running),
        clipboard.as_ref()
    ));
    tokio::select! {
        biased;
        result = &mut observing => result,
        result = commands.run(input_client, pane_id, &view_id) => {
            result?;
            observing.await
        }
    }
}

async fn poll_scenes(
    client: &mut NativeClient<'_>,
    pane_id: &str,
    view_id: &str,
    scenes: &mpsc::Sender<PaneScene>,
    running: Option<&watch::Sender<bool>>,
    clipboard: Option<&watch::Sender<Option<Arc<ClipboardPending>>>>,
) -> Result<()> {
    let mut poll = Operation::Pane {
        pane_id: pane_id.to_owned(),
        request: PaneRequest::Poll {
            view_id: view_id.to_owned(),
            after: 0,
            frame_after: 0,
            resources: Vec::new(),
            snapshot_after: 0,
            wait_ms: POLL_WAIT_MS,
            row_deltas: true,
            scene_encoding: Some(SOURCES_SCENE_ENCODING.into()),
        },
    };

    let mut cursor = PaneCursor::default();
    let mut published_running = false;
    let mut pending = HashSet::new();
    loop {
        // Reserve before polling: a queued scene plus an in-flight reply would
        // otherwise retain two complete scene updates for a stalled consumer.
        let Ok(delivery) = scenes.reserve().await else {
            return Ok(());
        };
        let mut payload = timeout(WATCH_IO_TIMEOUT, client.request(&poll, wire::MAX_RESPONSE))
            .await
            .context("native pane poll deadline expired")?
            .context("polling native pane")?;
        let pending_clipboard = if clipboard.is_some() {
            take_clipboard(&mut payload, pane_id, view_id)?
        } else {
            None
        };
        let (scene, lifecycle) = cursor.accept(pane_id, payload)?;
        if let Some(clipboard) = clipboard {
            clipboard.send_if_modified(|previous| {
                let unchanged = match &pending_clipboard {
                    Some(pending) => super::clipboard::matches_pending(previous, pending),
                    None => previous.is_none(),
                };
                if unchanged {
                    return false;
                }
                *previous = pending_clipboard;
                true
            });
        }
        if published_running
            && !cursor.running
            && let Some(running) = running
        {
            running.send_replace(false);
            published_running = false;
        }
        let Operation::Pane {
            request:
                PaneRequest::Poll {
                    after,
                    frame_after,
                    resources,
                    snapshot_after,
                    ..
                },
            ..
        } = &mut poll
        else {
            unreachable!()
        };
        if let Some(scene) = scene
            && !deliver_scene(delivery, scene, &mut pending, resources).await
        {
            return Ok(());
        }
        match lifecycle {
            PaneLifecycle::Live => {}
            PaneLifecycle::Finished => return Ok(()),
            PaneLifecycle::Fault(error) => bail!("native pane fault: {error}"),
        }
        if !published_running
            && cursor.running
            && cursor.frame != 0
            && let Some(running) = running
        {
            running.send_replace(true);
            published_running = true;
        }
        *after = cursor.event;
        *frame_after = cursor.frame;
        *snapshot_after = cursor.snapshot;
    }
}

fn take_clipboard(
    payload: &mut Payload,
    pane_id: &str,
    view_id: &str,
) -> Result<Option<Arc<ClipboardPending>>> {
    let Payload::Pane(reply) = payload else {
        bail!("clipboard poll returned no pane metadata");
    };
    ensure!(
        reply.metadata["pane_id"].as_str() == Some(pane_id),
        "clipboard poll returned another pane"
    );
    let value = reply
        .metadata
        .get_mut("clipboard")
        .context("native poll omitted clipboard metadata")?
        .take();
    let pending: Option<ClipboardPending> =
        serde_json::from_value(value).context("invalid clipboard request metadata")?;
    if let Some(pending) = &pending {
        ensure!(
            pending.view_id == view_id,
            "clipboard request targets a different view"
        );
        super::validate_identity(&pending.request_id, "clipboard request ID")?;
    }
    Ok(pending.map(Arc::new))
}

async fn deliver_scene(
    delivery: mpsc::Permit<'_, PaneScene>,
    scene: scene_wire::DecodedScene,
    pending: &mut HashSet<ImageKey>,
    resources: &mut Vec<ImageKey>,
) -> bool {
    for placement in scene.placements() {
        pending.insert(ImageKey {
            id: placement.image_id,
            generation: placement.generation,
        });
        if pending.len() == MAX_IMAGE_RECEIPTS {
            break;
        }
    }
    let (projected, receipt) = oneshot::channel();
    delivery.send(PaneScene {
        revision: scene.revision,
        scene,
        projected,
    });
    if receipt.await.is_err() {
        pending.clear();
        return false;
    }
    resources.clear();
    if !pending.is_empty() {
        resources.extend(pending.drain());
    }
    true
}

#[derive(Default)]
struct PaneCursor {
    frame: u64,
    snapshot: u64,
    event: u64,
    size: Option<Size>,
    running: bool,
}

enum PaneLifecycle {
    Live,
    Finished,
    Fault(String),
}

impl PaneCursor {
    fn accept(
        &mut self,
        pane_id: &str,
        payload: Payload,
    ) -> Result<(Option<scene_wire::DecodedScene>, PaneLifecycle)> {
        let Payload::Pane(reply) = payload else {
            bail!("native pane poll did not return pane metadata");
        };
        let metadata = reply.metadata;
        ensure!(
            metadata["pane_id"].as_str() == Some(pane_id),
            "native poll returned a different pane"
        );
        ensure!(
            metadata["frame"].is_null(),
            "native pane metadata contains a JSON frame"
        );
        let revision = metadata["revision"]
            .as_u64()
            .context("missing native frame revision")?;
        let snapshot = metadata["snapshot_revision"]
            .as_u64()
            .context("missing native snapshot revision")?;
        let event = metadata["event_sequence"]
            .as_u64()
            .context("missing native event sequence")?;
        ensure!(
            snapshot >= self.snapshot && event >= self.event,
            "native pane metadata cursor regressed"
        );
        let lifecycle = match metadata["lifecycle"].as_str() {
            Some("starting" | "running" | "draining" | "terminating") => PaneLifecycle::Live,
            Some("exited" | "terminated") => PaneLifecycle::Finished,
            Some("fault") => PaneLifecycle::Fault(
                metadata["error"]
                    .as_str()
                    .unwrap_or("no diagnostic")
                    .to_owned(),
            ),
            _ => bail!("unknown native pane lifecycle"),
        };
        self.running = metadata["lifecycle"].as_str() == Some("running");
        let update = if let Some(bytes) = reply.scene {
            let scene = scene_wire::decode(&bytes).context("decoding canonical pane update")?;
            ensure!(
                scene.revision == revision && revision > self.frame,
                "native pane scene revision did not advance or disagreed with its snapshot"
            );
            let size = scene.size();
            if let Some(base) = scene.base_revision {
                ensure!(
                    base == self.frame && self.size == Some(size),
                    "native pane scene delta does not match the delivered baseline"
                );
            }
            self.size = Some(size);
            Some(scene)
        } else {
            ensure!(
                revision == self.frame,
                "native pane frame revision changed without a scene"
            );
            None
        };
        self.frame = revision;
        self.snapshot = snapshot;
        self.event = event;
        Ok((update, lifecycle))
    }
}

#[cfg(test)]
mod tests {
    use super::{AuthorityChanged, PaneCursor, PaneLifecycle, deliver_scene, watch_read_result};
    use bkpr_protocol::{
        Cell, ColorSource, Cursor, CursorShape, Frame, Image, ImageKey, ImageLayer, PanePayload,
        Payload, PixelFormat, Placement, Row, Size, Style, scene_wire,
    };
    use serde_json::json;
    use std::{collections::HashSet, sync::Arc};
    use tokio::sync::mpsc;

    fn snapshot(
        revision: u64,
        snapshot_revision: u64,
        event_sequence: u64,
        lifecycle: &str,
        scene: Option<Vec<u8>>,
    ) -> Payload {
        PanePayload {
            metadata: json!({
                "pane_id": "observed",
                "frame": null,
                "revision": revision,
                "snapshot_revision": snapshot_revision,
                "event_sequence": event_sequence,
                "lifecycle": lifecycle,
            }),
            scene: scene.map(Into::into),
        }
        .into()
    }

    fn frame(text: &str, cell_width: u32) -> Arc<Frame> {
        Arc::new(Frame {
            size: Size {
                rows: 1,
                cols: 1,
                cell_width,
                cell_height: 16,
            },
            rows: vec![Row {
                cells: vec![Cell {
                    text: text.into(),
                    width: 1,
                    style: Style {
                        foreground: [220; 3],
                        background: [20; 3],
                        underline_color: [220; 3],
                        foreground_source: ColorSource::Default,
                        background_source: ColorSource::Default,
                        underline_source: ColorSource::Default,
                        bold: false,
                        italic: false,
                        faint: false,
                        blink: false,
                        inverse: false,
                        invisible: false,
                        strikethrough: false,
                        overline: false,
                        underline: 0,
                    },
                    hyperlink: None,
                }],
            }],
            cursor: Cursor {
                x: 0,
                y: 0,
                visible: false,
                blinking: false,
                shape: CursorShape::Block,
                color: None,
            },
            foreground: [220; 3],
            background: [20; 3],
            palette: Vec::new(),
            images: Vec::new(),
            placements: Vec::new(),
            alternate_screen: false,
            mouse_reporting: false,
            scrollback_total: 1,
            scrollback_offset: 0,
        })
    }

    #[test]
    fn metadata_only_poll_preserves_frame_baseline_and_observes_lifecycle() {
        let mut cursor = PaneCursor::default();
        let (scene, lifecycle) = cursor
            .accept("observed", snapshot(0, 1, 0, "starting", None))
            .unwrap();
        assert!(scene.is_none() && matches!(lifecycle, PaneLifecycle::Live));
        let initial = frame("a", 8);
        let full = scene_wire::encode(&initial, 2, None, 0, &[]).unwrap();
        let (first, _) = cursor
            .accept("observed", snapshot(2, 2, 0, "running", Some(full)))
            .unwrap();
        let (scene, lifecycle) = cursor
            .accept("observed", snapshot(2, 3, 5, "draining", None))
            .unwrap();
        assert!(scene.is_none() && matches!(lifecycle, PaneLifecycle::Live));
        assert_eq!((cursor.frame, cursor.snapshot, cursor.event), (2, 3, 5));

        let changed = frame("b", 8);
        let delta = scene_wire::encode(&changed, 4, Some(&(2, initial)), 2, &[]).unwrap();
        let (last, lifecycle) = cursor
            .accept("observed", snapshot(4, 4, 5, "exited", Some(delta)))
            .unwrap();
        assert!(matches!(lifecycle, PaneLifecycle::Finished));
        let (mut revision, mut displayed) = (0, None);
        for update in [first.unwrap(), last.unwrap()] {
            let expected = update.revision;
            update.apply(&mut revision, &mut displayed).unwrap();
            assert_eq!(revision, expected);
        }
        assert_eq!(revision, 4);
        assert_eq!(displayed.as_ref(), Some(changed.as_ref()));
    }

    #[test]
    fn inconsistent_updates_do_not_advance_the_delivery_cursor() {
        let mut cursor = PaneCursor::default();
        let initial = frame("a", 8);
        let full = scene_wire::encode(&initial, 2, None, 0, &[]).unwrap();
        cursor
            .accept("observed", snapshot(2, 3, 4, "running", Some(full)))
            .unwrap();
        let changed = frame("b", 8);
        let wrong_base = scene_wire::encode(&changed, 4, Some(&(1, initial)), 1, &[]).unwrap();
        let resized = frame("b", 9);
        let wrong_size =
            scene_wire::encode(&resized, 4, Some(&(2, frame("a", 9))), 2, &[]).unwrap();
        let wrong_revision = scene_wire::encode(&changed, 5, None, 0, &[]).unwrap();
        for scene in [
            None,
            Some(wrong_base),
            Some(wrong_size),
            Some(wrong_revision),
        ] {
            assert!(
                cursor
                    .accept("observed", snapshot(4, 6, 8, "running", scene))
                    .is_err()
            );
            assert_eq!((cursor.frame, cursor.snapshot, cursor.event), (2, 3, 4));
        }
    }

    fn add_image(frame: &mut Frame, key: ImageKey, placed: bool) {
        frame.images.push(Arc::new(Image {
            id: key.id,
            generation: key.generation,
            width: 1,
            height: 1,
            format: PixelFormat::Rgba,
            pixels: vec![1, 2, 3, 255],
            source: None,
        }));
        if placed {
            frame.placements.push(Placement {
                image_id: key.id,
                generation: key.generation,
                placement_id: 0,
                col: 0,
                row: 0,
                offset_x: 0,
                offset_y: 0,
                width: 1,
                height: 1,
                source_x: 0,
                source_y: 0,
                source_width: 1,
                source_height: 1,
                layer: ImageLayer::AboveText,
                z: 0,
            });
        }
    }

    async fn project(
        frame: &Frame,
        pending: &mut HashSet<ImageKey>,
        held: &mut Vec<ImageKey>,
        transmitted: &[ImageKey],
        accept: bool,
    ) {
        let bytes = scene_wire::encode_with_sources(frame, 1, None, 0, held).unwrap();
        let scene = scene_wire::decode(&bytes).unwrap();
        let (sender, mut receiver) = mpsc::channel(1);
        let permit = sender.reserve().await.unwrap();
        let mut delivery = std::pin::pin!(deliver_scene(permit, scene, pending, held));
        let update = tokio::select! {
            biased;
            _ = &mut delivery => panic!("projection completed before the receipt"),
            update = receiver.recv() => update.unwrap(),
        };
        assert_eq!(update.scene.image_keys().collect::<Vec<_>>(), transmitted);
        if accept {
            update.projected.send(()).unwrap();
        } else {
            drop(update);
        }
        assert_eq!(delivery.await, accept);
    }

    #[tokio::test]
    async fn readonly_watch_keeps_ready_authority_evidence_on_lifetime_eof() {
        let eof = || std::future::ready(Err(anyhow::anyhow!("native watch lifetime closed")));
        let refusal =
            || std::future::ready(Err(AuthorityChanged("native attachment was revoked").into()));
        let typed = watch_read_result(eof(), refusal()).await.unwrap_err();
        assert_eq!(
            typed
                .downcast_ref::<AuthorityChanged>()
                .map(|error| error.0),
            Some("native attachment was revoked")
        );

        let ordinary = watch_read_result(eof(), std::future::ready(Ok(())))
            .await
            .unwrap_err();
        assert!(!ordinary.is::<AuthorityChanged>());

        let detached = std::future::ready(Err(AuthorityChanged("takeover event").into()));
        let event = watch_read_result(detached, refusal()).await.unwrap_err();
        assert_eq!(
            event
                .downcast_ref::<AuthorityChanged>()
                .map(|error| error.0),
            Some("takeover event")
        );
    }

    #[tokio::test]
    async fn acknowledges_only_projected_active_image_generations() {
        let old = ImageKey {
            id: 1,
            generation: 1,
        };
        let replacement = ImageKey {
            id: 1,
            generation: 2,
        };
        let inactive = ImageKey {
            id: 2,
            generation: 1,
        };
        let mut first = frame("a", 8);
        let first = Arc::make_mut(&mut first);
        add_image(first, old, true);
        add_image(first, inactive, false);
        first.placements.push(first.placements[0].clone());

        let mut next = frame("b", 8);
        let next = Arc::make_mut(&mut next);
        add_image(next, replacement, true);

        let mut pending = HashSet::new();
        let mut held = Vec::new();
        project(first, &mut pending, &mut held, &[old, inactive], true).await;
        assert_eq!(held, [old]);
        project(first, &mut pending, &mut held, &[inactive], true).await;
        assert_eq!(held, [old]);
        project(next, &mut pending, &mut held, &[replacement], false).await;
        assert_eq!(held, [old]);
        project(next, &mut pending, &mut held, &[replacement], true).await;
        assert_eq!(held, [replacement]);

        let placements = std::mem::take(&mut next.placements);
        project(next, &mut pending, &mut held, &[], true).await;
        assert!(held.is_empty());
        next.placements = placements;
        project(next, &mut pending, &mut held, &[replacement], true).await;
        assert_eq!(held, [replacement]);
    }
}
