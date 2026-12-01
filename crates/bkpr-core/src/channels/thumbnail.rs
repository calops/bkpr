use super::{Permit, artifacts::Artifacts};
use anyhow::{Context, Result, ensure};
use bkpr_protocol::{
    channels::{AttachmentFile, AttachmentId, MAX_THUMBNAIL_BYTES, MAX_THUMBNAIL_DIMENSION},
    image_source::verify_png_stream,
};
use bytes::Bytes;
use image::{DynamicImage, ImageBuffer};
use sha2::{Digest, Sha256};
use std::{
    io::{self, BufRead, Cursor, Read, Seek, SeekFrom},
    sync::atomic::AtomicUsize,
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

pub(super) enum Input {
    Legacy(Vec<u8>),
    Snapshot {
        artifacts: Artifacts,
        id: AttachmentId,
        file: AttachmentFile,
        byte_len: u32,
        stamp: [u8; 40],
    },
}

impl Input {
    fn read(self, deadline: Instant) -> Result<Option<Vec<u8>>> {
        match self {
            Self::Legacy(bytes) => Ok(Some(bytes)),
            Self::Snapshot {
                artifacts,
                id,
                file,
                byte_len,
                stamp,
            } => {
                let reader = match artifacts.open_snapshot(&id, &file, byte_len, &stamp) {
                    Ok(reader) => reader,
                    Err(error) => {
                        if let Some(io) = error.downcast_ref::<io::Error>()
                            && io.kind() != io::ErrorKind::NotFound
                            && io.raw_os_error() != Some(libc::ELOOP)
                        {
                            return Err(error);
                        }
                        return Ok(None);
                    }
                };
                read_snapshot(reader, byte_len, &file.sha256, deadline)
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

    pub(super) fn render(self, input: Input) -> Result<Option<Bytes>> {
        let Self { permit, deadline } = self;
        before_deadline(deadline)?;
        let (send, reply) = crossbeam_channel::bounded(1);
        // A filesystem call cannot be interrupted portably. The request still
        // has a deadline; a stalled worker keeps its host-wide permit, not a store lock.
        thread::Builder::new()
            .name("attachment-thumbnail".into())
            .spawn(move || {
                let result = before_deadline(deadline).and_then(|()| {
                    let bytes = input
                        .read(deadline)?
                        .and_then(|bytes| decode(&bytes, deadline));
                    before_deadline(deadline)?;
                    Ok(bytes)
                });
                drop(permit);
                let _ = send.send(result);
            })
            .context("start attachment thumbnail worker")?;
        reply
            .recv_deadline(deadline)
            .context("await attachment thumbnail worker")?
    }
}

fn before_deadline(deadline: Instant) -> Result<()> {
    ensure!(
        Instant::now() < deadline,
        "channel thumbnail deadline expired"
    );
    Ok(())
}

fn read_snapshot(
    mut file: impl Read,
    byte_len: u32,
    sha256: &str,
    deadline: Instant,
) -> Result<Option<Vec<u8>>> {
    let count = byte_len as usize;
    if !(1..=MAX_SOURCE_BYTES).contains(&count) {
        return Ok(None);
    }
    let mut digest = Sha256::new();
    let mut bytes = vec![0; count];
    for turn in bytes.chunks_mut(TURN_BYTES) {
        before_deadline(deadline)?;
        if let Err(error) = file.read_exact(turn) {
            if error.kind() == io::ErrorKind::UnexpectedEof {
                return Ok(None);
            }
            return Err(error).context("read attachment thumbnail source");
        }
        digest.update(&*turn);
    }
    let (hex, rest) = sha256.as_bytes().as_chunks::<2>();
    let digest = digest.finalize();
    const LOWER_HEX: &[u8; 16] = b"0123456789abcdef";
    let matches = rest.is_empty()
        && digest.len() == hex.len()
        && digest.iter().zip(hex).all(|(&byte, pair)| {
            *pair
                == [
                    LOWER_HEX[(byte >> 4) as usize],
                    LOWER_HEX[(byte & 15) as usize],
                ]
        });
    Ok(matches.then_some(bytes))
}

fn decode(bytes: &[u8], deadline: Instant) -> Option<Bytes> {
    if !(1..=MAX_SOURCE_BYTES).contains(&bytes.len()) || Instant::now() >= deadline {
        return None;
    }
    let dimensions = bytes
        .strip_prefix(b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR")?
        .get(..8)?;
    let width = u32::from_be_bytes(dimensions[..4].try_into().ok()?);
    let height = u32::from_be_bytes(dimensions[4..].try_into().ok()?);
    if !(1..=MAX_SOURCE_DIMENSION).contains(&width) || !(1..=MAX_SOURCE_DIMENSION).contains(&height)
    {
        return None;
    }

    let mut options = png::DecodeOptions::default();
    options.set_ignore_checksums(false);
    options.set_skip_ancillary_crc_failures(false);
    options.set_ignore_text_chunk(true);
    options.set_ignore_iccp_chunk(true);
    let mut decoder = png::Decoder::new_with_options(
        TimedInput {
            bytes: Cursor::new(bytes),
            deadline,
        },
        options.clone(),
    );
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
    if Instant::now() >= deadline {
        return None;
    }
    let image = if width.max(height) > MAX_THUMBNAIL_DIMENSION {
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

struct TimedInput<'a> {
    bytes: Cursor<&'a [u8]>,
    deadline: Instant,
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
        if Instant::now() >= self.deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let bytes = self.bytes.fill_buf()?;
        Ok(&bytes[..bytes.len().min(TURN_BYTES)])
    }

    fn consume(&mut self, amount: usize) {
        self.bytes.consume(amount);
    }
}

impl Seek for TimedInput<'_> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.bytes.seek(position)
    }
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
        let result = decode(&original, deadline).unwrap();
        assert_ne!(&result[..], original.as_slice());
        assert!(result.len() <= MAX_THUMBNAIL_BYTES);
        let reader = png::Decoder::new(Cursor::new(result)).read_info().unwrap();
        assert_eq!(reader.info().width, MAX_THUMBNAIL_DIMENSION);
        assert_eq!(reader.info().height, MAX_THUMBNAIL_DIMENSION / 2);
        assert!(reader.info().uncompressed_latin1_text.is_empty());
    }

    #[test]
    fn corrupt_animated_and_over_budget_png_sources_have_no_preview() {
        let deadline = Instant::now() + TIMEOUT;
        let original = png(1, 1);
        assert!(decode(b"<svg/>", deadline).is_none());
        assert!(decode(&original[..original.len() - 8], deadline).is_none());
        assert!(decode(&png(MAX_SOURCE_DIMENSION + 1, 1), deadline).is_none());
        assert!(decode(&vec![0; MAX_SOURCE_BYTES + 1], deadline).is_none());
        let mut corrupt = original.clone();
        *corrupt.last_mut().unwrap() ^= 1;
        assert!(decode(&corrupt, deadline).is_none());
        let mut animated = Vec::new();
        let mut encoder = png::Encoder::new(&mut animated, 1, 1);
        encoder.set_color(png::ColorType::Grayscale);
        encoder.set_animated(2, 0).unwrap();
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&[40]).unwrap();
        writer.write_image_data(&[80]).unwrap();
        writer.finish().unwrap();
        assert!(decode(&animated, deadline).is_none());
    }

    #[test]
    fn an_expired_attempt_is_a_request_error_not_a_no_preview_receipt() {
        static ACTIVE: AtomicUsize = AtomicUsize::new(0);
        let work = Work {
            permit: Permit::acquire(&ACTIVE, 1).unwrap(),
            deadline: Instant::now(),
        };
        assert!(work.render(Input::Legacy(png(1, 1))).is_err());
    }

    #[test]
    fn snapshot_preview_source_requires_matching_digest() {
        let original = png(1, 1);
        let deadline = Instant::now() + TIMEOUT;
        let len = original.len() as u32;
        let sha = format!("{:x}", Sha256::digest(&original));
        assert_eq!(
            read_snapshot(original.as_slice(), len, &sha, deadline)
                .unwrap()
                .as_deref(),
            Some(original.as_slice())
        );
        let mut changed = original;
        changed[10] ^= 1;
        assert!(
            read_snapshot(changed.as_slice(), len, &sha, deadline)
                .unwrap()
                .is_none()
        );
    }
}
