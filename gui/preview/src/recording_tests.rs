use super::super::{INITIAL, Reduced, Replay, Scene};
use super::*;
use bkpr_mobile_core::terminal_images::{ACTIVE_TEXTURES, RECENT_TEXTURES, image_key};
use bkpr_protocol::scene_wire::{self, DecodedScene};
use std::sync::Arc;

fn assert_draws_equal(actual: &Images, expected: &Images) {
    for (actual, expected) in actual.layers.iter().zip(&expected.layers) {
        assert!(actual.draws.iter().eq(expected.draws.iter()));
        assert_eq!(actual.textures.row_count(), expected.textures.row_count());
        for (actual, expected) in actual.textures.iter().zip(expected.textures.iter()) {
            let pixels = actual.to_rgba8().unwrap();
            let reference = expected.to_rgba8().unwrap();
            assert_eq!(pixels.as_bytes(), reference.as_bytes());
        }
    }
}

#[test]
fn sparse_and_dense_replay_matches_independent_snapshots() {
    let replay = Replay::new();
    let mut scene = Reduced::default();
    let mut presenter = Presenter::default();
    let expected_work = [(12, 1), (1, 0), (12, 0), (12, 0), (0, 0), (0, 1), (0, 0)];
    assert_eq!(replay.last_index() as usize + 1, expected_work.len());
    for (index, (rows, textures)) in (0..=replay.last_index()).zip(expected_work) {
        let snapshot = replay.snapshot(index);
        let wire = if index == 0 {
            snapshot
        } else {
            replay.steps[index as usize - 1].delta
        };
        let old_models: Vec<_> = presenter.rows.iter().map(|row| row.glyphs).collect();
        let old_pixels = presenter.images.layers[1]
            .textures
            .row_data(0)
            .and_then(|image| image.to_rgba8());
        let (replaces_grid, replaces_draws) = scene.apply_recorded(wire, index, index == 0);
        let frame = scene.frame.as_ref().unwrap();
        assert!(!presenter.missing_images(frame));
        let old_rows = (!replaces_grid).then_some(scene.old_rows.as_slice());
        assert_eq!(
            presenter.update_rows(frame, old_rows),
            rows,
            "frame {index}"
        );
        if replaces_draws {
            assert_eq!(
                presenter.images.update_draws(frame),
                textures,
                "frame {index}"
            );
        } else {
            assert_eq!(textures, 0);
        }
        if matches!(index, 2 | 4) {
            let old = old_pixels.unwrap();
            let current = presenter.images.layers[1]
                .textures
                .row_data(0)
                .unwrap()
                .to_rgba8()
                .unwrap();
            assert_eq!(old.as_slice().as_ptr(), current.as_slice().as_ptr());
        }

        let mut reference = Reduced::default();
        reference.apply_recorded(snapshot, index, true);
        let reference = reference.frame.as_ref().unwrap();
        assert_eq!(frame.rows, reference.rows);
        assert_eq!(frame.size, reference.size);
        assert_eq!(frame.cursor, reference.cursor);
        assert_eq!(frame.background, reference.background);
        assert_eq!(frame.placements, reference.placements);
        let mut fresh = Presenter::default();
        fresh.update_rows(reference, None);
        fresh.images.update_draws(reference);
        assert_eq!(presenter.rows.row_count(), fresh.rows.row_count());
        for (row_index, (actual, expected)) in
            presenter.rows.iter().zip(fresh.rows.iter()).enumerate()
        {
            assert!(actual.glyphs.iter().eq(expected.glyphs.iter()));
            if index == 1 && row_index + 1 < frame.rows.len() {
                assert_eq!(actual.glyphs, old_models[row_index]);
            }
        }
        assert_draws_equal(&presenter.images, &fresh.images);
    }
}

#[test]
fn inactive_generations_are_reused_then_evicted_without_affecting_active_draws() {
    let mut scene = Reduced::default();
    scene.apply_recorded(INITIAL, 0, true);
    let mut frame = scene.frame.unwrap();
    let mut images = Images::default();
    assert_eq!(images.update_draws(&frame), 1);
    let key = image_key(&frame.placements[0]);
    let mut placement = frame.placements.pop().unwrap();
    let mut resource = frame.images.pop().unwrap();
    assert_eq!(images.update_draws(&frame), 0);
    assert!(
        images
            .layers
            .iter()
            .all(|layer| layer.draws.row_count() == 0)
    );
    frame.placements.push(placement.clone());
    assert!(!images.textures.missing(&frame));
    assert_eq!(images.update_draws(&frame), 0);

    for generation in 1..=RECENT_TEXTURES as u64 + 1 {
        placement.generation = key.generation + generation;
        let data = std::sync::Arc::make_mut(&mut resource);
        data.generation = placement.generation;
        data.pixels[0] = generation as u8;
        data.source = None;
        frame.placements[0] = placement.clone();
        frame.images.push(resource.clone());
        assert_eq!(images.update_draws(&frame), 1);
        frame.images.clear();
    }
    assert_eq!(images.textures.len(), RECENT_TEXTURES + 1);
    assert!(!images.textures.contains(&key));
    assert!(images.textures.contains(&image_key(&placement)));
    frame.placements[0].generation = key.generation;
    assert!(images.textures.missing(&frame));
}

#[test]
fn recent_rgb_textures_count_their_three_stored_bytes() {
    let mut frame = initial_frame();
    let side = 4500;
    let image = Arc::make_mut(&mut frame.images[0]);
    (image.width, image.height, image.format) = (side, side, PixelFormat::Rgb);
    image.pixels = vec![0; side as usize * side as usize * 3];
    image.source = None;
    let mut images = Images::default();
    images.update_draws(&frame);
    let key = image_key(&frame.placements[0]);
    // About 58 MiB as RGB, but over the 64 MiB kept for recent images if counted as RGBA.
    frame.placements.clear();
    images.update_draws(&frame);
    assert!(images.textures.contains(&key));
}

fn initial_frame() -> Frame {
    let mut scene = Reduced::default();
    scene.apply_recorded(INITIAL, 0, true);
    scene.frame.unwrap()
}

fn decoded(
    frame: &Frame,
    revision: u64,
    baseline: Option<&(u64, Arc<Frame>)>,
    held: &[ImageKey],
) -> DecodedScene {
    let after = baseline.map_or(0, |(revision, _)| *revision);
    let bytes = scene_wire::encode(frame, revision, baseline, after, held).unwrap();
    scene_wire::decode(&bytes).unwrap()
}

#[test]
fn rejected_live_delta_preserves_the_previous_projection() {
    let mut scene = Scene::default();
    let frame = initial_frame();
    scene.update(decoded(&frame, 40, None, &[])).unwrap();
    let row = scene.presenter.rows.row_data(0).unwrap().glyphs;
    let draw = scene.presenter.images.layers[1].draws.row_data(0).unwrap();

    let mut changed = frame.clone();
    changed.background[0] ^= 0xff;
    changed.rows[0].cells[0].text = "X".into();
    changed.placements[0].col += 1;
    let key = image_key(&changed.placements[0]);
    let gap = (42, Arc::new(frame.clone()));
    assert_eq!(
        scene.update(decoded(&changed, 83, Some(&gap), &[key])),
        Err("scene baseline revision mismatch".into())
    );

    let mut wrong_size = changed.clone();
    wrong_size.size.cell_width = frame.size.cell_width + 1;
    let mismatched = (40, Arc::new(wrong_size.clone()));
    assert_eq!(
        scene.update(decoded(&wrong_size, 83, Some(&mismatched), &[key])),
        Err("scene baseline geometry mismatch".into())
    );
    assert_eq!(scene.reduced.revision, 40);
    assert_eq!(
        scene.reduced.frame.as_ref().unwrap().background,
        frame.background
    );
    assert_eq!(scene.presenter.rows.row_data(0).unwrap().glyphs, row);
    assert_eq!(
        scene.presenter.images.layers[1].draws.row_data(0).unwrap(),
        draw
    );

    // Native revisions can advance by more than one, and resident texture generations can be
    // omitted even on a placement change.
    let baseline = (40, Arc::new(frame));
    scene
        .update(decoded(&changed, 83, Some(&baseline), &[key]))
        .unwrap();
    assert_eq!(scene.reduced.revision, 83);
    assert_eq!(scene.reduced.frame.as_ref().unwrap().rows, changed.rows);
    assert_ne!(
        scene.presenter.images.layers[1].draws.row_data(0).unwrap(),
        draw
    );
}

#[test]
fn invalid_live_images_do_not_replace_resident_pixels() {
    let mut scene = Scene::default();
    let frame = initial_frame();
    scene.update(decoded(&frame, 20, None, &[])).unwrap();
    let mut replacement = frame.clone();
    let placement = &mut replacement.placements[0];
    placement.generation += 1;
    replacement.images.clear();

    let mut reject = |candidate: &Frame, error: &str| {
        let result = scene.update(decoded(candidate, 21, None, &[]));
        assert!(result.unwrap_err().contains(error));
        assert_eq!(scene.reduced.revision, 20);
        assert_eq!(
            scene.presenter.images.layers[1].keys,
            vec![image_key(&frame.placements[0])]
        );
    };
    reject(&replacement, "missing image generation");

    let mut zero_width = frame.images[0].as_ref().clone();
    zero_width.generation = replacement.placements[0].generation;
    zero_width.width = 0;
    zero_width.pixels.clear();
    zero_width.source = None;
    replacement.images.push(Arc::new(zero_width));
    reject(&replacement, "invalid image buffer");

    replacement.clone_from(&frame);
    let image = Arc::make_mut(&mut replacement.images[0]);
    image.pixels[0] ^= 0xff;
    image.source = None;
    reject(&replacement, "changed pixels or format");

    replacement.clone_from(&frame);
    replacement.placements[0].source_width = u32::MAX;
    reject(&replacement, "source rectangle outside image");
}

#[test]
fn omitted_generations_cannot_extend_the_active_texture_limit() {
    let mut scene = Scene::default();
    let mut frame = initial_frame();
    let mut image = frame.images.pop().unwrap().as_ref().clone();
    let mut placement = frame.placements.pop().unwrap();
    image.width = 1;
    image.height = 1;
    image.pixels.truncate(image.format.bytes_per_pixel());
    image.source = None;
    placement.source_x = 0;
    placement.source_y = 0;
    placement.source_width = 1;
    placement.source_height = 1;
    for generation in 1..=ACTIVE_TEXTURES as u64 {
        image.generation = generation;
        placement.generation = generation;
        frame.images.push(Arc::new(image.clone()));
        frame.placements.push(placement.clone());
    }
    scene.update(decoded(&frame, 30, None, &[])).unwrap();
    let held = frame.image_keys();
    image.generation += 1;
    placement.generation += 1;
    frame.images.clear();
    frame.images.push(Arc::new(image));
    frame.placements.push(placement);
    assert_eq!(
        scene.update(decoded(&frame, 31, None, &held)),
        Err("active image cache limit exceeded".into())
    );
    assert_eq!(scene.reduced.revision, 30);
    assert_eq!(
        scene.presenter.images.layers[1].draws.row_count(),
        ACTIVE_TEXTURES
    );
}
