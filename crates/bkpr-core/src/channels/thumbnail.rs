use super::{Permit, artifacts::Artifacts};
use anyhow::Result;
use bkpr_protocol::{
    channels::{
        AttachmentFile, AttachmentId, AttachmentThumbnailFormat, MAX_THUMBNAIL_BYTES,
        MAX_THUMBNAIL_DIMENSION,
    },
    image_source::verify_png_stream,
};
use bytes::Bytes;
use image::{DynamicImage, ImageBuffer};
use jpeg_decoder::{CodingProcess, Decoder as JpegDecoder, PixelFormat};
use sha2::{Digest, Sha256};
use std::{
    io::{self, BufRead, Cursor, Read, Seek, SeekFrom},
    sync::{LazyLock, atomic::AtomicUsize},
    thread,
    time::{Duration, Instant},
};

pub(super) const MAX_SOURCE_BYTES: usize = 8 * 1024 * 1024;
const MAX_SOURCE_DIMENSION: u32 = 4096;
const MAX_DECODED_BYTES: usize = 64 * 1024 * 1024;
const TURN_BYTES: usize = 64 * 1024;
const TIMEOUT: Duration = Duration::from_secs(2);
const MAX_CONCURRENT: usize = 2;
static ACTIVE: AtomicUsize = AtomicUsize::new(0);
// The decoder's non-Rayon workers detach on errors. Scoped tasks stay within
// the job permit, and a private pool keeps them off the host-wide Rayon pool.
static JPEG_POOL: LazyLock<Option<rayon::ThreadPool>> = LazyLock::new(|| {
    rayon::ThreadPoolBuilder::new()
        .num_threads(MAX_CONCURRENT)
        .build()
        .ok()
});

pub(super) enum Input {
    Legacy(Vec<u8>),
    Snapshot {
        artifacts: Artifacts,
        id: AttachmentId,
        file: AttachmentFile,
        format: AttachmentThumbnailFormat,
        byte_len: u32,
        stamp: [u8; 40],
    },
}

impl Input {
    fn read(self, deadline: Instant) -> Option<(AttachmentThumbnailFormat, Vec<u8>)> {
        match self {
            Self::Legacy(bytes) => Some((AttachmentThumbnailFormat::Png, bytes)),
            Self::Snapshot {
                artifacts,
                id,
                file,
                format,
                byte_len,
                stamp,
            } => {
                let reader = artifacts.open_snapshot(&id, &file, byte_len, &stamp).ok()?;
                let bytes = read_snapshot(reader, byte_len, &file.sha256, deadline)?;
                Some((format, bytes))
            }
        }
    }
}

pub(super) struct Work {
    permit: Permit<'static>,
    deadline: Instant,
}

impl Work {
    pub(super) fn admit() -> Result<Self> {
        Ok(Self {
            permit: Permit::acquire(&ACTIVE, MAX_CONCURRENT)?,
            deadline: Instant::now() + TIMEOUT,
        })
    }

    pub(super) fn deadline(&self) -> Instant {
        self.deadline
    }

    pub(super) fn render(self, input: Input) -> Option<Bytes> {
        let Self { permit, deadline } = self;
        let (send, reply) = crossbeam_channel::bounded(1);
        // A filesystem call cannot be interrupted portably. The request still
        // has a deadline; a stalled worker keeps its host-wide permit, not a store lock.
        thread::Builder::new()
            .name("attachment-thumbnail".into())
            .spawn(move || {
                let result = if Instant::now() < deadline {
                    input
                        .read(deadline)
                        .and_then(|(format, bytes)| decode(format, &bytes, deadline))
                } else {
                    None
                };
                drop(permit);
                let _ = send.send(result);
            })
            .ok()?;
        reply.recv_deadline(deadline).ok().flatten()
    }
}

fn read_snapshot(
    mut file: impl Read,
    byte_len: u32,
    sha256: &str,
    deadline: Instant,
) -> Option<Vec<u8>> {
    let count = byte_len as usize;
    if !(1..=MAX_SOURCE_BYTES).contains(&count) || Instant::now() >= deadline {
        return None;
    }
    let mut digest = Sha256::new();
    let mut bytes = vec![0; count];
    for turn in bytes.chunks_mut(TURN_BYTES) {
        if Instant::now() >= deadline {
            return None;
        }
        file.read_exact(turn).ok()?;
        digest.update(&*turn);
    }
    let (hex, rest) = sha256.as_bytes().as_chunks::<2>();
    let digest = digest.finalize();
    const LOWER_HEX: &[u8; 16] = b"0123456789abcdef";
    (rest.is_empty()
        && digest.len() == hex.len()
        && digest.iter().zip(hex).all(|(&byte, pair)| {
            *pair
                == [
                    LOWER_HEX[(byte >> 4) as usize],
                    LOWER_HEX[(byte & 15) as usize],
                ]
        }))
    .then_some(bytes)
}

fn decode(format: AttachmentThumbnailFormat, bytes: &[u8], deadline: Instant) -> Option<Bytes> {
    if !(1..=MAX_SOURCE_BYTES).contains(&bytes.len()) || Instant::now() >= deadline {
        return None;
    }
    let (image, color) = match format {
        AttachmentThumbnailFormat::Png => decode_png(bytes, deadline)?,
        AttachmentThumbnailFormat::Jpeg => decode_jpeg(bytes, deadline)?,
    };
    if Instant::now() >= deadline {
        return None;
    }
    let image = if image.width().max(image.height()) > MAX_THUMBNAIL_DIMENSION {
        image.thumbnail(MAX_THUMBNAIL_DIMENSION, MAX_THUMBNAIL_DIMENSION)
    } else {
        image
    };
    if Instant::now() >= deadline {
        return None;
    }
    let mut output = Vec::new();
    let mut encoder = png::Encoder::new(&mut output, image.width(), image.height());
    encoder.set_color(color);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header().ok()?;
    writer.write_image_data(image.as_bytes()).ok()?;
    writer.finish().ok()?;
    (output.len() <= MAX_THUMBNAIL_BYTES && Instant::now() < deadline).then(|| output.into())
}

fn valid_source_dimensions(width: u32, height: u32) -> bool {
    (1..=MAX_SOURCE_DIMENSION).contains(&width) && (1..=MAX_SOURCE_DIMENSION).contains(&height)
}

fn decode_png(bytes: &[u8], deadline: Instant) -> Option<(DynamicImage, png::ColorType)> {
    let dimensions = bytes
        .strip_prefix(b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR")?
        .get(..8)?;
    let width = u32::from_be_bytes(dimensions[..4].try_into().ok()?);
    let height = u32::from_be_bytes(dimensions[4..].try_into().ok()?);
    if !valid_source_dimensions(width, height) {
        return None;
    }

    let mut options = png::DecodeOptions::default();
    options.set_ignore_checksums(false);
    options.set_skip_ancillary_crc_failures(false);
    options.set_ignore_text_chunk(true);
    options.set_ignore_iccp_chunk(true);
    let mut decoder =
        png::Decoder::new_with_options(TimedInput::new(bytes, deadline), options.clone());
    decoder.set_limits(png::Limits { bytes: 1024 * 1024 });
    decoder.set_transformations(
        png::Transformations::EXPAND | png::Transformations::STRIP_16 | png::Transformations::ALPHA,
    );
    let mut reader = decoder.read_info().ok()?;
    let info = reader.info();
    if info.is_animated() || info.frame_control.is_some() {
        return None;
    }
    // Adam7 packs independently on each pass row: allow an extra padding
    // byte and filter byte per pass row beyond the tightly packed pixel bytes.
    let filtered_limit =
        (info.raw_row_length() + usize::from(info.interlaced) * 14) * height as usize;
    let decoded_len = reader.output_buffer_size()?;
    if decoded_len > MAX_DECODED_BYTES {
        return None;
    }
    let mut pixels = vec![0; decoded_len];
    let frame = reader.next_frame(&mut pixels).ok()?;
    reader.finish().ok()?;
    if reader.info().is_animated() || reader.info().frame_control.is_some() {
        return None;
    }
    verify_png_stream(bytes, options, filtered_limit, || Instant::now() < deadline)?;

    let color = frame.color_type;
    let image = match color {
        png::ColorType::Rgba => {
            DynamicImage::ImageRgba8(ImageBuffer::from_raw(width, height, pixels)?)
        }
        png::ColorType::GrayscaleAlpha => {
            DynamicImage::ImageLumaA8(ImageBuffer::from_raw(width, height, pixels)?)
        }
        _ => return None,
    };
    Some((image, color))
}

fn decode_jpeg(bytes: &[u8], deadline: Instant) -> Option<(DynamicImage, png::ColorType)> {
    if !bytes.ends_with(b"\xff\xd9") {
        return None;
    }
    let mut input = TimedInput::new(bytes, deadline);
    let mut decoder = JpegDecoder::new(&mut input);
    decoder.set_max_decoding_buffer_size(MAX_DECODED_BYTES);
    decoder.read_info().ok()?;
    let info = decoder.info()?;
    let (width, height) = (u32::from(info.width), u32::from(info.height));
    // Bound the source before the decoder allocates full coefficient planes.
    if !valid_source_dimensions(width, height)
        || !matches!(
            info.coding_process,
            CodingProcess::DctSequential | CodingProcess::DctProgressive
        )
        || !matches!(info.pixel_format, PixelFormat::L8 | PixelFormat::RGB24)
        || Instant::now() >= deadline
    {
        return None;
    }
    let pixels = JPEG_POOL.as_ref()?.install(|| {
        if Instant::now() >= deadline {
            return None;
        }
        decoder.decode().ok()
    })?;
    if input.bytes.position() != bytes.len() as u64 {
        return None;
    }
    let (image, color) = match info.pixel_format {
        PixelFormat::L8 => (
            DynamicImage::ImageLuma8(ImageBuffer::from_raw(width, height, pixels)?),
            png::ColorType::Grayscale,
        ),
        PixelFormat::RGB24 => (
            DynamicImage::ImageRgb8(ImageBuffer::from_raw(width, height, pixels)?),
            png::ColorType::Rgb,
        ),
        _ => return None,
    };
    Some((image, color))
}

struct TimedInput<'a> {
    bytes: Cursor<&'a [u8]>,
    deadline: Instant,
    check_at: u64,
}

impl<'a> TimedInput<'a> {
    fn new(bytes: &'a [u8], deadline: Instant) -> Self {
        Self {
            bytes: Cursor::new(bytes),
            deadline,
            check_at: 0,
        }
    }
}

impl Read for TimedInput<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let count = self.fill_buf()?.read(out)?;
        self.consume(count);
        Ok(count)
    }
}

impl BufRead for TimedInput<'_> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        let position = self.bytes.position();
        if position >= self.check_at {
            if Instant::now() >= self.deadline {
                return Err(io::ErrorKind::TimedOut.into());
            }
            self.check_at = position.saturating_add(TURN_BYTES as u64);
        }
        let bytes = self.bytes.fill_buf()?;
        Ok(&bytes[..bytes.len().min((self.check_at - position) as usize)])
    }

    fn consume(&mut self, amount: usize) {
        self.bytes.consume(amount);
    }
}

impl Seek for TimedInput<'_> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.check_at = 0;
        self.bytes.seek(position)
    }
}

#[cfg(test)]
pub(super) fn jpeg_fixture() -> Vec<u8> {
    use base64::{Engine, engine::general_purpose::STANDARD};

    // 320×2 orange, with a JPEG comment.
    STANDARD
        .decode(concat!(
            "/9j/4AAQSkZJRgABAQAAAQABAAD//gAScHJpdmF0ZSBtZXRhZGF0Yf/bAEMACQYHCAcGCQgHCAoK",
            "CQsNFg8NDAwNGxQVEBYgHSIiIB0fHyQoNCwkJjEnHx8tPS0xNTc6OjojKz9EPzhDNDk6N//bAEMB",
            "CgoKDQwNGg8PGjclHyU3Nzc3Nzc3Nzc3Nzc3Nzc3Nzc3Nzc3Nzc3Nzc3Nzc3Nzc3Nzc3Nzc3Nzc3",
            "Nzc3Nzc3N//AABEIAAIBQAMBIgACEQEDEQH/xAAVAAEBAAAAAAAAAAAAAAAAAAAAAv/EABQQAQAA",
            "AAAAAAAAAAAAAAAAAAD/xAAVAQEBAAAAAAAAAAAAAAAAAAAABv/EABQRAQAAAAAAAAAAAAAAAAAA",
            "AAD/2gAMAwEAAhEDEQA/AIATC9AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAf//Z",
        ))
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, width, height);
        encoder.set_color(png::ColorType::Rgb);
        encoder
            .add_text_chunk("origin".into(), "private metadata".into())
            .unwrap();
        let mut writer = encoder.write_header().unwrap();
        writer
            .write_image_data(&vec![80; width as usize * height as usize * 3])
            .unwrap();
        writer.finish().unwrap();
        bytes
    }

    #[test]
    fn thumbnail_is_a_fresh_bounded_raster_not_the_source() {
        let original = png(512, 256);
        let deadline = Instant::now() + TIMEOUT;
        let result = decode(AttachmentThumbnailFormat::Png, &original, deadline).unwrap();
        assert_ne!(&result[..], original.as_slice());
        assert!(result.len() <= MAX_THUMBNAIL_BYTES);
        let reader = png::Decoder::new(Cursor::new(result)).read_info().unwrap();
        assert_eq!(reader.info().width, MAX_THUMBNAIL_DIMENSION);
        assert_eq!(reader.info().height, MAX_THUMBNAIL_DIMENSION / 2);
        assert!(reader.info().uncompressed_latin1_text.is_empty());
    }

    #[test]
    fn corrupt_animated_over_budget_and_expired_png_sources_have_no_preview() {
        let now = Instant::now();
        let deadline = now + TIMEOUT;
        let original = png(1, 1);
        let format = AttachmentThumbnailFormat::Png;
        assert!(decode(format, b"<svg/>", deadline).is_none());
        assert!(decode(format, &original[..original.len() - 8], deadline).is_none());
        assert!(decode(format, &png(MAX_SOURCE_DIMENSION + 1, 1), deadline).is_none());
        let mut corrupt = original.clone();
        *corrupt.last_mut().unwrap() ^= 1;
        assert!(decode(format, &corrupt, deadline).is_none());
        let mut animated = Vec::new();
        let mut encoder = png::Encoder::new(&mut animated, 1, 1);
        encoder.set_color(png::ColorType::Grayscale);
        encoder.set_animated(2, 0).unwrap();
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&[40]).unwrap();
        writer.write_image_data(&[80]).unwrap();
        writer.finish().unwrap();
        assert!(decode(format, &animated, deadline).is_none());
        assert!(decode(format, &original, now).is_none());
    }

    #[test]
    fn jpeg_thumbnail_is_static_bounded_png_without_source_metadata() {
        let jpeg = jpeg_fixture();
        let result = decode(
            AttachmentThumbnailFormat::Jpeg,
            &jpeg,
            Instant::now() + TIMEOUT,
        )
        .unwrap();
        assert!(result.len() <= MAX_THUMBNAIL_BYTES);
        assert!(
            !result
                .windows(b"private metadata".len())
                .any(|w| w == b"private metadata")
        );
        let mut reader = png::Decoder::new(Cursor::new(result)).read_info().unwrap();
        assert!(!reader.info().is_animated());
        assert!(reader.info().uncompressed_latin1_text.is_empty());
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        let frame = reader.next_frame(&mut pixels).unwrap();
        assert_eq!((frame.width, frame.height), (MAX_THUMBNAIL_DIMENSION, 1));
        assert_eq!(frame.color_type, png::ColorType::Rgb);
        assert!(
            pixels[..3]
                .iter()
                .zip([231, 88, 38])
                .all(|(&actual, expected)| actual.abs_diff(expected) <= 10)
        );
    }

    #[test]
    fn progressive_jpeg_produces_a_static_thumbnail() {
        use base64::{Engine, engine::general_purpose::STANDARD};

        let jpeg = STANDARD
            .decode(concat!(
                "/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDAAkGBwgHBgkIBwgKCgkLDRYPDQwMDRsUFRAWIB0iIiAd",
                "Hx8kKDQsJCYxJx8fLT0tMTU3Ojo6Iys/RD84QzQ5Ojf/2wBDAQoKCg0MDRoPDxo3JR8lNzc3Nzc3",
                "Nzc3Nzc3Nzc3Nzc3Nzc3Nzc3Nzc3Nzc3Nzc3Nzc3Nzc3Nzc3Nzc3Nzc3Nzc3Nzf/wgARCAAEAAgDASIA",
                "AhEBAxEB/8QAFQABAQAAAAAAAAAAAAAAAAAAAAL/xAAUAQEAAAAAAAAAAAAAAAAAAAAF/9oADAMB",
                "AAIQAxAAAAGQW9//xAAUEAEAAAAAAAAAAAAAAAAAAAAA/9oACAEBAAEFAn//xAAUEQEAAAAAAAAA",
                "AAAAAAAAAAAA/9oACAEDAQE/AX//xAAUEQEAAAAAAAAAAAAAAAAAAAAA/9oACAECAQE/AX//xAAU",
                "EAEAAAAAAAAAAAAAAAAAAAAA/9oACAEBAAY/An//xAAUEAEAAAAAAAAAAAAAAAAAAAAA/9oACAEB",
                "AAE/IX//2gAMAwEAAgADAAAAEP8A/8QAFBEBAAAAAAAAAAAAAAAAAAAAAP/aAAgBAwEBPxB//8QA",
                "FBEBAAAAAAAAAAAAAAAAAAAAAP/aAAgBAgEBPxB//8QAFBABAAAAAAAAAAAAAAAAAAAAAP/aAAgB",
                "AQABPxB//9k=",
            ))
            .unwrap();
        let result = decode(
            AttachmentThumbnailFormat::Jpeg,
            &jpeg,
            Instant::now() + TIMEOUT,
        )
        .unwrap();
        let reader = png::Decoder::new(Cursor::new(result)).read_info().unwrap();
        assert_eq!((reader.info().width, reader.info().height), (8, 4));
        assert!(!reader.info().is_animated());
    }

    #[test]
    fn jpeg_thumbnail_rejects_misleading_invalid_truncated_and_oversized_sources() {
        let now = Instant::now();
        let deadline = now + TIMEOUT;
        let jpeg = jpeg_fixture();
        let format = AttachmentThumbnailFormat::Jpeg;
        assert!(decode(format, &png(1, 1), deadline).is_none());
        assert!(decode(AttachmentThumbnailFormat::Png, &jpeg, deadline).is_none());
        assert!(decode(format, b"\xff\xd8\xff\xe0\0\x01\xff\xd9", deadline).is_none());
        assert!(decode(format, &jpeg[..jpeg.len() - 2], deadline).is_none());
        assert!(decode(format, &jpeg.repeat(2), deadline).is_none());
        assert!(decode(format, &jpeg, now).is_none());

        let mut wide = jpeg.clone();
        let frame = jpeg
            .windows(2)
            .position(|marker| marker == b"\xff\xc0")
            .unwrap();
        wide[frame + 7..frame + 9]
            .copy_from_slice(&((MAX_SOURCE_DIMENSION + 1) as u16).to_be_bytes());
        assert!(decode(format, &wide, deadline).is_none());

        let mut large = Vec::with_capacity(MAX_SOURCE_BYTES + jpeg.len() + usize::from(u16::MAX));
        large.extend_from_slice(&jpeg[..2]);
        while large.len() <= MAX_SOURCE_BYTES {
            large.extend_from_slice(b"\xff\xfe\xff\xff");
            large.resize(large.len() + usize::from(u16::MAX) - 2, 0);
        }
        large.extend_from_slice(&jpeg[2..]);
        assert!(decode(format, &large, deadline).is_none());
    }

    #[test]
    fn snapshot_preview_source_requires_matching_digest() {
        let jpeg = jpeg_fixture();
        let deadline = Instant::now() + TIMEOUT;
        let len = jpeg.len() as u32;
        let sha = format!("{:x}", Sha256::digest(&jpeg));
        assert_eq!(
            read_snapshot(jpeg.as_slice(), len, &sha, deadline).as_deref(),
            Some(jpeg.as_slice())
        );
        let mut changed = jpeg;
        changed[10] ^= 1;
        assert!(read_snapshot(changed.as_slice(), len, &sha, deadline).is_none());
    }
}
