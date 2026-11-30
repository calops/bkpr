//! Worker-side attachment loading and retained history-preview resources.

use crate::transport::Endpoint;
use anyhow::{Context, Result, ensure};
use bkpr_protocol::{
    Frame, Image, ImageLayer, ImageSource, ImageSourceEncoding, Operation, Payload, PixelFormat,
    Placement, Size,
    channels::{
        AttachmentId, ChannelId, ChannelRequest, ChannelResponse, MAX_THUMBNAIL_BYTES,
        MAX_THUMBNAIL_DIMENSION,
    },
    image_source::decode_png_rgba,
};
use bkpr_tui_framework::{PreparedTransport, image_viewer::fit_pixels, tile};
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

const MAX_ENTRIES: usize = 64;

/// Preview box within a tile in scene cells, before vertical viewport clipping.
pub(super) struct PreviewArea {
    /// First column of the preview box.
    pub(super) col: u16,
    /// First row relative to the history viewport; may be above it.
    pub(super) row: i32,
    /// Width before clipping at the right scene edge.
    pub(super) columns: u16,
    /// Full box height, including rows scrolled out of view.
    pub(super) rows: u16,
}

// A stable scene surface can outlive any chat cache or channel selection.
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

/// Immutable canonical raster and its prepared Kitty payload, produced off the UI thread.
pub(super) struct Loaded {
    image: Arc<Image>,
    transport: PreparedTransport,
}

/// Request only a bounded preview through the owning endpoint and decode it on a worker.
pub(super) fn load(
    endpoint: &Endpoint,
    channel_id: ChannelId,
    attachment_id: AttachmentId,
) -> Result<Loaded> {
    let response = endpoint.checked_payload(Operation::Channels {
        request: ChannelRequest::GetAttachmentThumbnail {
            channel_id,
            attachment_id: attachment_id.clone(),
        },
    })?;
    let Payload::Channels(ChannelResponse::AttachmentThumbnail {
        attachment_id: returned,
        bytes,
    }) = response
    else {
        anyhow::bail!("unexpected channel thumbnail reply");
    };
    ensure!(returned == attachment_id, "unexpected thumbnail identity");
    decode(&bytes.context("no thumbnail available")?)
}

fn decode(bytes: &[u8]) -> Result<Loaded> {
    ensure!(
        (1..=MAX_THUMBNAIL_BYTES).contains(&bytes.len()),
        "thumbnail byte limit"
    );
    let dimensions = bytes
        .strip_prefix(b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR")
        .and_then(|header| header.get(..8))
        .context("missing PNG dimensions")?;
    let width = u32::from_be_bytes(dimensions[..4].try_into()?);
    let height = u32::from_be_bytes(dimensions[4..].try_into()?);
    ensure!(
        (1..=MAX_THUMBNAIL_DIMENSION).contains(&width)
            && (1..=MAX_THUMBNAIL_DIMENSION).contains(&height),
        "thumbnail dimensions exceed limits"
    );
    let format = PixelFormat::Rgba;
    let len = width as usize * height as usize * format.bytes_per_pixel();
    let pixels = decode_png_rgba(bytes, width, height, format, len)?;
    let generation = NEXT_GENERATION
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
            value.checked_add(1)
        })
        .ok()
        .context("chat image generations exhausted")?;
    let png = Arc::from(bytes);
    let image = Arc::new(Image {
        id: 1,
        generation,
        width,
        height,
        format,
        pixels,
        source: Some(Arc::new(ImageSource {
            encoding: ImageSourceEncoding::Png,
            bytes: Arc::clone(&png),
        })),
    });
    let transport = PreparedTransport::from_verified_png(&image, png);
    Ok(Loaded { image, transport })
}

struct Slot {
    last_visible: u64,
    state: State,
}

enum State {
    Pending,
    Ready(Arc<Image>),
    Fallback,
}

/// Bounded previews for one endpoint's live authority. Each entry admits at
/// most one worker and retains at most one protocol-bounded raster and PNG.
#[derive(Default)]
pub(super) struct Cache {
    channels: HashMap<ChannelId, HashMap<AttachmentId, Slot>>,
    frame: u64,
    count: usize,
}

impl Cache {
    /// Start rebuilding the history graphics frame. Appended resources are pinned
    /// until the next rebuild, so simultaneous visible attachments cannot evict each other.
    pub(super) fn start_frame(&mut self) {
        self.frame = self.frame.wrapping_add(1);
    }

    /// Reserve one worker job for a visible, previously uncached attachment.
    pub(super) fn begin(&mut self, channel: &ChannelId, attachment: &AttachmentId) -> bool {
        let frame = self.frame;
        if let Some(slot) = self.slot(channel, attachment) {
            slot.last_visible = frame;
            return false;
        }
        if self.count >= MAX_ENTRIES && !self.evict() {
            return false;
        }
        let slot = Slot {
            last_visible: frame,
            state: State::Pending,
        };
        if let Some(entries) = self.channels.get_mut(channel) {
            entries.insert(attachment.clone(), slot);
        } else {
            self.channels
                .insert(channel.clone(), HashMap::from([(attachment.clone(), slot)]));
        }
        self.count += 1;
        true
    }

    /// Release a reservation for which no job was admitted and no result will arrive.
    pub(super) fn cancel(&mut self, channel: &ChannelId, attachment: &AttachmentId) {
        let Some(entries) = self.channels.get_mut(channel) else {
            return;
        };
        if !entries
            .get(attachment)
            .is_some_and(|slot| matches!(slot.state, State::Pending))
        {
            return;
        }
        entries.remove(attachment);
        if entries.is_empty() {
            self.channels.remove(channel);
        }
        self.count -= 1;
    }

    /// Publish the result of an admitted job. Register a returned payload with
    /// the terminal guard before submitting any frame that uses its image.
    pub(super) fn finish(
        &mut self,
        channel: &ChannelId,
        attachment: &AttachmentId,
        result: Result<Loaded>,
    ) -> Option<PreparedTransport> {
        let slot = self.slot(channel, attachment)?;
        if !matches!(slot.state, State::Pending) {
            return None;
        }
        let loaded = result.ok();
        if let Some(Loaded { image, transport }) = loaded {
            slot.state = State::Ready(image);
            Some(transport)
        } else {
            slot.state = State::Fallback;
            None
        }
    }

    /// Add a ready preview to the history-local graphics frame. A negative row
    /// leaves partially scrolled images to ordinary scene clipping.
    pub(super) fn append(
        &mut self,
        frame: &mut Frame,
        channel: &ChannelId,
        attachment: &AttachmentId,
        area: PreviewArea,
    ) {
        let visible_frame = self.frame;
        let Some(slot) = self.slot(channel, attachment) else {
            return;
        };
        if area.row >= i32::from(frame.size.rows) || area.row + i32::from(area.rows) <= 0 {
            return;
        }
        slot.last_visible = visible_frame;
        let State::Ready(image) = &slot.state else {
            return;
        };
        let Some(placement) = placement(image, frame.size, area) else {
            return;
        };
        if !frame.images.iter().any(|entry| Arc::ptr_eq(entry, image)) {
            frame.images.push(Arc::clone(image));
        }
        frame.placements.push(placement);
    }

    fn slot(&mut self, channel: &ChannelId, attachment: &AttachmentId) -> Option<&mut Slot> {
        self.channels.get_mut(channel)?.get_mut(attachment)
    }

    fn evict(&mut self) -> bool {
        let evictable =
            |slot: &Slot| slot.last_visible != self.frame && !matches!(slot.state, State::Pending);
        let Some(oldest) = self
            .channels
            .values()
            .flat_map(HashMap::values)
            .filter(|slot| evictable(slot))
            .map(|slot| slot.last_visible)
            .min()
        else {
            return false;
        };
        if !self.channels.values_mut().any(|entries| {
            entries
                .extract_if(|_, slot| slot.last_visible == oldest && evictable(slot))
                .next()
                .is_some()
        }) {
            return false;
        }
        self.count -= 1;
        self.channels.retain(|_, entries| !entries.is_empty());
        true
    }
}

fn placement(image: &Image, size: Size, area: PreviewArea) -> Option<Placement> {
    let max_width = u32::from(area.columns).checked_mul(size.cell_width)?;
    let max_height = u32::from(area.rows).checked_mul(size.cell_height)?;
    let cell = [size.cell_width, size.cell_height];
    if cell.contains(&0) {
        return None;
    }
    let inset = tile::face_inset(cell[0], cell[1]);
    let radius = tile::corner_radius(cell[0], cell[1]);
    let space = [max_width, max_height];
    let fit = |align| {
        let horizontal = fit_in_face(image, space, cell, [inset + radius, inset], align);
        let vertical = fit_in_face(image, space, cell, [inset, inset + radius], align);
        horizontal
            .into_iter()
            .chain(vertical)
            .max_by_key(|(_, [width, height])| u64::from(*width) * u64::from(*height))
    };
    // Native Kitty scaling needs both trailing edges on cell boundaries.
    // Tiny tiles may have no interior cell boundary; use ordinary projection there.
    let ([x, y], [width, height]) = fit(true).or_else(|| fit(false))?;
    let col = i32::from(area.col) + (x / cell[0]) as i32;
    let row = area.row.checked_add((y / cell[1]) as i32)?;
    let [offset_x, offset_y] = [x % cell[0], y % cell[1]];
    let left = i64::from(col) * i64::from(cell[0]) + i64::from(offset_x);
    let top = i64::from(row) * i64::from(cell[1]) + i64::from(offset_y);
    if left >= i64::from(size.cols) * i64::from(cell[0])
        || top >= i64::from(size.rows) * i64::from(cell[1])
        || top + i64::from(height) <= 0
    {
        return None;
    }
    Some(Placement {
        image_id: image.id,
        generation: image.generation,
        placement_id: 0,
        col,
        row,
        offset_x,
        offset_y,
        width,
        height,
        source_x: 0,
        source_y: 0,
        source_width: image.width,
        source_height: image.height,
        layer: ImageLayer::BelowText,
        z: -1,
    })
}

fn fit_in_face(
    image: &Image,
    space: [u32; 2],
    cell: [u32; 2],
    lower: [u32; 2],
    align: bool,
) -> Option<([u32; 2], [u32; 2])> {
    let mut upper = [
        space[0].checked_sub(lower[0])?,
        space[1].checked_sub(lower[1])?,
    ];
    if align {
        for axis in 0..2 {
            upper[axis] -= upper[axis] % cell[axis];
        }
    }
    let (width, height) = fit_pixels(
        image,
        upper[0].checked_sub(lower[0])?,
        upper[1].checked_sub(lower[1])?,
    )?;
    let extent = [width, height];
    let start = std::array::from_fn(|axis| {
        let center = (space[axis] - extent[axis]) / 2;
        if !align {
            return center;
        }
        let cell = u64::from(cell[axis]);
        let extent = u64::from(extent[axis]);
        let min_end = (u64::from(lower[axis]) + extent).div_ceil(cell);
        let max_end = u64::from(upper[axis]) / cell;
        let center_end = (u64::from(center) + extent + cell / 2) / cell;
        (center_end.clamp(min_end, max_end) * cell - extent) as u32
    });
    Some((start, extent))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_partly_visible_preview_preserves_scale_and_the_unclipped_placement() {
        let image = Image {
            id: 1,
            generation: 2,
            width: 160,
            height: 90,
            format: PixelFormat::Rgba,
            pixels: vec![],
            source: None,
        };
        let size = Size {
            cols: 20,
            rows: 10,
            cell_width: 10,
            cell_height: 20,
        };
        let area = |row| PreviewArea {
            col: 2,
            row,
            columns: 6,
            rows: 3,
        };
        let full = placement(&image, size, area(0)).unwrap();
        let preview = placement(&image, size, area(-1)).unwrap();
        assert_eq!((preview.width, preview.height), (48, 27));
        assert_eq!((preview.width, preview.height), (full.width, full.height));
        assert_eq!((preview.col, preview.row), (full.col, full.row - 1));
        assert_eq!(
            (preview.offset_x, preview.offset_y),
            (full.offset_x, full.offset_y)
        );
        assert_eq!((preview.source_width, preview.source_height), (160, 90));
        assert_eq!((preview.width + preview.offset_x) % size.cell_width, 0);
        assert_eq!((preview.height + preview.offset_y) % size.cell_height, 0);
        assert!(placement(&image, size, area(-2)).is_none());
    }

    #[test]
    fn tall_preview_respects_the_inset_and_rounded_corners() {
        let image = Image {
            id: 1,
            generation: 1,
            width: 40,
            height: 80,
            format: PixelFormat::Rgba,
            pixels: vec![],
            source: None,
        };
        let size = Size {
            cols: 6,
            rows: 3,
            cell_width: 10,
            cell_height: 22,
        };
        let area = PreviewArea {
            col: 0,
            row: 0,
            columns: 6,
            rows: 3,
        };
        let face_width = u32::from(area.columns) * size.cell_width;
        let face_height = u32::from(area.rows) * size.cell_height;
        let p = placement(&image, size, area).unwrap();
        let left = p.col as u32 * size.cell_width + p.offset_x;
        let top = p.row as u32 * size.cell_height + p.offset_y;
        let inset = tile::face_inset(size.cell_width, size.cell_height);
        let radius = tile::corner_radius(size.cell_width, size.cell_height);
        let right = face_width - left - p.width;
        let bottom = face_height - top - p.height;
        assert!(left.min(right).min(top).min(bottom) >= inset);
        assert!(left.min(right).max(top.min(bottom)) >= inset + radius);
        assert_eq!((p.width + p.offset_x) % size.cell_width, 0);
        assert_eq!((p.height + p.offset_y) % size.cell_height, 0);
        assert!(p.height.abs_diff(p.width * 2) <= 1);
        assert_eq!(
            (p.source_width, p.source_height),
            (image.width, image.height)
        );
    }

    #[test]
    fn one_column_preview_uses_the_inner_pixels_without_native_alignment() {
        let image = Image {
            id: 1,
            generation: 1,
            width: 6,
            height: 30,
            format: PixelFormat::Rgba,
            pixels: vec![],
            source: None,
        };
        let size = Size {
            cols: 1,
            rows: 3,
            cell_width: 10,
            cell_height: 22,
        };
        let area = PreviewArea {
            col: 0,
            row: 0,
            columns: 1,
            rows: 3,
        };
        let preview = placement(&image, size, area).unwrap();
        assert_eq!((preview.width, preview.height), (6, 30));
        assert_eq!(preview.offset_x, 2);
    }

    #[test]
    fn a_failed_preview_does_not_reload_or_block_another_channel() {
        let mut cache = Cache::default();
        let channel = ChannelId("one".into());
        let other = ChannelId("two".into());
        let attachment = AttachmentId("attachment".into());
        assert!(cache.begin(&channel, &attachment));
        assert!(!cache.begin(&channel, &attachment));
        assert!(
            cache
                .finish(
                    &channel,
                    &attachment,
                    Err(anyhow::anyhow!("decode failure"))
                )
                .is_none()
        );
        cache.start_frame();
        assert!(!cache.begin(&channel, &attachment));
        assert!(cache.begin(&other, &attachment));
        cache.cancel(&other, &attachment);
        assert!(cache.begin(&other, &attachment));
    }

    #[test]
    fn cache_backs_off_at_capacity_and_evicts_only_inactive_completed_entries() {
        let mut cache = Cache::default();
        let channel = ChannelId("channel".into());
        let keys: Vec<_> = (0..MAX_ENTRIES)
            .map(|index| AttachmentId(index.to_string()))
            .collect();
        for key in &keys {
            assert!(cache.begin(&channel, key));
        }
        let next = AttachmentId("next".into());
        cache.start_frame();
        assert!(!cache.begin(&channel, &next));
        let first = &keys[0];
        assert!(
            cache
                .finish(&channel, first, Err(anyhow::anyhow!("no thumbnail")))
                .is_none()
        );
        assert!(cache.begin(&channel, &next));
        assert!(!cache.begin(&channel, &keys[1]));
    }
}
