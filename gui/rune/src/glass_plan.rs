//! Splits one painted frame for Android's own blur.
//!
//! Android can blur regions of the surface that holds the page, but whatever must stay sharp over
//! that blur has to lie on a second surface above it. The app still lays out and paints one tree:
//! this module reads Rune's paint list and finds where the glass of the topmost page or sheet
//! starts. Everything painted before that point stays on the page, everything from it on goes to
//! the foreground, and each glass surface from there on becomes a region for Android to blur.

use crate::appearance::RANGES;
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
    /// Whether the topmost dialog lies on the foreground, where its text can be magnified.
    pub dialog: bool,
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

/// What begins at a marker (`ui::begins`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layer {
    /// A page or a sheet over the whole window. All that lies beneath it stays on the page, where
    /// glass keeps only its tint. What lies above it stays there too, unless it has glass of its
    /// own to blur what is beneath.
    Cover = 1,
    /// A dialog without glass. It changes nothing beneath it, and lies on the foreground if that
    /// has begun.
    Dialog = 2,
}

/// Rune's paint list carries no data of the app, so a marker is a blur that Android never draws,
/// whose standard deviation in these steps of a point is the [`Layer`].
const MARKER_STEP: f32 = 1.0 / 64.0;
// No glass is mistaken for a marker.
const _: () = assert!((Layer::Dialog as u8 as f32 + 1.0) * MARKER_STEP < RANGES.blur.minimum);

impl Layer {
    /// Standard deviation, in points, of the blur that marks this layer.
    pub fn marker(self) -> f32 {
        f32::from(self as u8) * MARKER_STEP
    }

    /// The layer that a blur record marks, or `None` for glass.
    pub fn marked(record: &Instance) -> Option<Self> {
        // Rune multiplies the deviation by the device pixels per point, which it keeps beside it.
        let [sigma, _, _, pixels] = record.params;
        let steps = (sigma / pixels / MARKER_STEP).round();
        [Self::Cover, Self::Dialog]
            .into_iter()
            .find(|&layer| steps == f32::from(layer as u8))
    }
}

/// Plans the frame painted as `records`, or `None` if it shows no glass.
///
/// The foreground starts at the first glass of the topmost cover, and everything painted from
/// there on lies sharp above the page. A cover keeps all that was painted before it on the page.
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
                if let Some(layer) = Layer::marked(record) {
                    if record.fill[3] * fade > 0.0 {
                        match layer {
                            Layer::Cover => plan = None,
                            Layer::Dialog => plan.iter_mut().for_each(|plan| plan.dialog = true),
                        }
                    }
                } else if let Some(region) = region(record, fade) {
                    let plan = plan.get_or_insert_with(|| Plan {
                        split: at,
                        groups: open.clone(),
                        regions: Vec::new(),
                        dialog: false,
                    });
                    plan.regions.push(region);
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
