//! Splits one painted frame for Android's own blur.
//!
//! Android can blur regions of the surface that holds the page, but whatever must stay sharp over
//! that blur has to lie on a second surface above it. The app still lays out and paints one tree:
//! this module reads Rune's paint list and finds where the topmost glass starts. Everything
//! painted before that point stays on the page, everything from it on goes to the foreground, and
//! each glass surface becomes a region for Android to blur.

use rune::render::{Instance, Kind};

/// One rounded rectangle of the page for Android to blur, in device pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Region {
    /// Left, top, right and bottom.
    pub bounds: [f32; 4],
    /// Corner radii: top left, top right, bottom right, bottom left.
    pub radii: [f32; 4],
    /// How much of the blur shows, with the fades of everything around the glass.
    pub alpha: f32,
    /// Standard deviation of the blur.
    pub sigma: f32,
}

/// How one frame divides between the page and the foreground above it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Plan {
    /// Index of the first record of the foreground.
    pub split: usize,
    /// Fading groups open at `split`, outermost first. Both surfaces need them: the page closes
    /// them early, and the foreground opens them again.
    pub groups: Vec<usize>,
    /// What Android blurs, in paint order.
    pub regions: Vec<Region>,
    /// Glass beneath the topmost one. It is on the page, tinted but not blurred.
    pub beneath: usize,
}

impl Plan {
    /// Where the foreground starts, and the records to draw instead of `records` when fading
    /// groups are open there: the page closes them, and the foreground opens them again.
    pub fn divide(&self, records: &[Instance]) -> (usize, Option<Vec<Instance>>) {
        if self.groups.is_empty() {
            return (self.split, None);
        }
        let (page, foreground) = records.split_at(self.split);
        // A group's end says nothing about the group, so any of them closes it.
        let end = foreground
            .iter()
            .find(|record| record.kind() == Some(Kind::LayerEnd))
            .expect("Rune closes every group it opens");
        let mut own = Vec::with_capacity(records.len() + 2 * self.groups.len());
        own.extend_from_slice(page);
        own.extend(self.groups.iter().map(|_| *end));
        let split = own.len();
        own.extend(self.groups.iter().map(|&group| records[group]));
        own.extend_from_slice(foreground);
        (split, Some(own))
    }
}

/// Plans the frame painted as `records`, or `None` if it shows no glass.
///
/// Glass that something in the foreground already lies under starts the foreground anew, since
/// that something has to be on the page to be blurred. The foreground is therefore one plane
/// around the topmost glass, never a stack of them.
pub fn plan(records: &[Instance]) -> Option<Plan> {
    let mut plan: Option<Plan> = None;
    let mut open: Vec<usize> = Vec::new();
    for (at, record) in records.iter().enumerate() {
        match record.kind() {
            Some(Kind::Layer) => open.push(at),
            Some(Kind::LayerEnd) => {
                open.pop();
            }
            Some(Kind::BackdropBlur) => {
                let fade: f32 = open.iter().map(|&group| records[group].fill[3]).product();
                let Some(region) = region(record, fade) else {
                    continue;
                };
                match &mut plan {
                    Some(plan) if !painted_under(&records[plan.split..at], region.bounds) => {
                        plan.regions.push(region);
                    }
                    earlier => {
                        let beneath = earlier
                            .as_ref()
                            .map_or(0, |plan| plan.beneath + plan.regions.len());
                        *earlier = Some(Plan {
                            split: at,
                            groups: open.clone(),
                            regions: vec![region],
                            beneath,
                        });
                    }
                }
            }
            _ => {}
        }
    }
    plan
}

/// What a glass record asks Android to blur inside groups that show `fade` of their content, if
/// any of it shows.
fn region(record: &Instance, fade: f32) -> Option<Region> {
    let [x, y, width, height] = record.rect;
    let [left, top, right, bottom] = record.clip;
    let bounds = [
        x.max(left),
        y.max(top),
        (x + width).min(right),
        (y + height).min(bottom),
    ];
    let alpha = record.fill[3] * fade;
    let sigma = record.params[0];
    let shows = bounds[2] > bounds[0] && bounds[3] > bounds[1] && alpha > 0.0 && sigma > 0.0;
    if !shows {
        return None;
    }
    // A corner that the clip cuts off is square, unless the clip is itself rounded there.
    let cut = [
        [x < left, y < top],
        [x + width > right, y < top],
        [x + width > right, y + height > bottom],
        [x < left, y + height > bottom],
    ];
    let clip_radii = rune::render::unpack_clip_radii(record.fade[3]);
    let limit = (bounds[2] - bounds[0]).min(bounds[3] - bounds[1]) / 2.0;
    let radii = std::array::from_fn(|corner| {
        let radius = match cut[corner] {
            [false, false] => record.radii[corner],
            [true, true] => clip_radii[corner],
            _ => 0.0,
        };
        // Rune marks continuous corners with a negative radius.
        radius.abs().min(limit)
    });
    Some(Region {
        bounds,
        radii,
        alpha,
        sigma,
    })
}

/// Whether any of `records` paints inside `bounds`. Shadows don't count: they are soft edges of
/// neighbouring glass, and nothing to blur.
fn painted_under(records: &[Instance], bounds: [f32; 4]) -> bool {
    records.iter().any(|record| {
        let paints = !matches!(
            record.kind(),
            None | Some(Kind::Layer | Kind::LayerEnd | Kind::BackdropBlur | Kind::Shadow)
        );
        let [left, top, right, bottom] = record.layer_bounds();
        paints && left < bounds[2] && right > bounds[0] && top < bounds[3] && bottom > bounds[1]
    })
}
