use super::*;

fn repainted(view: &View, source: &[u8], format: PixelFormat) {
    let fit = view.fit;
    assert!(view.ready);
    let (width, height) = fit.viewport.pixel_extent().unwrap();
    let channels = format.bytes_per_pixel();
    let mut raster = vec![None; (width * height) as usize];
    let images: std::collections::HashMap<_, _> = view
        .frame
        .images
        .iter()
        .map(|image| (image.key(), image))
        .collect();
    assert_eq!(images.len(), view.frame.images.len());
    for p in &view.frame.placements {
        let image = images[&ImageKey {
            id: p.image_id,
            generation: p.generation,
        }];
        assert_eq!(image.format, format);
        assert_eq!((p.width, p.height), (p.source_width, p.source_height));
        let left = p.col as u32 * fit.viewport.cell_width + p.offset_x;
        let top = p.row as u32 * fit.viewport.cell_height + p.offset_y;
        for dy in 0..p.height {
            for dx in 0..p.width {
                let offset =
                    ((p.source_y + dy) * image.width + p.source_x + dx) as usize * channels;
                let pixel = &image.pixels[offset..offset + channels];
                let dest = ((top + dy) * width + left + dx) as usize;
                assert!(raster[dest].replace(pixel).is_none());
            }
        }
    }
    for y in 0..height {
        for x in 0..width {
            let expected = fit.source_pixel(x, y).map(|(x, y)| {
                let offset = (y * fit.source.0 + x) as usize * channels;
                &source[offset..offset + channels]
            });
            assert_eq!(raster[(y * width + x) as usize], expected, "pixel {x},{y}");
        }
    }
}

fn native_fit(width: u16, height: u16) -> Fit {
    Fit::new(
        (u32::from(width), u32::from(height)),
        Size {
            cols: width / 7,
            rows: height / 5,
            cell_width: 7,
            cell_height: 5,
        },
    )
    .unwrap()
}

fn noise(buffer: &mut [u8]) {
    let mut state = 0x811c_9dc5u32;
    for byte in buffer {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        *byte = state as u8;
    }
}

fn update(
    damage: &mut TileDamage,
    pixels: &[u8],
    format: PixelFormat,
    generation: u64,
) -> PixelUpdate {
    damage
        .rasterize(pixels, format, generation)
        .unwrap()
        .unwrap()
}

fn charged(view: &View, transports: &[PreparedTransport]) -> usize {
    view.frame
        .images
        .iter()
        .map(|img| img.pixels.len())
        .sum::<usize>()
        + transports
            .iter()
            .map(PreparedTransport::byte_len)
            .sum::<usize>()
}

#[test]
fn mixed_crops_preserve_exact_pixels_across_partial_edges_and_coalesced_damage() {
    let fit = native_fit(385, 150);
    let mut damage = TileDamage::new(fit);
    let mut view = View::new(fit);
    let mut transports = Vec::new();
    let stride = 385 * 4;
    let mut pixels = vec![0; stride * 150];
    noise(&mut pixels);
    let base = update(&mut damage, &pixels, PixelFormat::Rgba, 1);
    view.apply(base, &mut transports);
    repainted(&view, &pixels, PixelFormat::Rgba);

    // Both sparse copies target the same rounded band at the bottom of the fit;
    // repaint from the latest complete framebuffer, including unmodified gaps.
    let x = 26 * 4;
    pixels[stride * 145 + x..stride * 145 + x + 4].fill(42);
    damage.damage(26..27, 145..146);
    pixels[stride * 149 + stride - 4..stride * 150].fill(58);
    damage.damage(384..385, 149..150);
    let first = update(&mut damage, &pixels, PixelFormat::Rgba, 2);
    assert_eq!(first.tiles.len(), 1);
    let image = &first.tiles[0].image;
    assert_eq!((image.width, image.height), (385, 6));
    view.apply(first, &mut transports);
    repainted(&view, &pixels, PixelFormat::Rgba);

    // Replace the rightmost tile, leaving the same band resident on its left.
    pixels[stride * 131 + stride - 4..stride * 132].fill(237);
    damage.damage(384..385, 131..132);
    let update = update(&mut damage, &pixels, PixelFormat::Rgba, 3);
    assert_eq!(update.tiles.len(), 1);
    assert_eq!(update.tiles[0].image.width, 1);
    view.apply(update, &mut transports);
    repainted(&view, &pixels, PixelFormat::Rgba);
    assert!(
        damage
            .rasterize(&pixels, PixelFormat::Rgba, 4)
            .unwrap()
            .is_none()
    );
}

#[test]
fn pressure_compacts_only_the_affected_slab_without_retiring_visible_queued_pixels() {
    let fit = native_fit(385, 150);
    let mut damage = TileDamage::new(fit);
    let mut view = View::new(fit);
    let mut transports = Vec::<PreparedTransport>::new();
    let stride = 385 * 4;
    let mut pixels = vec![0; stride * 150];
    noise(&mut pixels);
    let ceiling = 2 * pixels.len();
    let base = update(&mut damage, &pixels, PixelFormat::Rgba, 1);
    assert!(base.tiles.iter().all(|tile| tile.transport.is_none()));
    view.apply(base, &mut transports);
    for band in 0..6 {
        let y = band * 16;
        pixels[y * stride] ^= 0x5a;
        damage.damage(0..385, y as u32..y as u32 + 1);
        let update = update(&mut damage, &pixels, PixelFormat::Rgba, band as u64 + 2);
        assert_eq!(update.tiles[0].image.width, 385);
        view.apply(update, &mut transports);
        transports.retain(PreparedTransport::is_live);
    }
    repainted(&view, &pixels, PixelFormat::Rgba);
    let current = charged(&view, &transports);
    assert!(current <= ceiling);

    // One publication can be in the handoff while the worker fills its one slot.
    pixels[96 * stride] ^= 0x4f;
    damage.damage(0..385, 96..97);
    let handoff = update(&mut damage, &pixels, PixelFormat::Rgba, 8);
    assert_eq!(handoff.tiles.len(), 1);
    assert_eq!(handoff.tiles[0].image.width, 385);
    let handoff_pixels = pixels.clone();
    pixels[stride + 129 * 4] ^= 0xd4;
    damage.damage(129..130, 1..2);
    let queued = update(&mut damage, &pixels, PixelFormat::Rgba, 9);
    assert_eq!(queued.tiles.len(), 4);
    assert!(
        queued
            .tiles
            .iter()
            .all(|tile| tile.patch.y == 0 && tile.image.height == 128)
    );
    let peak = current
        + handoff.tiles.iter().map(ChangedTile::cost).sum::<usize>()
        + queued.tiles.iter().map(ChangedTile::cost).sum::<usize>();
    assert!(peak <= 3 * ceiling);

    view.apply(handoff, &mut transports);
    repainted(&view, &handoff_pixels, PixelFormat::Rgba);
    view.apply(queued, &mut transports);
    repainted(&view, &pixels, PixelFormat::Rgba);
    transports.retain(PreparedTransport::is_live);
    assert!(charged(&view, &transports) <= ceiling);
    assert_eq!(view.frame.images.len(), 8);

    // The next sparse update must still replace the correct tiled slot.
    pixels[148 * stride] ^= 0xe6;
    damage.damage(0..1, 148..149);
    let next = update(&mut damage, &pixels, PixelFormat::Rgba, 10);
    assert_eq!(next.tiles.len(), 1);
    view.apply(next, &mut transports);
    repainted(&view, &pixels, PixelFormat::Rgba);
}

#[test]
fn rgb_format_changes_and_scaled_fits_keep_the_same_sampling_and_budget() {
    let fit = native_fit(385, 150);
    let mut damage = TileDamage::new(fit);
    let mut view = View::new(fit);
    let mut transports = Vec::new();
    let mut rgb = vec![110; 385 * 150 * 3];
    let base = update(&mut damage, &rgb, PixelFormat::Rgb, 1);
    view.apply(base, &mut transports);
    rgb[3..6].copy_from_slice(&[21, 33, 54]);
    damage.damage(0..385, 0..1);
    assert!(
        damage
            .rasterize(&rgb[..rgb.len() - 3], PixelFormat::Rgb, 2)
            .is_err()
    );
    let band = update(&mut damage, &rgb, PixelFormat::Rgb, 2);
    assert_eq!(band.tiles[0].image.width, 385);
    view.apply(band, &mut transports);
    repainted(&view, &rgb, PixelFormat::Rgb);
    transports.retain(PreparedTransport::is_live);
    assert!(charged(&view, &transports) <= 2 * rgb.len());

    let rgba = vec![89; 385 * 150 * 4];
    let switched = update(&mut damage, &rgba, PixelFormat::Rgba, 3);
    view.apply(switched, &mut transports);
    repainted(&view, &rgba, PixelFormat::Rgba);

    let fit = Fit::new(
        (200, 81),
        Size {
            cols: 19,
            rows: 13,
            cell_width: 8,
            cell_height: 6,
        },
    )
    .unwrap();
    let mut damage = TileDamage::new(fit);
    let mut view = View::new(fit);
    let mut rgb = vec![0; 200 * 81 * 3];
    noise(&mut rgb);
    assert_eq!(fit.source_pixel(0, 7), None);
    assert_eq!(fit.source_pixel(0, 8), Some((0, 0)));
    assert_eq!(fit.source_pixel(151, 68), Some((199, 80)));
    assert_eq!(fit.source_pixel(151, 69), None);
    let base = update(&mut damage, &rgb, PixelFormat::Rgb, 4);
    view.apply(base, &mut transports);
    rgb[0..600].fill(73);
    damage.damage(0..200, 0..1);
    let scaled = update(&mut damage, &rgb, PixelFormat::Rgb, 5);
    assert_eq!(scaled.tiles.len(), 2);
    view.apply(scaled, &mut transports);
    repainted(&view, &rgb, PixelFormat::Rgb);
}

#[test]
fn global_credits_keep_wide_damage_and_rebuild_before_publishing_over_budget() {
    let fit = native_fit(385, 260);
    let mut damage = TileDamage::new(fit);
    let mut view = View::new(fit);
    let mut transports = Vec::new();
    let stride = 385 * 4;
    let mut pixels = vec![0; stride * 260];
    noise(&mut pixels);
    view.apply(
        update(&mut damage, &pixels, PixelFormat::Rgba, 1),
        &mut transports,
    );

    // Concentrate overlapping cropped resources in the first slab. Each
    // narrower band leaves part of the one above it visible.
    for (generation, height) in (2..).zip([80, 64, 48, 32, 16]) {
        pixels[0] ^= height as u8;
        damage.damage(0..385, 0..height);
        let next = update(&mut damage, &pixels, PixelFormat::Rgba, generation);
        assert_eq!(next.tiles.len(), 1);
        assert_eq!(next.tiles[0].image.height, height);
        view.apply(next, &mut transports);
    }
    transports.retain(PreparedTransport::is_live);
    let active = charged(&view, &transports);
    assert!(active > 2 * stride * 128 + stride * (260 - 128));
    assert!(active <= 2 * pixels.len());
    repainted(&view, &pixels, PixelFormat::Rgba);
    let old = pixels.clone();

    // The second slab gains an encoded payload. Even replacing it completely
    // cannot fit while the first slab borrows this much. The unpublished
    // fallback restores a stock view; neither queued update drops old crops.
    pixels[128 * stride..192 * stride].fill(0);
    damage.damage(0..385, 128..256);
    let rebuild = update(&mut damage, &pixels, PixelFormat::Rgba, 7);
    assert_eq!(rebuild.tiles.len(), 12);
    let intermediate = pixels.clone();
    pixels[259 * stride] ^= 0x7d;
    damage.damage(0..1, 259..260);
    let queued = update(&mut damage, &pixels, PixelFormat::Rgba, 8);
    assert_eq!(queued.tiles.len(), 1);
    let peak = active
        + rebuild.tiles.iter().map(ChangedTile::cost).sum::<usize>()
        + queued.tiles.iter().map(ChangedTile::cost).sum::<usize>();
    assert!(peak <= 6 * pixels.len());

    repainted(&view, &old, PixelFormat::Rgba);
    view.apply(rebuild, &mut transports);
    repainted(&view, &intermediate, PixelFormat::Rgba);
    view.apply(queued, &mut transports);
    repainted(&view, &pixels, PixelFormat::Rgba);
    transports.retain(PreparedTransport::is_live);
    assert!(charged(&view, &transports) <= 2 * pixels.len());
}

#[test]
fn retained_budget_covers_stock_and_current_tiles() {
    let fit = Fit::new(
        (256, 128),
        Size {
            cols: 64,
            rows: 16,
            cell_width: 16,
            cell_height: 16,
        },
    )
    .unwrap();
    let (columns, rows) = fit.tile_grid();
    let tiles = usize::try_from(u64::from(columns) * u64::from(rows)).unwrap();
    assert!(tiles > 0);
    let mut view = View::new(fit);
    assert_eq!(view.retained_budget(), (tiles, tiles));
    let extra_images = tiles + 2;
    let extra_placements = tiles + 3;
    for id in 1..=extra_images {
        view.frame.images.push(Arc::new(Image {
            id: id as u32,
            generation: 1,
            width: 1,
            height: 1,
            format: PixelFormat::Rgba,
            pixels: vec![0, 0, 0, 255],
            source: None,
        }));
    }
    for id in 1..=extra_placements {
        view.frame.placements.push(Placement {
            image_id: 1,
            generation: 1,
            placement_id: id as u32,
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
            layer: ImageLayer::BelowText,
            z: -1,
        });
    }
    assert_eq!(view.retained_budget(), (extra_images, extra_placements));
}
