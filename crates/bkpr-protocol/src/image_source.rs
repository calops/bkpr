//! Original program image payloads carried inline by `planus_v1_sources` scenes.
use crate::{Image, ImageSourceEncoding, PixelFormat};
use anyhow::{Context, Result, ensure};
use std::io::{BufRead, Read, Seek};

/// Inline scene encoding whose images may carry their original PNG/zlib payload instead of pixels.
pub const SOURCES_SCENE_ENCODING: &str = "planus_v1_sources";

/// Decoded bytes produced per bounded inflate turn.
const INFLATE_CHUNK: usize = 64 * 1024;

/// The image's original payload, when it has one no larger than its pixels.
pub(crate) fn original_payload(image: &Image) -> Option<(ImageSourceEncoding, &[u8])> {
    let source = image.source.as_deref()?;
    (!source.bytes.is_empty() && source.bytes.len() <= image.pixels.len())
        .then_some((source.encoding, &source.bytes[..]))
}

/// Inflate one zlib stream to exactly `expected` bytes in bounded turns, rejecting trailing data.
pub(crate) fn inflate_exact(body: &[u8], expected: usize) -> Result<Vec<u8>> {
    let mut decoder = flate2::read::ZlibDecoder::new(body);
    let mut pixels = Vec::new();
    pixels.try_reserve_exact(expected)?;
    let mut chunk = [0; INFLATE_CHUNK];
    while pixels.len() < expected {
        let remaining = expected - pixels.len();
        let count = decoder.read(&mut chunk[..remaining.min(INFLATE_CHUNK)])?;
        ensure!(count > 0, "image zlib body truncated");
        pixels.extend_from_slice(&chunk[..count]);
    }
    ensure!(
        decoder.read(&mut [0; 1])? == 0,
        "image zlib body exceeds its dimensions"
    );
    ensure!(
        decoder.total_in() as usize == body.len(),
        "image zlib trailing data"
    );
    Ok(pixels)
}

/// Decode a static PNG to canonical 8-bit RGBA pixels. The caller must bound the
/// declared dimensions; the decoder rejects a mismatched shape, format or length.
pub fn decode_png_rgba(
    body: &[u8],
    width: u32,
    height: u32,
    format: PixelFormat,
    decoded_len: usize,
) -> Result<Vec<u8>> {
    let opened = open_png(body, width, height, format, decoded_len)?;
    let mut pixels = vec![0; decoded_len];
    decode_opened_png(opened, decoded_len, &mut pixels)?;
    Ok(pixels)
}

/// Decode a static PNG directly into a caller-owned RGBA output slice.
///
/// `output` must be exactly `decoded_len` bytes. The decoder preserves the same
/// format, complete-file checksum/termination checks and grayscale-alpha to RGBA
/// conversion as [`decode_png_rgba`] without allocating a second full-size
/// pixel buffer. Partial output is unspecified when this returns an error.
pub fn decode_png_rgba_into(
    body: &[u8],
    width: u32,
    height: u32,
    format: PixelFormat,
    decoded_len: usize,
    output: &mut [u8],
) -> Result<()> {
    ensure!(output.len() == decoded_len, "PNG output length mismatch");
    let opened = open_png(body, width, height, format, decoded_len)?;
    decode_opened_png(opened, decoded_len, output)
}

struct OpenedPng<R: BufRead + Seek> {
    reader: png::Reader<R>,
    color: png::ColorType,
}

fn open_png(
    body: &[u8],
    width: u32,
    height: u32,
    format: PixelFormat,
    decoded_len: usize,
) -> Result<OpenedPng<std::io::Cursor<&[u8]>>> {
    ensure!(
        format == PixelFormat::Rgba,
        "PNG image must be declared RGBA"
    );
    let mut decoder = png::Decoder::new(std::io::Cursor::new(body));
    decoder.set_transformations(
        png::Transformations::EXPAND | png::Transformations::STRIP_16 | png::Transformations::ALPHA,
    );
    decoder.set_limits(png::Limits {
        bytes: decoded_len
            .checked_add(1024 * 1024)
            .context("PNG size limit")?,
    });
    let reader = decoder.read_info()?;
    let info = reader.info();
    ensure!(
        info.width == width && info.height == height && !info.is_animated(),
        "PNG dimensions differ from the declared image"
    );
    let (color, depth) = reader.output_color_type();
    ensure!(depth == png::BitDepth::Eight, "PNG output depth");
    let output_len = reader.output_buffer_size().context("PNG output size")?;
    match color {
        png::ColorType::Rgba => {
            ensure!(output_len == decoded_len, "PNG decoded length mismatch");
        }
        png::ColorType::GrayscaleAlpha => {
            let source_len = decoded_len / 2;
            ensure!(
                decoded_len.is_multiple_of(2) && output_len == source_len,
                "PNG decoded length mismatch"
            );
        }
        _ => anyhow::bail!("unexpected PNG output color type"),
    }
    Ok(OpenedPng { reader, color })
}

fn decode_opened_png<R: BufRead + Seek>(
    mut opened: OpenedPng<R>,
    decoded_len: usize,
    output: &mut [u8],
) -> Result<()> {
    match opened.color {
        png::ColorType::Rgba => {
            let frame = opened.reader.next_frame(output)?;
            ensure!(
                frame.buffer_size() == decoded_len,
                "PNG decoded length mismatch"
            );
            // Forwarded bytes must be a complete file: read through IEND, checking every chunk CRC.
            opened.reader.finish()?;
        }
        png::ColorType::GrayscaleAlpha => {
            let source_len = decoded_len / 2;
            let frame = opened.reader.next_frame(&mut output[..source_len])?;
            ensure!(
                frame.buffer_size() == source_len,
                "PNG decoded length mismatch"
            );
            opened.reader.finish()?;
            // Expand from the tail so each destination write only overwrites
            // source pixels that have already been consumed.
            for pixel in (0..source_len / 2).rev() {
                let source = pixel * 2;
                let (gray, alpha) = (output[source], output[source + 1]);
                let destination = pixel * 4;
                output[destination..destination + 4].copy_from_slice(&[gray, gray, gray, alpha]);
            }
        }
        _ => anyhow::bail!("unexpected PNG output color type"),
    }
    Ok(())
}

/// Verify PNG image-data termination, including the zlib trailer a frame reader
/// may drain without checking. Call after a complete bounded frame decode
/// has checked dimensions and ancillary chunks, with the same checksum options.
///
/// Returns `None` on corrupt input, filtered output beyond `output_limit`, or
/// when `keep_going` returns false between bounded streaming turns.
pub fn verify_png_stream(
    mut encoded: &[u8],
    options: png::DecodeOptions,
    output_limit: usize,
    mut keep_going: impl FnMut() -> bool,
) -> Option<()> {
    let mut decoder = png::StreamingDecoder::new_with_options(options);
    let mut buffer = vec![0; output_limit.checked_add(1)?.min(INFLATE_CHUNK)];
    let mut region = png::UnfilterRegion::default();
    let mut total = 0usize;
    let mut flushed = false;
    let mut stalled = false;
    while keep_going() {
        // Preserve the inflater's lookback region, not the full decoded image.
        // In particular, never call its finish path with a full output buffer:
        // png deliberately tolerates missing trailers in that situation.
        if region.available != 0 {
            buffer.copy_within(region.available..region.filled, 0);
            region.filled -= region.available;
            region.available = 0;
        }
        let previous_filled = region.filled;
        let (consumed, event) = decoder
            .update(
                &encoded[..encoded.len().min(INFLATE_CHUNK)],
                Some(&mut region.as_buf(&mut buffer)),
            )
            .ok()?;
        let produced = region.filled.checked_sub(previous_filled)?;
        total = total.checked_add(produced)?;
        if total > output_limit {
            return None;
        }
        encoded = encoded.get(consumed..)?;
        match event {
            png::Decoded::ImageDataFlushed => flushed = true,
            png::Decoded::ChunkComplete(png::chunk::IEND) => {
                return (flushed && total != 0).then_some(());
            }
            _ => {}
        }
        // An empty IDAT advances to CRC processing without consuming input or
        // producing pixels. Permit that state transition, but not a stuck loop.
        let no_progress = consumed == 0 && produced == 0;
        if encoded.is_empty() || (no_progress && stalled) {
            return None;
        }
        stalled = no_progress;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn zlib_payload_inflates_exactly_and_rejects_trailing_or_short_data() {
        let pixels = vec![7u8; 4096];
        let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(&pixels).unwrap();
        let payload = encoder.finish().unwrap();
        assert_eq!(inflate_exact(&payload, pixels.len()).unwrap(), pixels);
        let mut trailing = payload.clone();
        trailing.push(0);
        assert!(inflate_exact(&trailing, pixels.len()).is_err());
        assert!(inflate_exact(&payload, pixels.len() + 1).is_err());
        assert!(inflate_exact(&payload, pixels.len() - 1).is_err());
    }

    #[test]
    fn png_payload_decodes_to_the_engines_rgba_pixels() {
        let (width, height) = (16u32, 8u32);
        let rgb: Vec<u8> = (0..width * height * 3)
            .map(|index| (index * 7) as u8)
            .collect();
        let mut png_bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut png_bytes, width, height);
            encoder.set_color(png::ColorType::Rgb);
            encoder.set_depth(png::BitDepth::Eight);
            encoder
                .write_header()
                .unwrap()
                .write_image_data(&rgb)
                .unwrap();
        }
        let rgba: Vec<u8> = rgb
            .chunks_exact(3)
            .flat_map(|p| [p[0], p[1], p[2], 255])
            .collect();
        let decoded =
            decode_png_rgba(&png_bytes, width, height, PixelFormat::Rgba, rgba.len()).unwrap();
        assert_eq!(decoded, rgba);
        assert!(decode_png_rgba(&png_bytes, 8, height, PixelFormat::Rgba, 8 * 8 * 4).is_err());
        assert!(decode_png_rgba(&png_bytes, width, height, PixelFormat::Rgb, 16 * 8 * 3).is_err());

        let mut direct = vec![0u8; rgba.len()];
        decode_png_rgba_into(
            &png_bytes,
            width,
            height,
            PixelFormat::Rgba,
            rgba.len(),
            &mut direct,
        )
        .unwrap();
        assert_eq!(direct, rgba);
        let mut short = vec![0u8; rgba.len() - 1];
        assert!(
            decode_png_rgba_into(
                &png_bytes,
                width,
                height,
                PixelFormat::Rgba,
                rgba.len(),
                &mut short,
            )
            .is_err()
        );
    }

    #[test]
    fn grayscale_alpha_direct_decode_matches_the_owned_path() {
        let (width, height) = (4u32, 3u32);
        let ga: Vec<u8> = (0..width * height)
            .flat_map(|pixel| [pixel as u8 * 11, 255 - pixel as u8 * 7])
            .collect();
        let expected: Vec<u8> = ga
            .chunks_exact(2)
            .flat_map(|pixel| [pixel[0], pixel[0], pixel[0], pixel[1]])
            .collect();
        let mut png_bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut png_bytes, width, height);
            encoder.set_color(png::ColorType::GrayscaleAlpha);
            encoder.set_depth(png::BitDepth::Eight);
            encoder
                .write_header()
                .unwrap()
                .write_image_data(&ga)
                .unwrap();
        }
        let decoded = decode_png_rgba(
            &png_bytes,
            width,
            height,
            PixelFormat::Rgba,
            (width * height * 4) as usize,
        )
        .unwrap();
        let mut direct = vec![0u8; decoded.len()];
        decode_png_rgba_into(
            &png_bytes,
            width,
            height,
            PixelFormat::Rgba,
            direct.len(),
            &mut direct,
        )
        .unwrap();
        assert_eq!(decoded, expected);
        assert_eq!(direct, expected);
        assert!(
            decode_png_rgba_into(
                &png_bytes,
                width + 1,
                height,
                PixelFormat::Rgba,
                decoded.len(),
                &mut direct,
            )
            .is_err()
        );
    }

    #[test]
    fn legacy_decode_validates_before_allocating() {
        let error = decode_png_rgba(b"not a png", 1, 1, PixelFormat::Rgb, usize::MAX).unwrap_err();
        assert!(format!("{error:#}").contains("must be declared RGBA"));
        let error = decode_png_rgba(b"not a png", 1, 1, PixelFormat::Rgba, usize::MAX).unwrap_err();
        assert!(format!("{error:#}").contains("PNG size limit"));
    }

    #[test]
    fn only_originals_no_larger_than_their_pixels_are_forwarded() {
        let mut image = Image {
            id: 1,
            generation: 1,
            width: 1,
            height: 1,
            format: PixelFormat::Rgb,
            pixels: vec![1, 2, 3],
            source: None,
        };
        assert!(original_payload(&image).is_none());
        image.source = Some(std::sync::Arc::new(crate::ImageSource {
            encoding: ImageSourceEncoding::Zlib,
            bytes: vec![0; 3].into(),
        }));
        assert_eq!(
            original_payload(&image),
            Some((ImageSourceEncoding::Zlib, &[0u8; 3][..]))
        );
        image.source = Some(std::sync::Arc::new(crate::ImageSource {
            encoding: ImageSourceEncoding::Zlib,
            bytes: vec![0; 4].into(),
        }));
        assert!(original_payload(&image).is_none());
    }
}
