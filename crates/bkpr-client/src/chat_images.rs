//! Worker-side attachment loading and retained workspace-chat image resources.

use crate::channel_files::TransferClient;
use crate::transport::Endpoint;
use anyhow::{Context, Result, bail, ensure};
use bkpr_protocol::{
    Image, ImageSource, ImageSourceEncoding, Operation, Payload, PixelFormat,
    channels::{
        AttachmentDescriptor, AttachmentId, AttachmentMediaType, ChannelId, ChannelRequest,
        ChannelResponse, MAX_THUMBNAIL_BYTES, MAX_THUMBNAIL_DIMENSION,
    },
};
use bkpr_tui_framework::{MAX_IMAGE_FRAME_BYTES, PreparedTransport, decode_png_rgba};
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio_util::sync::CancellationToken;

const MAX_ENTRIES: usize = 64;
const MAX_RETAINED_BYTES: usize = 128 * 1024 * 1024;
const MAX_INLINE_SOURCE_BYTES: usize = 8 * 1024 * 1024;
const MAX_INLINE_DIMENSION: u32 = 4096;
const MAX_INLINE_DECODED_BYTES: usize = MAX_IMAGE_FRAME_BYTES;
const MAX_THUMBNAIL_DECODED_BYTES: usize =
    MAX_THUMBNAIL_DIMENSION as usize * MAX_THUMBNAIL_DIMENSION as usize * 4;

// A stable scene surface can outlive any chat cache or channel selection.
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

/// Which preview role owns a chat image request and cache entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ImageClass {
    /// Ordinary attachment-card thumbnail.
    Thumbnail,
    /// Original inline PNG illustration.
    Inline,
}

/// One bounded worker request for a chat image resource.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ImageRequest {
    /// Bounded attachment-card thumbnail, never the original.
    Thumbnail,
    /// Original legacy PNG bytes fetched with `GetAttachment`.
    InlineLegacy,
    /// Original bulk PNG bytes fetched through bounded transfer authority.
    InlineFile {
        /// Descriptor-declared length used to refuse oversized sources before dispatch.
        byte_len: u32,
    },
}

impl ImageRequest {
    /// Select the original inline source path for an authorized post attachment.
    pub(super) fn inline(file: &AttachmentDescriptor) -> Self {
        match file.media_type {
            AttachmentMediaType::Png => Self::InlineLegacy,
            AttachmentMediaType::File => Self::InlineFile {
                byte_len: file.byte_len,
            },
        }
    }

    /// Cache and retention role for this request.
    pub(super) fn class(self) -> ImageClass {
        match self {
            Self::Thumbnail => ImageClass::Thumbnail,
            Self::InlineLegacy | Self::InlineFile { .. } => ImageClass::Inline,
        }
    }
}

/// One visible image slot to request, deduplicated by attachment and role.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ImageWant {
    /// Exact immutable resource identity.
    pub(super) attachment: AttachmentId,
    /// Bounded worker request for the resource.
    pub(super) request: ImageRequest,
}

/// Record a visible resource request once per painted frame.
pub(super) fn want(wanted: &mut Vec<ImageWant>, attachment: &AttachmentId, request: ImageRequest) {
    if !wanted
        .iter()
        .any(|want| &want.attachment == attachment && want.request == request)
    {
        wanted.push(ImageWant {
            attachment: attachment.clone(),
            request,
        });
    }
}

/// Immutable canonical raster and its prepared Kitty payload, produced off the UI thread.
pub(super) struct Loaded {
    image: Arc<Image>,
    transport: PreparedTransport,
}

/// Fetch one authorized preview resource on a worker thread and decode it off the UI path.
pub(super) fn load(
    endpoint: &Endpoint,
    channel: ChannelId,
    attachment: AttachmentId,
    request: ImageRequest,
    cancel: &CancellationToken,
) -> Result<Option<Loaded>> {
    check_canceled(cancel)?;
    let loaded = match request {
        ImageRequest::Thumbnail => load_thumbnail(endpoint, channel, attachment, cancel)?,
        ImageRequest::InlineLegacy => load_inline_legacy(endpoint, channel, attachment, cancel)?,
        ImageRequest::InlineFile { byte_len } => {
            load_inline_file(endpoint, channel, attachment, byte_len, cancel)?
        }
    };
    check_canceled(cancel)?;
    Ok(loaded)
}

fn check_canceled(cancel: &CancellationToken) -> Result<()> {
    if cancel.is_cancelled() {
        bail!("image preview canceled");
    }
    Ok(())
}

fn load_thumbnail(
    endpoint: &Endpoint,
    channel_id: ChannelId,
    attachment_id: AttachmentId,
    cancel: &CancellationToken,
) -> Result<Option<Loaded>> {
    check_canceled(cancel)?;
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
        bail!("unexpected channel thumbnail reply");
    };
    ensure!(returned == attachment_id, "unexpected thumbnail identity");
    check_canceled(cancel)?;
    Ok(bytes.and_then(|bytes| {
        let source: Arc<[u8]> = Arc::from(bytes.as_ref());
        decode_png(
            source,
            MAX_THUMBNAIL_BYTES,
            MAX_THUMBNAIL_DIMENSION,
            MAX_THUMBNAIL_DECODED_BYTES,
        )
        .ok()
    }))
}

fn load_inline_legacy(
    endpoint: &Endpoint,
    channel_id: ChannelId,
    attachment_id: AttachmentId,
    cancel: &CancellationToken,
) -> Result<Option<Loaded>> {
    check_canceled(cancel)?;
    let response = endpoint.checked_payload(Operation::Channels {
        request: ChannelRequest::GetAttachment {
            channel_id,
            attachment_id: attachment_id.clone(),
        },
    })?;
    let Payload::Channels(ChannelResponse::Attachment { attachment, bytes }) = response else {
        bail!("unexpected channel attachment reply");
    };
    ensure!(
        attachment.id == attachment_id,
        "unexpected attachment identity"
    );
    ensure!(
        attachment.media_type == AttachmentMediaType::Png,
        "attachment is not a legacy PNG"
    );
    if bytes.len() > MAX_INLINE_SOURCE_BYTES {
        return Ok(None);
    }
    check_canceled(cancel)?;
    let source: Arc<[u8]> = Arc::from(bytes.as_ref());
    Ok(decode_png(
        source,
        MAX_INLINE_SOURCE_BYTES,
        MAX_INLINE_DIMENSION,
        MAX_INLINE_DECODED_BYTES,
    )
    .ok())
}

fn load_inline_file(
    endpoint: &Endpoint,
    channel: ChannelId,
    attachment_id: AttachmentId,
    byte_len: u32,
    cancel: &CancellationToken,
) -> Result<Option<Loaded>> {
    if byte_len as usize > MAX_INLINE_SOURCE_BYTES {
        return Ok(None);
    }
    let Some((attachment, bytes)) = TransferClient::User(endpoint).read_file_bytes(
        &channel,
        &attachment_id,
        MAX_INLINE_SOURCE_BYTES,
        cancel,
    )?
    else {
        return Ok(None);
    };
    check_canceled(cancel)?;
    ensure!(
        attachment.id == attachment_id,
        "unexpected attachment identity"
    );
    let file = attachment
        .file
        .as_ref()
        .context("inline image omitted file metadata")?;
    ensure!(
        attachment.media_type == AttachmentMediaType::File
            && file.mime_type.eq_ignore_ascii_case("image/png")
            && !file.download_only,
        "attachment is not an inline PNG"
    );
    ensure!(
        bytes.len() == attachment.byte_len as usize,
        "attachment length mismatch"
    );
    check_canceled(cancel)?;
    let source: Arc<[u8]> = Arc::from(bytes);
    Ok(decode_png(
        source,
        MAX_INLINE_SOURCE_BYTES,
        MAX_INLINE_DIMENSION,
        MAX_INLINE_DECODED_BYTES,
    )
    .ok())
}

fn decode_png(
    source: Arc<[u8]>,
    max_source: usize,
    max_dimension: u32,
    max_decoded: usize,
) -> Result<Loaded> {
    let (width, height, pixels) =
        decode_png_rgba(source.as_ref(), max_source, max_dimension, max_decoded)
            .context("invalid PNG image")?;
    let format = PixelFormat::Rgba;
    let generation = NEXT_GENERATION
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
            value.checked_add(1)
        })
        .ok()
        .context("chat image generations exhausted")?;
    let image = Arc::new(Image {
        id: 1,
        generation,
        width,
        height,
        format,
        pixels,
        source: Some(Arc::new(ImageSource {
            encoding: ImageSourceEncoding::Png,
            bytes: Arc::clone(&source),
        })),
    });
    let transport = PreparedTransport::from_verified_png(&image, source);
    Ok(Loaded { image, transport })
}

#[cfg(test)]
pub(super) fn ready_png() -> Loaded {
    let source: &[u8] = &[
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 2, 0, 0, 0, 2, 8, 2,
        0, 0, 0, 253, 212, 154, 115, 0, 0, 0, 18, 73, 68, 65, 84, 120, 156, 99, 144, 208, 114, 255,
        255, 255, 63, 3, 132, 2, 0, 41, 168, 7, 13, 247, 187, 55, 75, 0, 0, 0, 0, 73, 69, 78, 68,
        174, 66, 96, 130,
    ];
    decode_png(source.into(), source.len(), 2, 16).unwrap()
}

fn image_bytes(image: &Image) -> usize {
    image
        .pixels
        .len()
        .saturating_add(image.source.as_ref().map_or(0, |source| source.bytes.len()))
}

struct Slot {
    last_visible: u64,
    visit: u64,
    state: State,
    bytes: usize,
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
    Pending { flight: u64 },
    Retry { visit: u64 },
    Budget { needed: usize },
    Ready(Arc<Image>),
    Fallback,
}

/// Bounded previews for one endpoint's live authority. Each entry admits at
/// most one worker, thumbnails stay small, inline originals stay within the
/// source and decoded limits, and retained imagery is bounded by count and bytes.
pub(super) struct Cache {
    thumbnails: HashMap<ChannelId, HashMap<AttachmentId, Slot>>,
    inline: HashMap<ChannelId, HashMap<AttachmentId, Slot>>,
    frame: u64,
    count: usize,
    bytes: usize,
    max_bytes: usize,
    inline_revision: u64,
    next_flight: u64,
}

impl Default for Cache {
    fn default() -> Self {
        Self {
            thumbnails: HashMap::new(),
            inline: HashMap::new(),
            frame: 0,
            count: 0,
            bytes: 0,
            max_bytes: MAX_RETAINED_BYTES,
            inline_revision: 0,
            next_flight: 0,
        }
    }
}

impl Cache {
    /// Start rebuilding the history graphics frame. Appended resources are pinned
    /// until the next rebuild, so simultaneous visible attachments cannot evict each other.
    pub(super) fn start_frame(&mut self) {
        self.frame = self.frame.wrapping_add(1);
    }

    /// Generation of mutable inline dimensions; entries refresh geometry only when it changes.
    pub(super) fn inline_revision(&self) -> u64 {
        self.inline_revision
    }

    /// Reserve one worker flight for an uncached resource or a new visible visit
    /// after a transient failure. Repaints during the same visit do not retry.
    pub(super) fn begin(
        &mut self,
        channel: &ChannelId,
        attachment: &AttachmentId,
        class: ImageClass,
    ) -> Option<u64> {
        let frame = self.frame;
        let retry = if let Some(slot) = self.slot_mut(class, channel, attachment) {
            slot.observe(frame);
            match &slot.state {
                State::Retry { visit } if *visit != slot.visit => Some(None),
                State::Budget { needed } => Some(Some(*needed)),
                _ => return None,
            }
        } else {
            None
        };
        if let Some(budget) = retry {
            if let Some(needed) = budget
                && !self.can_reclaim(class, channel, attachment, needed)
            {
                return None;
            }
            let flight = self.alloc_flight()?;
            self.slot_mut(class, channel, attachment)?.state = State::Pending { flight };
            return Some(flight);
        }
        if self.count >= MAX_ENTRIES && !self.evict(None, false) {
            return None;
        }
        let flight = self.alloc_flight()?;
        let slot = Slot {
            last_visible: frame,
            visit: frame,
            state: State::Pending { flight },
            bytes: 0,
        };
        self.entries_mut(class)
            .entry(channel.clone())
            .or_default()
            .insert(attachment.clone(), slot);
        self.count += 1;
        Some(flight)
    }

    /// Retire a pending flight that no longer serves the visible frame. A late
    /// receipt with its old flight id is ignored by [`Self::finish`].
    pub(super) fn cancel(
        &mut self,
        channel: &ChannelId,
        attachment: &AttachmentId,
        class: ImageClass,
        flight: u64,
    ) {
        if let Some(slot) = self.slot_mut(class, channel, attachment)
            && matches!(slot.state, State::Pending { flight: pending } if pending == flight)
        {
            slot.state = State::Retry {
                visit: slot.visit.wrapping_sub(1),
            };
        }
    }

    fn alloc_flight(&mut self) -> Option<u64> {
        let flight = self.next_flight.checked_add(1)?;
        self.next_flight = flight;
        Some(flight)
    }

    fn can_reclaim(
        &self,
        class: ImageClass,
        channel: &ChannelId,
        attachment: &AttachmentId,
        needed: usize,
    ) -> bool {
        if needed > self.max_bytes {
            return false;
        }
        let reclaimable = self.reclaimable_bytes(class, channel, attachment);
        self.bytes
            .saturating_sub(reclaimable)
            .saturating_add(needed)
            <= self.max_bytes
    }

    fn reclaimable_bytes(
        &self,
        class: ImageClass,
        channel: &ChannelId,
        attachment: &AttachmentId,
    ) -> usize {
        let frame = self.frame;
        let mut reclaimable = 0usize;
        for (entry_class, map) in [
            (ImageClass::Thumbnail, &self.thumbnails),
            (ImageClass::Inline, &self.inline),
        ] {
            for (entry_channel, entries) in map {
                for (entry_attachment, slot) in entries {
                    if entry_class == class
                        && entry_channel == channel
                        && entry_attachment == attachment
                    {
                        continue;
                    }
                    if slot.last_visible != frame
                        && !matches!(&slot.state, State::Pending { .. })
                        && slot.bytes != 0
                    {
                        reclaimable = reclaimable.saturating_add(slot.bytes);
                    }
                }
            }
        }
        reclaimable
    }

    /// Publish an attempt, including a failure to admit it. Register a returned
    /// payload with the terminal guard before submitting a frame that uses it.
    pub(super) fn finish(
        &mut self,
        channel: &ChannelId,
        attachment: &AttachmentId,
        class: ImageClass,
        flight: u64,
        result: Result<Option<Loaded>>,
    ) -> Option<PreparedTransport> {
        let slot = self.slot_mut(class, channel, attachment)?;
        if !matches!(slot.state, State::Pending { flight: pending } if pending == flight) {
            return None;
        }
        let pending_visit = slot.visit;
        match result {
            Ok(Some(loaded)) => {
                let Loaded { image, transport } = loaded;
                let bytes = image_bytes(&image);
                while self.bytes.saturating_add(bytes) > self.max_bytes {
                    if !self.evict(Some((class, channel, attachment)), true) {
                        break;
                    }
                }
                let over_budget =
                    bytes > self.max_bytes || self.bytes.saturating_add(bytes) > self.max_bytes;
                let slot = self.slot_mut(class, channel, attachment)?;
                if !matches!(slot.state, State::Pending { flight: pending } if pending == flight) {
                    return None;
                }
                if over_budget {
                    slot.state = State::Budget { needed: bytes };
                    return None;
                }
                slot.state = State::Ready(image);
                slot.bytes = bytes;
                self.bytes += bytes;
                if class == ImageClass::Inline {
                    self.inline_revision = self.inline_revision.wrapping_add(1);
                }
                Some(transport)
            }
            Ok(None) => {
                let slot = self.slot_mut(class, channel, attachment)?;
                if matches!(slot.state, State::Pending { flight: pending } if pending == flight) {
                    slot.state = State::Fallback;
                }
                None
            }
            Err(_) => {
                let slot = self.slot_mut(class, channel, attachment)?;
                if matches!(slot.state, State::Pending { flight: pending } if pending == flight) {
                    slot.state = State::Retry {
                        visit: pending_visit,
                    };
                }
                None
            }
        }
    }

    /// Observe a visible card-preview slot and borrow its immutable raster if ready.
    pub(super) fn thumbnail_visible(
        &mut self,
        channel: &ChannelId,
        attachment: &AttachmentId,
    ) -> Option<&Arc<Image>> {
        let frame = self.frame;
        let slot = self.slot_mut(ImageClass::Thumbnail, channel, attachment)?;
        slot.observe(frame);
        match &slot.state {
            State::Ready(image) => Some(image),
            _ => None,
        }
    }

    /// Observe a visible inline slot and borrow its original immutable raster if ready.
    pub(super) fn inline_visible(
        &mut self,
        channel: &ChannelId,
        attachment: &AttachmentId,
    ) -> Option<&Arc<Image>> {
        let frame = self.frame;
        let slot = self.slot_mut(ImageClass::Inline, channel, attachment)?;
        slot.observe(frame);
        match &slot.state {
            State::Ready(image) => Some(image),
            _ => None,
        }
    }

    /// Read previously loaded inline dimensions without marking the resource visible.
    pub(super) fn inline_dimensions(
        &self,
        channel: &ChannelId,
        attachment: &AttachmentId,
    ) -> Option<(u32, u32)> {
        let slot = self.inline.get(channel)?.get(attachment)?;
        match &slot.state {
            State::Ready(image) => Some((image.width, image.height)),
            _ => None,
        }
    }

    fn entries_mut(
        &mut self,
        class: ImageClass,
    ) -> &mut HashMap<ChannelId, HashMap<AttachmentId, Slot>> {
        match class {
            ImageClass::Thumbnail => &mut self.thumbnails,
            ImageClass::Inline => &mut self.inline,
        }
    }

    fn slot_mut(
        &mut self,
        class: ImageClass,
        channel: &ChannelId,
        attachment: &AttachmentId,
    ) -> Option<&mut Slot> {
        self.entries_mut(class)
            .get_mut(channel)?
            .get_mut(attachment)
    }

    fn evict(
        &mut self,
        keep: Option<(ImageClass, &ChannelId, &AttachmentId)>,
        require_bytes: bool,
    ) -> bool {
        let frame = self.frame;
        let inactive = |slot: &Slot| {
            slot.last_visible != frame
                && !matches!(&slot.state, State::Pending { .. })
                && (!require_bytes || slot.bytes != 0)
        };
        let mut candidate: Option<(ImageClass, u64, ChannelId, AttachmentId)> = None;
        for (class, map) in [
            (ImageClass::Thumbnail, &self.thumbnails),
            (ImageClass::Inline, &self.inline),
        ] {
            for (channel, entries) in map {
                for (attachment, slot) in entries {
                    if keep.is_some_and(|(kept_class, kept_channel, kept_attachment)| {
                        kept_class == class
                            && kept_channel == channel
                            && kept_attachment == attachment
                    }) {
                        continue;
                    }
                    let oldest = candidate
                        .as_ref()
                        .is_none_or(|(_, oldest, _, _)| slot.last_visible < *oldest);
                    if inactive(slot) && oldest {
                        candidate = Some((
                            class,
                            slot.last_visible,
                            channel.clone(),
                            attachment.clone(),
                        ));
                    }
                }
            }
        }
        let Some((class, _, channel, attachment)) = candidate else {
            return false;
        };
        let slot = self
            .entries_mut(class)
            .get_mut(&channel)
            .and_then(|entries| entries.remove(&attachment));
        let Some(slot) = slot else {
            return false;
        };
        let entries = self.entries_mut(class);
        if entries.get(&channel).is_some_and(HashMap::is_empty) {
            entries.remove(&channel);
        }
        self.count -= 1;
        self.bytes = self.bytes.saturating_sub(slot.bytes);
        true
    }
}

#[cfg(test)]
pub(super) fn test_loaded(width: u32, height: u32) -> Loaded {
    let format = PixelFormat::Rgba;
    let len = width as usize * height as usize * format.bytes_per_pixel();
    let pixels = vec![0u8; len];
    let generation = NEXT_GENERATION.fetch_add(1, Ordering::Relaxed);
    let image = Arc::new(Image {
        id: 1,
        generation,
        width,
        height,
        format,
        pixels,
        source: None,
    });
    let transport = PreparedTransport::compress(&image).expect("test image compressible");
    Loaded { image, transport }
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
        let class = ImageClass::Thumbnail;
        let flight = cache.begin(&channel, &attachment, class).unwrap();
        assert!(cache.begin(&channel, &attachment, class).is_none());
        assert!(
            cache
                .finish(&channel, &attachment, class, flight, Ok(None))
                .is_none()
        );
        cache.start_frame(); // hidden
        cache.start_frame(); // visible again
        assert!(cache.begin(&channel, &attachment, class).is_none());
        assert!(cache.begin(&other, &attachment, class).is_some());
    }

    #[test]
    fn cache_backs_off_at_capacity_and_evicts_only_inactive_completed_entries() {
        let mut cache = Cache::default();
        let channel = ChannelId("channel".into());
        let class = ImageClass::Thumbnail;
        let keys: Vec<_> = (0..MAX_ENTRIES)
            .map(|index| AttachmentId(index.to_string()))
            .collect();
        let flights: Vec<_> = keys
            .iter()
            .map(|key| cache.begin(&channel, key, class).unwrap())
            .collect();
        let next = AttachmentId("next".into());
        cache.start_frame();
        assert!(cache.begin(&channel, &next, class).is_none());
        let first = &keys[0];
        assert!(
            cache
                .finish(&channel, first, class, flights[0], Ok(None))
                .is_none()
        );
        assert!(cache.begin(&channel, &next, class).is_some());
        assert!(cache.begin(&channel, &keys[1], class).is_none());
    }

    #[test]
    fn inline_and_thumbnail_entries_keep_independent_resources_and_visibility() {
        let mut cache = Cache::default();
        let channel = ChannelId("channel".into());
        let attachment = AttachmentId("attachment".into());
        let inline_flight = cache
            .begin(&channel, &attachment, ImageClass::Inline)
            .unwrap();
        let thumbnail_flight = cache
            .begin(&channel, &attachment, ImageClass::Thumbnail)
            .unwrap();
        let revision = cache.inline_revision();
        let transport = cache.finish(
            &channel,
            &attachment,
            ImageClass::Inline,
            inline_flight,
            Ok(Some(test_loaded(100, 100))),
        );
        assert!(transport.is_some());
        assert_eq!(cache.inline_revision(), revision.wrapping_add(1));
        assert!(cache.inline_visible(&channel, &attachment).is_some());
        assert!(cache.thumbnail_visible(&channel, &attachment).is_none());
        assert_eq!(
            cache.inline_dimensions(&channel, &attachment),
            Some((100, 100))
        );
        assert!(
            cache
                .finish(
                    &channel,
                    &attachment,
                    ImageClass::Thumbnail,
                    thumbnail_flight,
                    Ok(None)
                )
                .is_none()
        );
        assert!(cache.inline_visible(&channel, &attachment).is_some());
        assert!(cache.thumbnail_visible(&channel, &attachment).is_none());
    }

    #[test]
    fn oversized_inline_retention_falls_back_and_retries_after_the_budget_frees() {
        let mut cache = Cache {
            max_bytes: 100,
            ..Cache::default()
        };
        let channel = ChannelId("channel".into());
        let attachment = AttachmentId("attachment".into());
        cache.start_frame();
        let flight = cache
            .begin(&channel, &attachment, ImageClass::Inline)
            .unwrap();
        assert!(
            cache
                .finish(
                    &channel,
                    &attachment,
                    ImageClass::Inline,
                    flight,
                    Ok(Some(test_loaded(100, 100))),
                )
                .is_none()
        );
        assert!(cache.inline_visible(&channel, &attachment).is_none());
        cache.start_frame();
        cache.start_frame();
        cache.max_bytes = MAX_RETAINED_BYTES;
        let retry = cache
            .begin(&channel, &attachment, ImageClass::Inline)
            .unwrap();
        assert!(
            cache
                .finish(
                    &channel,
                    &attachment,
                    ImageClass::Inline,
                    retry,
                    Ok(Some(test_loaded(100, 100))),
                )
                .is_some()
        );
        assert!(cache.inline_visible(&channel, &attachment).is_some());
    }

    #[test]
    fn budget_retry_waits_for_visible_capacity_changes_and_reclaims_hidden_bytes() {
        let mut cache = Cache {
            max_bytes: 500,
            ..Cache::default()
        };
        let channel = ChannelId("channel".into());
        let first = AttachmentId("first".into());
        let second = AttachmentId("second".into());
        cache.start_frame();
        let first_flight = cache.begin(&channel, &first, ImageClass::Inline).unwrap();
        let second_flight = cache.begin(&channel, &second, ImageClass::Inline).unwrap();
        assert!(
            cache
                .finish(
                    &channel,
                    &first,
                    ImageClass::Inline,
                    first_flight,
                    Ok(Some(test_loaded(10, 10))),
                )
                .is_some()
        );
        assert!(
            cache
                .finish(
                    &channel,
                    &second,
                    ImageClass::Inline,
                    second_flight,
                    Ok(Some(test_loaded(10, 10))),
                )
                .is_none()
        );
        assert!(cache.inline_visible(&channel, &first).is_some());
        assert!(cache.inline_visible(&channel, &second).is_none());

        for _ in 0..3 {
            cache.start_frame();
            assert!(cache.inline_visible(&channel, &first).is_some());
            assert!(cache.inline_visible(&channel, &second).is_none());
            assert!(cache.begin(&channel, &second, ImageClass::Inline).is_none());
        }

        cache.start_frame();
        assert!(cache.inline_visible(&channel, &second).is_none());
        let retry = cache.begin(&channel, &second, ImageClass::Inline).unwrap();
        assert!(
            cache
                .finish(
                    &channel,
                    &second,
                    ImageClass::Inline,
                    retry,
                    Ok(Some(test_loaded(10, 10))),
                )
                .is_some()
        );
        assert!(cache.inline_dimensions(&channel, &first).is_none());
        assert_eq!(cache.inline_dimensions(&channel, &second), Some((10, 10)));
    }

    #[test]
    fn canceled_flight_ignores_late_ready_and_retries_a_new_flight() {
        let mut cache = Cache::default();
        let channel = ChannelId("channel".into());
        let attachment = AttachmentId("attachment".into());
        cache.start_frame();
        let flight = cache
            .begin(&channel, &attachment, ImageClass::Inline)
            .unwrap();
        cache.cancel(&channel, &attachment, ImageClass::Inline, flight);
        assert!(
            cache
                .finish(
                    &channel,
                    &attachment,
                    ImageClass::Inline,
                    flight,
                    Ok(Some(test_loaded(100, 100))),
                )
                .is_none()
        );
        assert!(cache.inline_visible(&channel, &attachment).is_none());
        let retry = cache
            .begin(&channel, &attachment, ImageClass::Inline)
            .unwrap();
        assert_ne!(retry, flight);
        assert!(
            cache
                .finish(
                    &channel,
                    &attachment,
                    ImageClass::Inline,
                    flight,
                    Ok(Some(test_loaded(100, 100))),
                )
                .is_none()
        );
        assert!(
            cache
                .finish(
                    &channel,
                    &attachment,
                    ImageClass::Inline,
                    retry,
                    Ok(Some(test_loaded(100, 100))),
                )
                .is_some()
        );
        assert_eq!(
            cache.inline_dimensions(&channel, &attachment),
            Some((100, 100))
        );
    }

    fn png_fixture(width: u32, height: u32) -> Vec<u8> {
        let mut raw = Vec::new();
        for row in 0..height {
            for _ in 0..width {
                raw.extend([(row & 0xff) as u8, 80, 160, 255]);
            }
        }
        let mut encoded = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut encoded, width, height);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&raw).unwrap();
        }
        encoded
    }

    #[test]
    fn inline_decode_preserves_original_dimensions_and_source_bytes() {
        let bytes = png_fixture(300, 100);
        let loaded = decode_png(
            Arc::from(bytes.clone()),
            MAX_INLINE_SOURCE_BYTES,
            MAX_INLINE_DIMENSION,
            MAX_INLINE_DECODED_BYTES,
        )
        .unwrap();
        assert_eq!((loaded.image.width, loaded.image.height), (300, 100));
        assert_eq!(loaded.image.pixels.len(), 300 * 100 * 4);
        let source = loaded.image.source.as_ref().unwrap();
        assert_eq!(source.encoding, ImageSourceEncoding::Png);
        assert_eq!(source.bytes.as_ref(), bytes.as_slice());
        assert_eq!(
            image_bytes(&loaded.image),
            loaded.image.pixels.len() + bytes.len()
        );
        let thumbnail = decode_png(
            Arc::from(bytes),
            MAX_THUMBNAIL_BYTES,
            MAX_THUMBNAIL_DIMENSION,
            MAX_THUMBNAIL_DECODED_BYTES,
        );
        assert!(thumbnail.is_err());
    }

    #[test]
    fn inline_decode_rejects_corrupt_png_crc() {
        let mut bytes = png_fixture(10, 10);
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        assert!(
            decode_png(
                Arc::from(bytes),
                MAX_INLINE_SOURCE_BYTES,
                MAX_INLINE_DIMENSION,
                MAX_INLINE_DECODED_BYTES,
            )
            .is_err()
        );
    }

    #[test]
    fn inline_decode_accepts_rgb_png_as_rgba() {
        let mut raw = Vec::new();
        for _ in 0..100 {
            raw.extend([17u8, 34, 51]);
        }
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, 10, 10);
            encoder.set_color(png::ColorType::Rgb);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&raw).unwrap();
        }
        let loaded = decode_png(
            Arc::from(bytes),
            MAX_INLINE_SOURCE_BYTES,
            MAX_INLINE_DIMENSION,
            MAX_INLINE_DECODED_BYTES,
        )
        .unwrap();
        assert_eq!(loaded.image.pixels.len(), 10 * 10 * 4);
        assert_eq!(&loaded.image.pixels[..4], &[17, 34, 51, 255]);
    }

    #[test]
    fn inline_decode_rejects_source_and_dimension_bounds() {
        let bytes = png_fixture(10, 10);
        assert!(
            decode_png(
                Arc::from(bytes.clone()),
                8,
                MAX_INLINE_DIMENSION,
                MAX_INLINE_DECODED_BYTES,
            )
            .is_err()
        );
        let mut oversized = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        oversized.extend(4097u32.to_be_bytes());
        oversized.extend(1u32.to_be_bytes());
        oversized.extend([8, 6, 0, 0, 0]);
        assert!(
            decode_png(
                Arc::from(oversized),
                MAX_INLINE_SOURCE_BYTES,
                MAX_INLINE_DIMENSION,
                MAX_INLINE_DECODED_BYTES,
            )
            .is_err()
        );
    }
}
