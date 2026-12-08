use super::*;
use anyhow::ensure;

fn position(p: geometry::Projection, rect: Rect, depth: i32) -> Result<geometry::Projection> {
    ensure!(
        p.z < 0 && p.derived.is_none() && p.cells.is_none(),
        "live pixels must be natural-size below-text placements"
    );
    position_projection(p, rect, depth)
}

pub(super) fn project<'a>(
    scene: &Scene<'a>,
    index: usize,
    depth: i32,
    images_left: usize,
    placements_left: usize,
) -> Result<Option<(geometry::Prepared<'a>, usize)>> {
    let surface = &scene.surfaces[index];
    let mut local = geometry::prepare(surface.frame, surface.rect.size(scene.size))?;
    let covers: Vec<_> = scene.surfaces[index + 1..]
        .iter()
        .filter(|s| !matches!(s.content, SurfaceContent::CellsWithUnderlay(_)))
        .filter_map(Surface::cell_rect)
        .filter(|&rect| intersects(rect, surface.rect))
        .map(|rect| pixel_bounds(rect, scene.size))
        .collect();
    if covers.is_empty() {
        let images = local.original.len();
        if images > images_left || local.placements.len() > placements_left {
            return Ok(None);
        }
        for (offset, p) in local.placements.iter_mut().enumerate() {
            *p = position(*p, surface.rect, depth + offset as i32 + 1)?;
        }
        return Ok(Some((local, images)));
    }
    let mut visible_images = HashSet::new();
    let mut visible = Vec::new();
    let mut fragments = Vec::new();
    for (offset, p) in local.placements.into_iter().enumerate() {
        let p = position(p, surface.rect, depth + offset as i32 + 1)?;
        let first = visible.len();
        // Traverse one tile at a time; the stack holds only siblings along the
        // current clipping path, even if a later overlay hides all fragments.
        fragments.push((p, 0));
        while let Some((fragment, layer)) = fragments.pop() {
            if let Some(&cover) = covers.get(layer) {
                clip_projection(fragment, cover, scene.size, false, |part| {
                    fragments.push((part, layer + 1));
                });
            } else {
                if visible.len() == placements_left {
                    return Ok(None);
                }
                visible.push(fragment);
            }
        }
        if visible.len() != first && visible_images.insert(p.image) && visible_images.len() > images_left {
            return Ok(None);
        }
    }
    local.placements = visible;
    Ok(Some((local, visible_images.len())))
}

pub(super) fn show_limit(canvas: &mut Frame, scene: &Scene<'_>, index: usize, visible: &[Rect]) {
    let mut visible = Cow::Borrowed(visible);
    for upper in &scene.surfaces[index + 1..] {
        if matches!(upper.content, SurfaceContent::Annotation(_))
            && let Some(cover) = upper.cell_rect()
            && visible.iter().any(|&rect| intersects(rect, cover))
        {
            visible = Cow::Owned(visible.iter().flat_map(|&rect| subtract(rect, cover)).collect());
        }
    }
    let Some(rect) = visible.iter().max_by_key(|r| (r.width, r.height)) else { return };
    let text = if rect.width >= 22 {
        "Graphics limit reached"
    } else if rect.width >= 14 {
        "Graphics limit"
    } else {
        "Limit"
    };
    let width = rect.width.min(text.len() as u16);
    let left = rect.x + (rect.width - width) / 2;
    let row = rect.y + rect.height / 2;
    let cells = &mut canvas.rows[usize::from(row)].cells;
    for (cell, byte) in cells[usize::from(left)..usize::from(left + width)].iter_mut().zip(text.bytes()) {
        cell.text.clear();
        cell.text.push(char::from(byte));
    }
}
