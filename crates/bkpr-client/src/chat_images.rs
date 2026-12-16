//! Worker-side attachment loading and retained history-preview resources.

use crate::transport::Endpoint;
use anyhow::{Context, Result, ensure};
use bkpr_protocol::{
    Image, ImageSource, ImageSourceEncoding, Operation, Payload, PixelFormat,
    channels::{
        AttachmentId, ChannelId, ChannelRequest, ChannelResponse, MAX_THUMBNAIL_BYTES,
        MAX_THUMBNAIL_DIMENSION,
    },
    image_source::decode_png_rgba,
};
use bkpr_tui_framework::PreparedTransport;
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

const MAX_ENTRIES: usize = 64;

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
) -> Result<Option<Loaded>> {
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
    Ok(bytes.and_then(|bytes| decode(&bytes).ok()))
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

#[cfg(test)]
pub(super) fn ready_png() -> Loaded {
    decode(&[
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 2, 0, 0, 0, 2, 8, 2,
        0, 0, 0, 253, 212, 154, 115, 0, 0, 0, 18, 73, 68, 65, 84, 120, 156, 99, 144, 208, 114, 255,
        255, 255, 63, 3, 132, 2, 0, 41, 168, 7, 13, 247, 187, 55, 75, 0, 0, 0, 0, 73, 69, 78, 68,
        174, 66, 96, 130,
    ])
    .unwrap()
}

struct Slot {
    last_visible: u64,
    visit: u64,
    state: State,
}

impl Slot {
    fn observe(&mut self, frame: u64) {
        if self.last_visible != frame && self.last_visible.wrapping_add(1) != frame {
            self.visit = frame;
        }
        self.last_visible = frame;
    }
}

enum State {
    Pending { visit: u64 },
    Retry { visit: u64 },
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

    /// Reserve one worker job for an uncached attachment or a new visible visit
    /// after a transient failure. Repaints during the same visit do not retry.
    pub(super) fn begin(&mut self, channel: &ChannelId, attachment: &AttachmentId) -> bool {
        let frame = self.frame;
        if let Some(slot) = self.slot(channel, attachment) {
            slot.observe(frame);
            if matches!(slot.state, State::Retry { visit } if visit != slot.visit) {
                slot.state = State::Pending { visit: slot.visit };
                return true;
            }
            return false;
        }
        if self.count >= MAX_ENTRIES && !self.evict() {
            return false;
        }
        let slot = Slot {
            last_visible: frame,
            visit: frame,
            state: State::Pending { visit: frame },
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

    /// Publish an attempt, including a failure to admit it. Register a returned
    /// payload with the terminal guard before submitting a frame that uses it.
    pub(super) fn finish(
        &mut self,
        channel: &ChannelId,
        attachment: &AttachmentId,
        result: Result<Option<Loaded>>,
    ) -> Option<PreparedTransport> {
        let slot = self.slot(channel, attachment)?;
        let State::Pending { visit } = slot.state else {
            return None;
        };
        match result {
            Ok(Some(Loaded { image, transport })) => {
                slot.state = State::Ready(image);
                Some(transport)
            }
            Ok(None) => {
                slot.state = State::Fallback;
                None
            }
            Err(_) => {
                slot.state = State::Retry { visit };
                None
            }
        }
    }

    /// Observe a visible preview slot and borrow its immutable raster if ready.
    pub(super) fn visible(
        &mut self,
        channel: &ChannelId,
        attachment: &AttachmentId,
    ) -> Option<&Arc<Image>> {
        let visible_frame = self.frame;
        let slot = self.slot(channel, attachment)?;
        slot.observe(visible_frame);
        match &slot.state {
            State::Ready(image) => Some(image),
            _ => None,
        }
    }

    fn slot(&mut self, channel: &ChannelId, attachment: &AttachmentId) -> Option<&mut Slot> {
        self.channels.get_mut(channel)?.get_mut(attachment)
    }

    fn evict(&mut self) -> bool {
        let evictable = |slot: &Slot| {
            slot.last_visible != self.frame && !matches!(slot.state, State::Pending { .. })
        };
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn immutable_no_preview_stays_cached_and_does_not_block_another_channel() {
        let mut cache = Cache::default();
        let channel = ChannelId("one".into());
        let other = ChannelId("two".into());
        let attachment = AttachmentId("attachment".into());
        assert!(cache.begin(&channel, &attachment));
        assert!(!cache.begin(&channel, &attachment));
        assert!(cache.finish(&channel, &attachment, Ok(None)).is_none());
        cache.start_frame(); // hidden
        cache.start_frame(); // visible again
        assert!(!cache.begin(&channel, &attachment));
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
        assert!(cache.finish(&channel, first, Ok(None)).is_none());
        assert!(cache.begin(&channel, &next));
        assert!(!cache.begin(&channel, &keys[1]));
    }
}
