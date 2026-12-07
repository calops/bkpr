use crate::{
    observation::{Observer, Publisher},
    transport::Endpoint,
};
use anyhow::{Context, Result, bail};
use bkpr_protocol::{
    PixelFormat, Size,
    display::{DisplayGeometry, DisplayTarget, encode_viewport, viewport_pixels},
};
use bkpr_rfb::{Client, CursorMode, Frame, Size as SourceSize};
use bkpr_tui_framework::{
    PreparedTransport,
    pixel_view::{self, ChangedTile, Fit, TileDamage},
};
use std::{
    os::fd::{AsRawFd, RawFd},
    sync::atomic::{AtomicU64, Ordering},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::watch,
};

#[derive(Clone, Copy, PartialEq, Eq)]
struct Viewport {
    size: Size,
    revision: u64,
    observation: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Sizing {
    size: Size,
    activation: u64,
}

pub(crate) enum Poll {
    Updated,
    SizingFailed(anyhow::Error),
}

pub(crate) struct View {
    viewport: watch::Sender<Viewport>,
    sizing: Option<watch::Sender<Option<Sizing>>>,
    activation: u64,
    worker: Option<Observer<Update>>,
    scene: Option<pixel_view::View>,
    geometry: Option<DisplayGeometry>,
    too_large: bool,
}

impl View {
    pub(crate) fn open(
        endpoint: &Endpoint,
        target: DisplayTarget,
        size: Size,
        managed: bool,
        foreground: bool,
    ) -> Result<Self> {
        let initial = Viewport {
            size,
            revision: 0,
            observation: 0,
        };
        let (viewport, sizes) = watch::channel(initial);
        let (sizing, desired) = if managed {
            let (send, receive) = watch::channel(desired_size(size, foreground, 1));
            (Some(send), Some(receive))
        } else {
            (None, None)
        };
        let worker = Observer::spawn(
            "graphical-view",
            endpoint.clone(),
            move |endpoint, mut publisher| async move {
                let result = {
                    let observe = observe(&endpoint, &publisher, &target, sizes);
                    let sizing = async {
                        if let Some(desired) = desired
                            && let Err(error) =
                                send_sizes(&endpoint, &publisher, &target, desired).await
                            && let Some(slot) = publisher.reserve(&endpoint).await
                        {
                            slot.publish(Ok(Update {
                                viewport: initial,
                                geometry: None,
                                presentation: Present::SizingFailed(error),
                            }));
                        }
                    };
                    tokio::pin!(observe);
                    tokio::select! {
                        biased;
                        result = &mut observe => result,
                        () = sizing => observe.await,
                    }
                };
                if let Err(error) = result {
                    publisher.send(&endpoint, Err(error)).await;
                }
            },
        )?;
        Ok(Self {
            viewport,
            sizing,
            activation: 1,
            worker: Some(worker),
            scene: None,
            geometry: None,
            too_large: false,
        })
    }

    pub(crate) fn resize(&mut self, size: Size, foreground: bool) {
        if let Some(sizing) = &self.sizing {
            sizing.send_if_modified(|current| {
                if current.is_some_and(|previous| foreground && previous.size == size) {
                    return false;
                }
                let mut next = desired_size(size, foreground, self.activation);
                if let Some(next) = &mut next
                    && current.is_none()
                {
                    self.activation += 1;
                    next.activation = self.activation;
                }
                if next == *current {
                    return false;
                }
                *current = next;
                true
            });
        }
        if self.viewport.send_if_modified(|viewport| {
            if viewport.size == size {
                return false;
            }
            viewport.size = size;
            viewport.revision += 1;
            true
        }) {
            self.scene = None;
            self.geometry = None;
            self.too_large = false;
        }
    }

    pub(crate) fn wake_fd(&self) -> Option<RawFd> {
        self.worker.as_ref().map(|worker| worker.wake.as_raw_fd())
    }

    pub(crate) fn poll(&mut self, transports: &mut Vec<PreparedTransport>) -> Result<Poll> {
        let Some(update) = self.worker.as_mut().and_then(Observer::next) else {
            return Ok(Poll::Updated);
        };
        let update = match update {
            Ok(update) => update,
            Err(error) => {
                self.worker = None;
                self.scene = None;
                self.geometry = None;
                return Err(error);
            }
        };
        match update.presentation {
            Present::Reopen => {
                self.scene = None;
                self.geometry = None;
                self.too_large = false;
                return Ok(Poll::Updated);
            }
            Present::SizingFailed(error) => return Ok(Poll::SizingFailed(error)),
            _ => {}
        }
        if update.viewport != *self.viewport.borrow() {
            return Ok(Poll::Updated);
        }
        self.geometry = update.geometry;
        self.too_large = matches!(update.presentation, Present::TooLarge);
        match update.presentation {
            Present::Reopen | Present::SizingFailed(_) => {
                unreachable!("status handled before viewport checks")
            }
            Present::WaitingForBaseline | Present::TooLarge => self.scene = None,
            Present::Tiles {
                fit,
                baseline,
                tiles,
            } => {
                if baseline {
                    self.scene = Some(pixel_view::View::new(fit));
                }
                if let Some(scene) = self.scene.as_mut() {
                    scene.apply(tiles, transports);
                }
            }
        }
        Ok(Poll::Updated)
    }

    pub(crate) fn too_large(&self) -> bool {
        self.too_large
    }

    pub(crate) fn scene(&self) -> Option<&pixel_view::View> {
        self.scene.as_ref()
    }

    /// Once the current baseline has settled, indicate whether the confirmed
    /// controller geometry requires a new observation, never a new stamp on old pixels.
    pub(crate) fn focus_rebaseline(&self, confirmed: DisplayGeometry) -> Option<bool> {
        if self.worker.is_none() {
            return Some(true);
        }
        if self.too_large {
            return Some(false);
        }
        self.scene.as_ref().map(|_| {
            self.geometry
                .is_none_or(|current| current.revision < confirmed.revision)
        })
    }

    pub(crate) fn reopen_observation(&mut self) -> bool {
        if self.worker.is_none() {
            return false;
        }
        self.scene = None;
        self.geometry = None;
        self.viewport
            .send_modify(|viewport| viewport.observation += 1);
        true
    }

    pub(crate) fn geometry(&self) -> Option<DisplayGeometry> {
        self.scene.as_ref().and(self.geometry)
    }
}

fn desired_size(size: Size, foreground: bool, activation: u64) -> Option<Sizing> {
    (foreground && viewport_pixels(size).is_ok()).then_some(Sizing { size, activation })
}

async fn observe(
    endpoint: &Endpoint,
    publisher: &Publisher<Update>,
    target: &DisplayTarget,
    sizes: watch::Receiver<Viewport>,
) -> Result<()> {
    let mut observation = sizes.borrow().observation;
    let mut stream = endpoint
        .open_display(target.clone(), &publisher.cancellation)
        .await?;
    loop {
        let geometry = stream.geometry;
        let client = tokio::select! {
            biased;
            _ = publisher.cancellation.cancelled() => return Ok(()),
            _ = endpoint.wait_revoked() => return Ok(()),
            client = Client::connect_with_cursor(stream, None, CursorMode::ServerPainted) => client.context("negotiating display observation")?,
        };
        if !present(
            endpoint,
            publisher,
            client,
            sizes.clone(),
            geometry,
            observation,
        )
        .await?
        {
            return Ok(());
        }
        observation = sizes.borrow().observation;
        stream = endpoint
            .reopen_display(target.clone(), &publisher.cancellation)
            .await?;
    }
}

async fn send_sizes(
    endpoint: &Endpoint,
    publisher: &Publisher<Update>,
    target: &DisplayTarget,
    mut desired: watch::Receiver<Option<Sizing>>,
) -> Result<()> {
    'activations: loop {
        let activation = loop {
            let request = *desired.borrow_and_update();
            if let Some(request) = request {
                break request.activation;
            }
            if desired.changed().await.is_err() {
                return Ok(());
            }
        };
        let open = endpoint.open_viewport(target.clone(), &publisher.cancellation);
        tokio::pin!(open);
        let mut stream = loop {
            tokio::select! {
                biased;
                changed = desired.changed() => {
                    if changed.is_err() {
                        return Ok(());
                    }
                    if desired.borrow_and_update().is_none_or(|size| size.activation != activation) {
                        continue 'activations;
                    }
                }
                result = &mut open => break result?,
            }
        };
        let mut sent = None;
        loop {
            let Some(request) = *desired.borrow_and_update() else {
                break;
            };
            if request.activation != activation {
                break;
            }
            if sent != Some(request.size) {
                stream.write_all(&encode_viewport(request.size)).await?;
                sent = Some(request.size);
            }
            tokio::select! {
                biased;
                changed = desired.changed() => {
                    if changed.is_err() {
                        return Ok(());
                    }
                }
                ended = stream.read_u8() => {
                    ended.context("managed display sizing stream ended")?;
                    bail!("unexpected managed display sizing stream data");
                }
            }
        }
    }
}

struct Update {
    viewport: Viewport,
    geometry: Option<DisplayGeometry>,
    presentation: Present,
}

enum Present {
    WaitingForBaseline,
    Reopen,
    SizingFailed(anyhow::Error),
    TooLarge,
    Tiles {
        fit: Fit,
        baseline: bool,
        tiles: Vec<ChangedTile>,
    },
}

enum Plan {
    Unavailable(Option<Present>),
    Image {
        fit: Fit,
        damage: TileDamage,
        baseline: bool,
        pending: bool,
    },
}

impl Plan {
    fn new(source: Option<SourceSize>, viewport: Size) -> Self {
        let Some(source) = source else {
            return Self::Unavailable(Some(Present::WaitingForBaseline));
        };
        let Some(fit) = Fit::new((source.width.into(), source.height.into()), viewport) else {
            return Self::Unavailable(Some(Present::TooLarge));
        };
        Self::Image {
            fit,
            damage: TileDamage::new(fit),
            baseline: true,
            pending: true,
        }
    }

    fn pending(&self, frame: Option<Frame<'_>>) -> bool {
        match self {
            Self::Unavailable(notice) => notice.is_some(),
            Self::Image { pending, .. } => *pending && frame.is_some(),
        }
    }

    fn rasterize(&mut self, frame: Option<Frame<'_>>) -> Result<Option<Present>> {
        let (fit, damage, baseline, pending) = match self {
            Self::Unavailable(notice) => return Ok(notice.take()),
            Self::Image {
                fit,
                damage,
                baseline,
                pending,
            } => (fit, damage, baseline, pending),
        };
        let Some(frame) = frame else {
            // A canceled wait can have applied only part of an RFB update.
            return Ok(None);
        };
        // Renderer resources are scoped by attachment and pane, not by each
        // observer's connection. Never reuse a generation after opening again.
        static GENERATION: AtomicU64 = AtomicU64::new(1);
        let generation = GENERATION
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                value.checked_add(1)
            })
            .ok()
            .context("graphical image generation exhausted")?;
        let tiles = damage.rasterize(frame.rgba(), PixelFormat::Rgba, generation)?;
        *pending = false;
        Ok((!tiles.is_empty()).then(|| Present::Tiles {
            fit: *fit,
            baseline: std::mem::take(baseline),
            tiles,
        }))
    }
}

/// Consume completed RFB messages even when the presentation slot is full. Only
/// occupied tile coordinates accumulate; never queue snapshots or drop an RFB delta.
async fn present(
    endpoint: &Endpoint,
    publisher: &Publisher<Update>,
    mut client: Client,
    mut viewport: watch::Receiver<Viewport>,
    geometry: Option<DisplayGeometry>,
    observation: u64,
) -> Result<bool> {
    let handshake = client.size();
    if geometry
        .is_some_and(|stamp| (stamp.width, stamp.height) != (handshake.width, handshake.height))
    {
        return Ok(true);
    }
    let mut size = *viewport.borrow_and_update();
    if size.observation != observation {
        return Ok(true);
    }
    let mut source = None;
    let mut plan = Plan::Unavailable(None);
    loop {
        let pending = plan.pending(client.frame());
        tokio::select! {
            biased;
            _ = publisher.cancellation.cancelled() => return Ok(false),
            _ = endpoint.wait_revoked() => return Ok(false),
            changed = viewport.changed() => {
                if changed.is_err() {
                    return Ok(false);
                }
                size = *viewport.borrow_and_update();
                if size.observation != observation {
                    return Ok(true);
                }
                plan = Plan::new(source, size.size);
            }
            slot = publisher.reserve(endpoint), if pending => {
                let Some(slot) = slot else { return Ok(false) };
                if let Some(update) = plan.rasterize(client.frame())?
                    && !slot.publish(Ok(Update { viewport: size, geometry, presentation: update }))
                {
                    return Ok(false);
                }
            }
            update = client.next_update() => {
                let update = update.context("reading graphical pane update")?;
                let observed = update.frame.map(Frame::size);
                if update.resized && geometry.is_some() {
                    if let Some(slot) = publisher.reserve(endpoint).await {
                        slot.publish(Ok(Update { viewport: size, geometry: None, presentation: Present::Reopen }));
                    }
                    return Ok(true);
                }
                if update.resized || update.size_changed || source != observed {
                    source = observed;
                    plan = Plan::new(source, size.size);
                } else if let Plan::Image { damage, pending, .. } = &mut plan {
                    for region in update.regions {
                        let (x, y) = (u32::from(region.x), u32::from(region.y));
                        damage.damage(x..x + u32::from(region.width), y..y + u32::from(region.height));
                    }
                    *pending |= !update.regions.is_empty();
                }
            }
        }
    }
}
