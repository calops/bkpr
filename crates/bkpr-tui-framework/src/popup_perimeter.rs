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

pub(super) fn adapt(
    canvas: &mut Frame,
    surface: &Surface<'_>,
    visible: &[Rect],
    images: &[geometry::Projection],
    host: &ColorProbe,
) {
    let SurfaceContent::AdaptivePopup {
        fill: fill @ ColorSource::Rgb(_),
        title_cols,
        attachment,
    } = surface.content
    else {
        return;
    };
    let r = surface.rect;
    if !host.truecolor || visible.is_empty() || r.width < 3 || r.height < 3 {
        return;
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
            return;
        }
        for (point, (x, y)) in points(edge).zip(points(strip)) {
            if !exposed(point) || attachment.is_some_and(|a| a.contains(x, y)) {
                continue;
            }
            let Some(rgb) = background(&canvas.rows[y as usize].cells[x as usize].style, host)
            else {
                return;
            };
            if last_distinct != Some(rgb) {
                if PopupRim::between(fill, ColorSource::Rgb(rgb)) == PopupRim::Outline {
                    return;
                }
                last_distinct = Some(rgb);
            }
        }
    }
    if last_distinct.is_none() {
        return;
    }
    for (edge, _) in edges {
        for (x, y) in points(edge).filter(|&p| exposed(p)) {
            if y == r.y && x > r.x && x < right - 1 && x - r.x <= title_cols {
                continue;
            }
            let text = &mut canvas.rows[y as usize].cells[x as usize].text;
            if matches!(text.as_str(), "─" | "│" | "╭" | "╮" | "╰" | "╯") {
                text.clear();
                text.push(' ');
            }
        }
    }
}
