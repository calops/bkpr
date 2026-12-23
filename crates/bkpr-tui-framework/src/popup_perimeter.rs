use super::*;
use crate::window::PopupRim;

/// Resolve the background as rendered, not the originating pane's logical default.
fn background(style: &Style, host: &ColorProbe) -> Option<[u8; 3]> {
    let (source, rgb, default) = if style.inverse {
        (style.foreground_source, style.foreground, host.foreground)
    } else {
        (style.background_source, style.background, host.background)
    };
    match source {
        ColorSource::Default => default.map(|_| rgb),
        ColorSource::Palette(i @ 0..=15) => host.palette.get(&usize::from(i)).copied(),
        _ => Some(rgb),
    }
}

fn points(strip: Rect) -> impl Iterator<Item = (u16, u16)> {
    (strip.y..strip.y + strip.height)
        .flat_map(move |y| (strip.x..strip.x + strip.width).map(move |x| (x, y)))
}

fn image_touches(p: &geometry::Projection, strip: Rect, size: Size) -> bool {
    let b = p.pixel_bounds(size);
    b.x < u32::from(strip.x + strip.width) * size.cell_width
        && b.x + b.width > u32::from(strip.x) * size.cell_width
        && b.y < u32::from(strip.y + strip.height) * size.cell_height
        && b.y + b.height > u32::from(strip.y) * size.cell_height
}

/// Whether an image lies under the top or bottom row. Those cells hide it, so giving
/// them back would show a hole. `images` are the placements below the popup.
pub(super) fn covers_image(scene: &Scene<'_>, index: usize, images: &[geometry::Projection]) -> bool {
    let r = scene.surfaces[index].rect;
    [r.y, (r.y + r.height).saturating_sub(1)].into_iter().any(|y| {
        let row = Rect { y, height: 1, ..r };
        images.iter().any(|p| image_touches(p, row, scene.size))
            || scene.surfaces[..index].iter().any(|lower| {
                matches!(lower.content, SurfaceContent::LivePixels(_)) && intersects(lower.rect, row)
            })
    })
}

/// The part of a popup that keeps its fill once its top and bottom rows are given back.
pub(super) fn kept(rect: Rect) -> Rect {
    Rect {
        y: rect.y + 1,
        height: rect.height - 2,
        ..rect
    }
}

/// Drop the outline of a popup whose fill stands out on its own and give its top and
/// bottom rows back to the surfaces around it. `recompose` paints one whole row without
/// this popup. Returns whether the rows were given back.
pub(super) fn adapt(
    canvas: &mut Frame,
    surface: &Surface<'_>,
    visible: &[Rect],
    images: &[geometry::Projection],
    host: &ColorProbe,
    recompose: impl Fn(&mut Frame, u16),
) -> bool {
    let SurfaceContent::AdaptivePopup {
        fill: fill @ ColorSource::Rgb(_),
        attachment,
    } = surface.content
    else {
        return false;
    };
    let r = surface.rect;
    if !host.truecolor || visible.is_empty() || r.width < 3 || r.height < 3 {
        return false;
    }
    let right = r.x + r.width;
    let bottom = r.y + r.height;
    let top = Rect { height: 1, ..r };
    let left = Rect { width: 1, ..r };
    let edges = [
        (top, r.y.checked_sub(1).map(|y| Rect { y, ..top })),
        (
            Rect {
                y: bottom - 1,
                ..top
            },
            (bottom < canvas.size.rows).then_some(Rect { y: bottom, ..top }),
        ),
        (left, r.x.checked_sub(1).map(|x| Rect { x, ..left })),
        (
            Rect {
                x: right - 1,
                ..left
            },
            (right < canvas.size.cols).then_some(Rect { x: right, ..left }),
        ),
    ];
    let exposed = |(x, y)| visible.iter().any(|clip| clip.contains(x, y));
    let mut last_distinct = None;
    for (edge, outside) in edges {
        let Some(strip) = outside else { continue };
        if images.iter().any(|p| image_touches(p, strip, canvas.size)) {
            return false;
        }
        for (point, (x, y)) in points(edge).zip(points(strip)) {
            if !exposed(point) || attachment.is_some_and(|a| a.contains(x, y)) {
                continue;
            }
            let Some(rgb) = background(&canvas.rows[y as usize].cells[x as usize].style, host)
            else {
                return false;
            };
            if last_distinct != Some(rgb) {
                if PopupRim::between(fill, ColorSource::Rgb(rgb)) == PopupRim::Outline {
                    return false;
                }
                last_distinct = Some(rgb);
            }
        }
    }
    if last_distinct.is_none() {
        return false;
    }
    // The sides already pad the text; a filled row above and below would only
    // make the card larger than its graphical counterpart.
    let rows = [r.y, bottom - 1].map(|y| (y, canvas.rows[usize::from(y)].cells.clone()));
    let mut distinct = true;
    for (y, before) in &rows {
        recompose(canvas, *y);
        let cells = &mut canvas.rows[usize::from(*y)].cells;
        // Later passes already finished the rest of the row. Take back only the
        // popup's span, plus the other half of a wide glyph it cut in two.
        let (mut start, mut end) = (usize::from(r.x), usize::from(right));
        if start > 0 && cells[start].width == 0 {
            start -= 1;
        }
        if cells.get(end).is_some_and(|cell| cell.width == 0) {
            end += 1;
        }
        cells[..start].clone_from_slice(&before[..start]);
        cells[end..].clone_from_slice(&before[end..]);
        distinct &= (r.x..right).filter(|&x| exposed((x, *y))).all(|x| {
            background(&cells[usize::from(x)].style, host)
                .is_some_and(|rgb| PopupRim::between(fill, ColorSource::Rgb(rgb)) == PopupRim::Fill)
        });
    }
    if !distinct {
        for (y, before) in rows {
            canvas.rows[usize::from(y)].cells = before;
        }
        return false;
    }
    for x in [r.x, right - 1] {
        for y in (r.y + 1..bottom - 1).filter(|&y| exposed((x, y))) {
            let text = &mut canvas.rows[usize::from(y)].cells[usize::from(x)].text;
            if text == "│" {
                text.clear();
                text.push(' ');
            }
        }
    }
    true
}
