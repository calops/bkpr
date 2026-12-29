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
    pixel_view::{self, Complete, Fit, TileDamage},
};
use std::{
    os::fd::{AsFd, BorrowedFd},
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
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

#[derive(Default)]
struct Pressure {
    scope: Option<(Viewport, u64)>,
    requested: Option<u64>,
    crops: Mutex<Option<Complete>>,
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
    pressure: watch::Sender<Pressure>,
    source: u64,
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
        let (pressure, presentation) = watch::channel(Pressure::default());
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
                    let observe = observe(&endpoint, &publisher, &target, sizes, presentation);
                    let sizing = async {
                        if let Some(desired) = desired
                            && let Err(error) =
                                send_sizes(&endpoint, &publisher, &target, desired).await
                            && let Some(slot) = publisher.reserve(&endpoint).await
                        {
                            slot.publish(Ok(Update {
                                viewport: initial,
                                source: 0,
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
            pressure,
            source: 0,
            sizing,
            activation: 1,
            worker: Some(worker),
            scene: None,
            geometry: None,
            too_large: false,
        })
    }

    pub(crate) fn resize(&mut self, size: Size, foreground: bool, activate: bool) {
        if let Some(sizing) = &self.sizing {
            sizing.send_if_modified(|current| {
                let active = foreground && (activate || current.is_some());
                if activate {
                    self.activation += 1;
                }
                let next = desired_size(size, active, self.activation);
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
            self.pressure.send_replace(Pressure::default());
            self.scene = None;
            self.geometry = None;
            self.too_large = false;
        }
    }

    pub(crate) fn wake_fd(&self) -> Option<BorrowedFd<'_>> {
        self.worker.as_ref().map(|worker| worker.wake.as_fd())
    }

    pub(crate) fn poll(&mut self, transports: &mut Vec<PreparedTransport>) -> Result<Poll> {
        let Some(update) = self.worker.as_mut().and_then(Observer::next) else {
            return Ok(Poll::Updated);
        };
        let update = match update {
            Ok(update) => update,
            Err(error) => {
                self.worker = None;
                self.pressure.send_replace(Pressure::default());
                self.scene = None;
                self.geometry = None;
                return Err(error);
            }
        };
        match update.presentation {
            Present::Reopen => {
                self.pressure.send_replace(Pressure::default());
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
        if self.source != update.source {
            self.pressure.send_replace(Pressure::default());
            self.source = update.source;
        }
        self.geometry = update.geometry;
        self.too_large = matches!(update.presentation, Present::TooLarge);
        match update.presentation {
            Present::Reopen | Present::SizingFailed(_) => {
                unreachable!("status handled before viewport checks")
            }
            Present::WaitingForBaseline | Present::TooLarge => self.scene = None,
            Present::Pixels {
                fit,
                baseline,
                pixels,
            } => {
                if baseline {
                    self.scene = Some(pixel_view::View::new(fit));
                }
                if let Some(scene) = self.scene.as_mut() {
                    scene.apply(pixels, transports);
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

    pub(crate) fn sync_pressure(&self) {
        let Some(scene) = &self.scene else { return };
        let current = self.pressure.borrow();
        if scene.needs_fixed_tiles() {
            let Some(generation) = scene.adaptive_generation() else {
                return;
            };
            if current.requested == Some(generation) {
                return;
            }
            drop(current);
            self.pressure.send_replace(Pressure {
                scope: Some((*self.viewport.borrow(), self.source)),
                requested: Some(generation),
                crops: Mutex::new(scene.complete_crops()),
            });
        } else if current.scope.is_some() {
            drop(current);
            self.pressure.send_replace(Pressure::default());
        }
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
        self.pressure.send_replace(Pressure::default());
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
    presentation: watch::Receiver<Pressure>,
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
            client = async {
                if geometry.is_some() {
                    // This stamp is available only on the broker's managed TigerVNC path.
                    Client::connect_with_overlap(stream, None, CursorMode::ServerPainted).await
                } else {
                    Client::connect_with_cursor(stream, None, CursorMode::ServerPainted).await
                }
            } => client.context("negotiating display observation")?,
        };
        if !present(
            endpoint,
            publisher,
            client,
            sizes.clone(),
            presentation.clone(),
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
        loop {
            if desired.borrow_and_update().is_some() {
                break;
            }
            if desired.changed().await.is_err() {
                return Ok(());
            }
        }
        let open = endpoint.open_viewport(target.clone(), &publisher.cancellation);
        tokio::pin!(open);
        let mut stream = loop {
            tokio::select! {
                biased;
                changed = desired.changed() => {
                    if changed.is_err() {
                        return Ok(());
                    }
                    if desired.borrow_and_update().is_none() {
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
            if sent != Some(request) {
                let activate =
                    sent.is_some_and(|previous: Sizing| request.activation != previous.activation);
                stream
                    .write_all(&encode_viewport(request.size, activate))
                    .await?;
                sent = Some(request);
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
    source: u64,
    geometry: Option<DisplayGeometry>,
    presentation: Present,
}

enum Present {
    WaitingForBaseline,
    Reopen,
    SizingFailed(anyhow::Error),
    TooLarge,
    Pixels {
        fit: Fit,
        baseline: bool,
        pixels: pixel_view::PixelUpdate,
    },
}

enum Plan {
    Unavailable(Option<Present>),
    Image {
        fit: Fit,
        damage: TileDamage,
        baseline: bool,
        pending: bool,
        last: u64,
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
            last: 0,
        }
    }

    fn pending(&self, frame: Option<Frame<'_>>) -> bool {
        match self {
            Self::Unavailable(notice) => notice.is_some(),
            Self::Image { pending, .. } => *pending && frame.is_some(),
        }
    }

    fn rasterize(
        &mut self,
        rgba: Option<&[u8]>,
        crops: &mut Option<Complete>,
    ) -> Result<Option<Present>> {
        let (fit, damage, baseline, pending, last) = match self {
            Self::Unavailable(notice) => return Ok(notice.take()),
            Self::Image {
                fit,
                damage,
                baseline,
                pending,
                last,
            } => (fit, damage, baseline, pending, last),
        };
        let generation = next_generation()?;
        let pixels = if let Some(rgba) = rgba {
            crops.take();
            *pending = false;
            damage.rasterize(rgba, PixelFormat::Rgba, generation)?
        } else if let Some(crops) = crops.take() {
            // The transport can be in the middle of mutating its framebuffer.
            // Compact only the exact last complete worker publication.
            debug_assert_eq!(crops.generation(), *last);
            let (format, packed) = crops.packed();
            let update = damage.rasterize(&packed, format, generation)?;
            damage.invalidate();
            *pending = true;
            update
        } else {
            return Ok(None);
        };
        if pixels.is_some() {
            *last = generation;
        }
        Ok(pixels.map(|pixels| Present::Pixels {
            fit: *fit,
            baseline: std::mem::take(baseline),
            pixels,
        }))
    }

    fn select_tiles(&mut self, fixed: bool, crops: Option<Complete>) -> Option<Complete> {
        let Self::Image {
            damage,
            pending,
            last,
            ..
        } = self
        else {
            return None;
        };
        damage.set_fixed(fixed);
        *pending |= fixed;
        crops.filter(|crops| crops.generation() == *last)
    }
}

// Renderer resources are scoped by attachment and pane, not by each observer.
pub(crate) fn next_generation() -> Result<u64> {
    static GENERATION: AtomicU64 = AtomicU64::new(1);
    GENERATION
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
            value.checked_add(1)
        })
        .ok()
        .context("graphical image generation exhausted")
}

/// Consume completed RFB messages even when the presentation slot is full.
/// Coalesce damage against the latest complete pixels without dropping any RFB delta.
async fn present(
    endpoint: &Endpoint,
    publisher: &Publisher<Update>,
    mut client: Client,
    mut viewport: watch::Receiver<Viewport>,
    mut presentation: watch::Receiver<Pressure>,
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
    let mut source_generation = 0;
    let mut crops = None;
    let mut plan = Plan::Unavailable(None);
    loop {
        let pending = crops.is_some() || plan.pending(client.frame());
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
                crops = None;
            }
            pressure = presentation.changed() => {
                if pressure.is_err() {
                    return Ok(false);
                }
                let pressure = presentation.borrow_and_update();
                let fixed = pressure.scope == Some((size, source_generation));
                let snapshot = fixed.then(|| pressure.crops.lock().unwrap().take()).flatten();
                crops = plan.select_tiles(fixed, snapshot);
            }
            slot = publisher.reserve(endpoint), if pending => {
                let Some(slot) = slot else { return Ok(false) };
                if let Some(update) = plan.rasterize(client.frame().map(Frame::rgba), &mut crops)?
                    && !slot.publish(Ok(Update { viewport: size, source: source_generation, geometry, presentation: update }))
                {
                    return Ok(false);
                }
            }
            update = client.next_update() => {
                let update = match update {
                    Err(bkpr_rfb::Error::RebaselineRequired) => {
                        if let Some(slot) = publisher.reserve(endpoint).await {
                            slot.publish(Ok(Update { viewport: size, source: source_generation, geometry: None, presentation: Present::Reopen }));
                        }
                        return Ok(true);
                    }
                    result => result.context("reading graphical pane update")?,
                };
                let observed = update.frame.map(Frame::size);
                if update.resized || update.size_changed || source != observed {
                    source = observed;
                    source_generation = next_generation()?;
                    plan = Plan::new(source, size.size);
                    crops = None;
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

#[cfg(test)]
mod tests {
    use super::*;
    use bkpr_tui_framework::{ColorProbe, Rect};

    #[test]
    fn adaptive_damage_compacts_only_the_latest_complete_publication_during_partial_rfb() {
        let size = Size {
            cols: 32,
            rows: 8,
            cell_width: 8,
            cell_height: 16,
        };
        let source = SourceSize {
            width: 256,
            height: 128,
        };
        let mut plan = Plan::new(Some(source), size);
        let mut rgba = vec![255; 256 * 128 * 4];
        let fit = Fit::new((256, 128), size).unwrap();
        let mut view = pixel_view::View::new(fit);
        let mut crops = None;
        let apply = |view: &mut pixel_view::View, update: Option<Present>, expected_baseline| {
            let Some(Present::Pixels {
                pixels, baseline, ..
            }) = update
            else {
                panic!("expected complete pixels");
            };
            assert_eq!(baseline, expected_baseline);
            view.apply(pixels, &mut Vec::new());
        };
        apply(
            &mut view,
            plan.rasterize(Some(&rgba), &mut crops).unwrap(),
            true,
        );
        let damage = |plan: &mut Plan, y| {
            let Plan::Image {
                damage, pending, ..
            } = plan
            else {
                unreachable!()
            };
            damage.damage(0..256, y..y + 16);
            *pending = true;
        };
        damage(&mut plan, 16);
        rgba[256 * 16 * 4..256 * 32 * 4].fill(42);
        apply(
            &mut view,
            plan.rasterize(Some(&rgba), &mut crops).unwrap(),
            false,
        );
        let stale = view.complete_crops().expect("first band");
        damage(&mut plan, 80);
        rgba[256 * 80 * 4..256 * 96 * 4].fill(73);
        apply(
            &mut view,
            plan.rasterize(Some(&rgba), &mut crops).unwrap(),
            false,
        );

        crops = plan.select_tiles(true, Some(stale));
        assert!(plan.rasterize(None, &mut crops).unwrap().is_none());
        crops = plan.select_tiles(true, view.complete_crops());
        apply(&mut view, plan.rasterize(None, &mut crops).unwrap(), false);
        let assert_exact_tiles = |view: &pixel_view::View, rgba: &[u8]| {
            let rect = Rect {
                x: 0,
                y: 0,
                width: 32,
                height: 8,
            };
            let host = ColorProbe::default();
            let frame = view.surface("view", rect, size, &host).unwrap().frame;
            assert_eq!(frame.placements.len(), 2);
            for placement in &frame.placements {
                let image = frame
                    .images
                    .iter()
                    .find(|image| {
                        image.id == placement.image_id && image.generation == placement.generation
                    })
                    .unwrap();
                let x = placement.col as usize * 8 + placement.offset_x as usize;
                let y = placement.row as usize * 16 + placement.offset_y as usize;
                for (offset, row) in image.pixels.chunks_exact(128 * 4).enumerate() {
                    let start = ((y + offset) * 256 + x) * 4;
                    assert_eq!(row, &rgba[start..start + 128 * 4]);
                }
            }
        };
        assert_exact_tiles(&view, &rgba);
        rgba[(256 * 119 + 200) * 4..(256 * 119 + 201) * 4].copy_from_slice(&[1, 2, 3, 255]);
        apply(
            &mut view,
            plan.rasterize(Some(&rgba), &mut crops).unwrap(),
            false,
        );
        assert_exact_tiles(&view, &rgba);
    }
}
