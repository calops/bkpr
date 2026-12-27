//! One frame as plain data, for a process that can use a GPU but never sees the script.
//!
//! A scene holds draw records, a table of offsets and clips, and the glyph masks that
//! changed since the previous scene. It has no shaders, image files, paths or commands.
//! [`Reader::read`] trusts none of it.
use rune_paint::{
    ATLAS_SIZE, Instance, Kind, LayerTransform, MAX_SPATIAL_NODES, SpatialNode,
    invert_homography_3x3,
};

/// Most draw records in one scene.
pub const MAX_RECORDS: usize = 8192;
/// Most isolated layers in one scene, and how deeply they may nest. Each takes a texture.
pub const MAX_LAYERS: usize = 64;
const MAX_LAYER_DEPTH: usize = 8;
/// Most pixels of all layers together, each as large as the surface.
const MAX_LAYER_PIXELS: usize = 64 << 20;
/// Most glyph mask pages.
pub const MAX_PAGES: usize = 4;
/// Largest blur or shadow radius, in pixels.
const MAX_BLUR: f32 = 256.0;
/// Most pixels one scene may shade, as a multiple of its surface.
const MAX_OVERDRAW: f64 = 64.0;
/// Rune's vertex shader cuts to a clip only when all of its edges are smaller than this.
const CLIP_EDGE: f32 = f32::from_bits(0x7100_0000);
/// Largest encoded scene, in bytes.
pub const MAX_BYTES: usize = 16
    + MAX_RECORDS * size_of::<Instance>()
    + MAX_SPATIAL_NODES * size_of::<SpatialNode>()
    + MAX_PAGES * (8 + (ATLAS_SIZE * ATLAS_SIZE) as usize);
const _: () = assert!(MAX_BYTES <= crate::wire::MAX_SCENE);

/// Alpha masks of glyphs, `ATLAS_SIZE` wide.
#[derive(Default, Clone, PartialEq, Debug)]
pub struct Page {
    /// Whole rows of texels.
    pub texels: Vec<u8>,
    /// Grows with every change.
    pub revision: u64,
}

/// Encodes scenes, leaving out masks that were already sent.
#[derive(Default)]
pub struct Writer {
    sent: Vec<Vec<u8>>,
}

impl Writer {
    /// Append one scene. `pages` holds the used rows of every mask page.
    pub fn write(
        &mut self,
        records: &[Instance],
        nodes: &[SpatialNode],
        fade_stops: [f32; 2],
        pages: impl ExactSizeIterator<Item = Vec<u8>>,
        out: &mut Vec<u8>,
    ) -> Result<(), &'static str> {
        if records.len() > MAX_RECORDS || nodes.len() > MAX_SPATIAL_NODES || pages.len() > MAX_PAGES
        {
            return Err("it draws too much at once");
        }
        out.extend((records.len() as u32).to_le_bytes());
        out.extend((nodes.len() as u32).to_le_bytes());
        out.extend(fade_stops.iter().flat_map(|stop| stop.to_le_bytes()));
        out.extend(bytemuck::cast_slice::<_, u8>(records));
        out.extend(bytemuck::cast_slice::<_, u8>(nodes));
        self.sent.resize(pages.len(), Vec::new());
        for (index, (sent, page)) in self.sent.iter_mut().zip(pages).enumerate() {
            if *sent != page {
                out.extend((index as u32).to_le_bytes());
                out.extend((page.len() as u32 / ATLAS_SIZE).to_le_bytes());
                out.extend(&page);
                *sent = page;
            }
        }
        Ok(())
    }
}

/// Decodes and checks scenes, keeping the glyph masks between them.
#[derive(Default)]
pub struct Reader {
    /// Checked draw records of the last scene.
    pub records: Vec<Instance>,
    /// Checked offset and clip table of the last scene.
    pub nodes: Vec<SpatialNode>,
    /// Where scrolled edges fade.
    pub fade_stops: [f32; 2],
    /// Glyph masks so far.
    pub pages: Vec<Page>,
}

/// Most pixels one record can shade, following how Rune's vertex shader sizes and cuts it.
/// `placed` is false in a layer, which may move what it holds: only the size counts there.
fn shaded(
    record: &Instance,
    kind: Kind,
    node: Option<&SpatialNode>,
    surface: [f32; 2],
    placed: bool,
) -> f64 {
    let [x, y, width, height] = record.rect;
    // Neither a layer nor a turned glyph is cut to its clip.
    if kind == Kind::Layer || (kind == Kind::Glyph && record.params[0] != 0.0) {
        let side = |length: f32, limit: f32| f64::from(length.abs().min(limit));
        return side(width, surface[0]) * side(height, surface[1]);
    }
    let blur = record.params[2].abs();
    let grow = match kind {
        Kind::Glyph => 0.0,
        Kind::Shadow => 1.0 + 3.0 * blur,
        Kind::Rect | Kind::Gradient | Kind::Dashed | Kind::Radial => 1.0 + 2.0 * blur,
        _ => 1.0,
    };
    let offset = node.map_or([0.0; 2], |node| node.offset);
    let clips = [
        Some((record.clip, [0.0; 2])),
        node.map(|node| (node.clip, offset)),
    ];
    let ends = |at: f32, length: f32| (at - grow, at - grow + (length + 2.0 * grow));
    let quad = [ends(x, width), ends(y, height)];
    if quad
        .iter()
        .any(|(near, far)| !near.is_finite() || !far.is_finite())
    {
        return f64::from(surface[0]) * f64::from(surface[1]);
    }
    let side = |axis: usize| {
        let (near, far): (f32, f32) = quad[axis];
        let (mut near, mut far) = (near.min(far), near.max(far));
        for (clip, offset) in clips.into_iter().flatten() {
            let cuts = |value: &f32| value.abs() < CLIP_EDGE;
            if clip.iter().all(cuts) && offset.iter().all(cuts) {
                near = near.max(clip[axis] - offset[axis] - 1.0);
                far = far.min(clip[axis + 2] - offset[axis] + 1.0);
            }
        }
        if placed {
            near = (near + offset[axis]).max(0.0);
            far = (far + offset[axis]).min(surface[axis]);
        }
        (far - near).clamp(0.0, surface[axis])
    };
    f64::from(side(0)) * f64::from(side(1))
}

struct Bytes<'a>(&'a [u8]);

impl<'a> Bytes<'a> {
    fn take(&mut self, count: usize) -> Result<&'a [u8], &'static str> {
        let (taken, left) = self.0.split_at_checked(count).ok_or("truncated scene")?;
        self.0 = left;
        Ok(taken)
    }

    fn number(&mut self) -> Result<u32, &'static str> {
        Ok(u32::from_le_bytes(
            self.take(4)?.try_into().expect("4 bytes"),
        ))
    }

    fn list<T: bytemuck::AnyBitPattern>(&mut self, count: usize) -> Result<Vec<T>, &'static str> {
        let bytes = self.take(count * size_of::<T>())?;
        Ok(bytes
            .chunks_exact(size_of::<T>())
            .map(bytemuck::pod_read_unaligned)
            .collect())
    }
}

impl Reader {
    /// Decode one scene for a surface of this size. After an error nothing may be drawn.
    pub fn read(&mut self, bytes: &[u8], size: (u32, u32)) -> Result<(), &'static str> {
        let mut bytes = Bytes(bytes);
        let (records, nodes) = (bytes.number()? as usize, bytes.number()? as usize);
        if records > MAX_RECORDS || nodes > MAX_SPATIAL_NODES {
            return Err("scene too large");
        }
        self.fade_stops = [bytes.number()?, bytes.number()?].map(f32::from_bits);
        self.records = bytes.list(records)?;
        self.nodes = bytes.list(nodes)?;
        while !bytes.0.is_empty() {
            let (index, rows) = (bytes.number()? as usize, bytes.number()?);
            if index > self.pages.len() || index >= MAX_PAGES || rows > ATLAS_SIZE {
                return Err("bad glyph page");
            }
            let texels = bytes.take((rows * ATLAS_SIZE) as usize)?;
            if index == self.pages.len() {
                self.pages.push(Page::default());
            }
            let page = &mut self.pages[index];
            page.texels.clear();
            page.texels.extend(texels);
            page.revision += 1;
        }
        self.check(size)
    }

    fn check(&self, (width, height): (u32, u32)) -> Result<(), &'static str> {
        let finite = |values: &[f32]| values.iter().all(|value| value.is_finite());
        // "No clip" is stored as infinite or huge edges.
        let edges = |values: &[f32]| values.iter().all(|value| !value.is_nan());
        if !finite(&self.fade_stops) {
            return Err("bad number");
        }
        for node in &self.nodes {
            // The table can point back into itself, for nested fades.
            let parent = usize::from((node.meta >> 8) as u8);
            if !finite(&[node.offset[0], node.offset[1], node.opacity]) || !edges(&node.clip) {
                return Err("bad number");
            }
            if parent != 0 && parent >= self.nodes.len() {
                return Err("bad reference");
            }
        }
        let surface = [width as f32, height as f32];
        let (width, height) = (f64::from(width), f64::from(height));
        let most_layers = MAX_LAYERS.min(MAX_LAYER_PIXELS / (width * height).max(1.0) as usize);
        let mut left = width * height * MAX_OVERDRAW;
        let (mut layers, mut depth) = (0, 0usize);
        for record in &self.records {
            let fields = [
                record.rect,
                record.radii,
                record.fill,
                record.border,
                record.params,
                record.uv,
            ];
            if !finite(fields.as_flattened()) || !edges(&record.clip) {
                return Err("bad number");
            }
            let node = usize::from(record.spatial_id());
            if node != 0 && node >= self.nodes.len() {
                return Err("bad reference");
            }
            let [_, _, size, extra] = record.params;
            let kind = record.kind().ok_or("unknown record")?;
            let layered = depth > 0;
            match kind {
                Kind::Rect
                | Kind::Inset
                | Kind::Gradient
                | Kind::Segment
                | Kind::Triangle
                | Kind::Dashed
                | Kind::Radial => {}
                Kind::Shadow if size.abs() <= MAX_BLUR => {}
                Kind::Shadow => return Err("blur too large"),
                Kind::Glyph if record.radii[3] > 0.0 => return Err("outline text"),
                Kind::Glyph if size >= 0.0 && (size as usize) < self.pages.len() => {}
                Kind::Glyph => return Err("bad glyph page"),
                Kind::Layer => {
                    if size.abs() > MAX_BLUR {
                        return Err("blur too large");
                    }
                    // Plain, additive, turned or tilted. The rest need more than this scene
                    // holds.
                    if let Some(LayerTransform::Perspective(matrix)) = record.layer_transform() {
                        if invert_homography_3x3(matrix).is_none() {
                            return Err("bad number");
                        }
                    } else if ![0.0, 1.0, rune_paint::LAYER_AFFINE_PARAM].contains(&extra) {
                        return Err("unsupported effect");
                    }
                    layers += 1;
                    depth += 1;
                    if layers > most_layers || depth > MAX_LAYER_DEPTH {
                        return Err("too many layers");
                    }
                    // Each is cleared and drawn again, whatever it holds.
                    left -= width * height;
                }
                Kind::LayerEnd => depth = depth.checked_sub(1).ok_or("unbalanced layers")?,
                Kind::Image | Kind::Effect | Kind::BackdropBlur => {
                    return Err("unsupported effect");
                }
            }
            let node = (node != 0).then(|| &self.nodes[node]);
            left -= shaded(record, kind, node, surface, !layered && depth == 0);
            if left < 0.0 {
                return Err("it draws too much at once");
            }
        }
        if depth == 0 {
            Ok(())
        } else {
            Err("unbalanced layers")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: (u32, u32) = (100, 100);

    fn record(kind: Kind) -> Instance {
        let mut record: Instance = bytemuck::Zeroable::zeroed();
        record.rect = [0.0, 0.0, 10.0, 10.0];
        record.clip = rune_paint::NO_CLIP;
        record.params[1] = kind.as_f32();
        record
    }

    fn encode(records: &[Instance], nodes: &[SpatialNode]) -> Vec<u8> {
        let mut out = Vec::new();
        let page = vec![7; ATLAS_SIZE as usize];
        Writer::default()
            .write(records, nodes, [0.0; 2], [page].into_iter(), &mut out)
            .unwrap();
        out
    }

    fn read(records: &[Instance], nodes: &[SpatialNode]) -> Result<(), &'static str> {
        Reader::default().read(&encode(records, nodes), SIZE)
    }

    #[test]
    fn a_scene_survives_the_trip_and_masks_are_sent_once() {
        let mut writer = Writer::default();
        let mut reader = Reader::default();
        let page = vec![9; 2 * ATLAS_SIZE as usize];
        let mut sizes = Vec::new();
        for _ in 0..2 {
            let mut out = Vec::new();
            let records = [record(Kind::Rect), record(Kind::Glyph)];
            let pages = [page.clone()].into_iter();
            writer
                .write(&records, &[], [0.25, 0.5], pages, &mut out)
                .unwrap();
            reader.read(&out, SIZE).unwrap();
            assert_eq!(reader.records.len(), 2);
            assert_eq!(reader.fade_stops, [0.25, 0.5]);
            assert_eq!(reader.pages[0].texels, page);
            assert_eq!(reader.pages[0].revision, 1);
            sizes.push(out.len());
        }
        assert_eq!(sizes[0] - sizes[1], 8 + page.len());
    }

    #[test]
    fn every_truncation_is_refused() {
        let bytes = encode(&[record(Kind::Rect)], &[SpatialNode::IDENTITY]);
        // Ending exactly before the glyph page is a complete scene without one.
        let whole = bytes.len() - 8 - ATLAS_SIZE as usize;
        for length in (0..bytes.len()).filter(|&length| length != whole) {
            assert!(Reader::default().read(&bytes[..length], SIZE).is_err());
        }
        let mut huge = bytes;
        huge[..4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(Reader::default().read(&huge, SIZE).is_err());
    }

    #[test]
    fn records_the_gpu_process_must_not_draw_are_refused() {
        let with = |kind, change: fn(&mut Instance)| {
            let mut record = record(kind);
            change(&mut record);
            record
        };
        let end = record(Kind::LayerEnd);
        for (name, records) in [
            ("nan", vec![with(Kind::Rect, |r| r.rect[0] = f32::NAN)]),
            (
                "infinite",
                vec![with(Kind::Rect, |r| r.fill[0] = f32::INFINITY)],
            ),
            ("kind", vec![with(Kind::Rect, |r| r.params[1] = 99.0)]),
            ("image", vec![record(Kind::Image)]),
            ("effect", vec![record(Kind::Effect)]),
            ("backdrop", vec![record(Kind::BackdropBlur)]),
            ("page", vec![with(Kind::Glyph, |r| r.params[2] = 1.0)]),
            ("outline", vec![with(Kind::Glyph, |r| r.radii[3] = 1.0)]),
            ("blur", vec![with(Kind::Shadow, |r| r.params[2] = 1e6)]),
            ("node", vec![record(Kind::Rect).with_spatial_id(3)]),
            (
                "shader",
                vec![with(Kind::Layer, |r| r.params[3] = 2.0), end],
            ),
            ("open layer", vec![record(Kind::Layer)]),
            ("closed layer", vec![end]),
            (
                "deep layers",
                [vec![record(Kind::Layer); 9], vec![end; 9]].concat(),
            ),
            ("many layers", [record(Kind::Layer), end].repeat(65)),
            (
                "overdraw",
                vec![with(Kind::Rect, |r| r.rect = [0.0, 0.0, 1e9, 1e9]); 65],
            ),
        ] {
            assert!(read(&records, &[]).is_err(), "{name}");
        }
        assert_eq!(read(&[record(Kind::Layer), end], &[]), Ok(()));
        let mut node = SpatialNode::IDENTITY;
        node.meta = 5 << 8;
        assert!(read(&[], &[node, node]).is_err());
    }

    #[test]
    fn only_pixels_that_can_be_shaded_count_as_overdraw() {
        const FAR: [f32; 4] = [-9000.0, -9000.0, 8000.0, 8000.0];
        const WIDE: [f32; 4] = [-9000.0, -9000.0, 18_000.0, 18_000.0];
        let shape = |rect, clip| {
            let mut record = record(Kind::Triangle);
            (record.rect, record.clip) = (rect, clip);
            record
        };
        let node = |offset, clip| SpatialNode {
            offset,
            clip,
            ..SpatialNode::IDENTITY
        };
        let nodes = [
            SpatialNode::IDENTITY,
            node([5000.0; 2], rune_paint::NO_CLIP),
            node([5000.0; 2], [0.0, 0.0, 10.0, 10.0]),
        ];
        let open = rune_paint::NO_CLIP;
        let half = [0.0, 0.0, 100.0, f32::INFINITY];
        let turned = {
            let mut glyph = record(Kind::Glyph);
            (glyph.rect, glyph.clip) = (WIDE, [0.0, 0.0, 10.0, 10.0]);
            glyph.params[0] = 0.5;
            glyph
        };
        for (name, record, accepted) in [
            ("off the surface", shape(FAR, open), true),
            ("across the surface", shape(WIDE, open), false),
            ("clipped", shape(WIDE, [0.0, 0.0, 10.0, 10.0]), true),
            ("an open clip", shape(WIDE, half), false),
            ("moved onto it", shape(FAR, open).with_spatial_id(1), false),
            (
                "moved and clipped",
                shape(FAR, open).with_spatial_id(2),
                true,
            ),
            ("a turned glyph", turned, false),
            (
                "too wide to clip",
                shape([f32::MAX, 0.0, f32::MAX, 1e9], [0.0, 0.0, 10.0, 10.0]),
                false,
            ),
        ] {
            let read = read(&vec![record; 65], &nodes);
            assert_eq!(read.is_ok(), accepted, "{name}: {read:?}");
        }
        // A tilted layer can bring what is beside the surface into view.
        let mut layered = vec![shape(FAR, open); 65];
        layered.insert(0, record(Kind::Layer));
        layered.push(record(Kind::LayerEnd));
        assert!(read(&layered, &nodes).is_err());
    }
}
