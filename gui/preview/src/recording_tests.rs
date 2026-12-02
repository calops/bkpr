use super::super::{Reduced, Replay};
use super::*;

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
        let (replaces_grid, replaces_draws) = scene.apply(wire, index, index == 0);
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
        reference.apply(snapshot, index, true);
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
    scene.apply(super::super::INITIAL, 0, true);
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
    assert!(!images.missing_resources(&frame));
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
    assert!(!images.textures.contains_key(&key));
    assert!(images.textures.contains_key(&image_key(&placement)));
    frame.placements[0].generation = key.generation;
    assert!(images.missing_resources(&frame));
}
