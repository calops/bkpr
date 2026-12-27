//! Images placed in a terminal scene: which pixels to keep, and where to draw them.
//!
//! The backend sends each immutable image generation once and names it again in later scenes.
//! [`Textures`] keeps a front end's own copy of every generation that is drawn, and of a few
//! recent ones, and refuses a scene it could not draw before anything changes.

use bkpr_protocol::{
    Frame, IMAGE_MAX_BYTES, Image, ImageKey, ImageLayer, PixelFormat, Placement,
    scene_wire::DecodedScene,
};
use std::collections::{HashMap, HashSet, hash_map::Entry};

/// Generations kept after they are no longer drawn.
pub const RECENT_TEXTURES: usize = 8;
const RECENT_BYTES: usize = 64 * 1024 * 1024;
/// Distinct generations one scene may draw.
pub const ACTIVE_TEXTURES: usize = 1024;
// A decoded grayscale image is kept as RGBA, up to 4x its canonical footprint.
const ACTIVE_BYTES: usize = 4 * IMAGE_MAX_BYTES;

/// How a toolkit keeps its own copy of an image generation.
pub trait Toolkit {
    /// The copy.
    type Texture;
    /// Copy the pixels of a validated image.
    fn copy(image: &Image) -> Self::Texture;
    /// Whether this copy was made from exactly these pixels, given that size and format match.
    fn holds(texture: &Self::Texture, image: &Image) -> bool;
    /// Bytes the copy takes per pixel, at most 4.
    fn stride(_format: PixelFormat) -> usize {
        4
    }
}

/// One image draw in canonical terminal pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Draw {
    /// Band relative to the cells.
    pub layer: ImageLayer,
    /// Destination `[x, y, width, height]`, relative to the first visible cell.
    pub target: [i32; 4],
    /// Source `[x, y, width, height]` in image pixels.
    pub source: [i32; 4],
}

struct Resident<T> {
    texture: T,
    width: u32,
    height: u32,
    format: PixelFormat,
    last_drawn: u64,
}

/// The textures of one pane.
pub struct Textures<T: Toolkit> {
    resident: HashMap<ImageKey, Resident<T::Texture>>,
    epoch: u64,
}

impl<T: Toolkit> Default for Textures<T> {
    fn default() -> Self {
        Self {
            resident: HashMap::new(),
            epoch: 0,
        }
    }
}

/// The generation a placement draws.
pub fn image_key(placement: &Placement) -> ImageKey {
    ImageKey {
        id: placement.image_id,
        generation: placement.generation,
    }
}

/// Straight-alpha RGBA of one grayscale pixel, with or without its own alpha.
pub fn expand_gray(pixel: &[u8]) -> [u8; 4] {
    let gray = pixel[0];
    [gray, gray, gray, pixel.get(1).copied().unwrap_or(255)]
}

impl<T: Toolkit> Textures<T> {
    /// Number of generations held.
    pub fn len(&self) -> usize {
        self.resident.len()
    }

    /// Whether no generation is held.
    pub fn is_empty(&self) -> bool {
        self.resident.is_empty()
    }

    /// Whether this generation is held.
    pub fn contains(&self, key: &ImageKey) -> bool {
        self.resident.contains_key(key)
    }

    /// Check every image and draw of a scene. Nothing is changed.
    ///
    /// # Errors
    ///
    /// Names what makes the scene impossible to draw.
    pub fn validate(&self, update: &DecodedScene) -> Result<(), String> {
        let mut incoming = HashMap::with_capacity(update.images().len());
        for image in update.images() {
            let key = image.key();
            if !complete(image) {
                return Err(format!("invalid image buffer for {key:?}"));
            }
            if incoming
                .insert(key, (image.width, image.height, image.format))
                .is_some()
            {
                return Err(format!("duplicate image generation {key:?}"));
            }
            if let Some(resident) = self.resident.get(&key)
                && !((resident.width, resident.height, resident.format)
                    == (image.width, image.height, image.format)
                    && T::holds(&resident.texture, image))
            {
                return Err(format!("image generation {key:?} changed pixels or format"));
            }
        }

        let limit = incoming.len() + self.resident.len();
        let mut active = HashSet::with_capacity(update.placements().len().min(limit));
        let mut active_bytes = 0usize;
        let size = update.size();
        for placement in update.placements() {
            let key = image_key(placement);
            let (width, height, format) = match (incoming.get(&key), self.resident.get(&key)) {
                (Some(&extent), _) => extent,
                (None, Some(resident)) => (resident.width, resident.height, resident.format),
                (None, None) => return Err(format!("missing image generation {key:?}")),
            };
            let inside = |start: u32, length: u32, limit: u32| {
                length != 0 && u64::from(start) + u64::from(length) <= u64::from(limit)
            };
            if !inside(placement.source_x, placement.source_width, width)
                || !inside(placement.source_y, placement.source_height, height)
            {
                return Err(format!("source rectangle outside image {key:?}"));
            }
            let representable = [
                i64::from(placement.width),
                i64::from(placement.height),
                pixel_anchor(placement.col, size.cell_width, placement.offset_x),
                pixel_anchor(placement.row, size.cell_height, placement.offset_y),
            ]
            .into_iter()
            .all(|value| i32::try_from(value).is_ok());
            if !representable {
                return Err(format!("image draw coordinates out of range for {key:?}"));
            }
            if active.insert(key) {
                active_bytes = active_bytes.saturating_add(bytes::<T>(width, height, format));
                if active.len() > ACTIVE_TEXTURES || active_bytes > ACTIVE_BYTES {
                    return Err("active image cache limit exceeded".into());
                }
            }
        }
        Ok(())
    }

    /// Visit the frame's draws from back to front within each layer, copying generations that
    /// are not held yet. Returns the number of copies made.
    ///
    /// # Panics
    ///
    /// When the frame draws a [`Self::missing`] generation.
    pub fn draw(
        &mut self,
        frame: &Frame,
        mut visit: impl FnMut(ImageKey, &T::Texture, Draw),
    ) -> usize {
        self.epoch += 1;
        let mut created = 0;
        let mut placements: Vec<_> = frame.placements.iter().collect();
        placements.sort_by_key(|placement| placement.z);
        for placement in placements {
            let key = image_key(placement);
            let resident = match self.resident.entry(key) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    created += 1;
                    let image = frame
                        .images
                        .iter()
                        .find(|image| image.key() == key)
                        .expect("validated immutable image generation");
                    entry.insert(Resident {
                        texture: T::copy(image),
                        width: image.width,
                        height: image.height,
                        format: image.format,
                        last_drawn: 0,
                    })
                }
            };
            resident.last_drawn = self.epoch;
            let size = frame.size;
            let x = pixel_anchor(placement.col, size.cell_width, placement.offset_x);
            let y = pixel_anchor(placement.row, size.cell_height, placement.offset_y);
            let draw = Draw {
                layer: placement.layer,
                target: [x, y, placement.width.into(), placement.height.into()].map(clamp_int),
                source: [
                    placement.source_x,
                    placement.source_y,
                    placement.source_width,
                    placement.source_height,
                ]
                .map(|value| clamp_int(value.into())),
            };
            visit(key, &resident.texture, draw);
        }
        self.trim_recent();
        created
    }

    fn trim_recent(&mut self) {
        let mut recent: Vec<_> = self
            .resident
            .iter()
            .filter(|(_, resident)| resident.last_drawn != self.epoch)
            .map(|(&key, resident)| {
                (
                    resident.last_drawn,
                    key,
                    bytes::<T>(resident.width, resident.height, resident.format),
                )
            })
            .collect();
        recent.sort_unstable_by_key(|&(last_drawn, ..)| last_drawn);
        let mut count = recent.len();
        let mut bytes: usize = recent.iter().map(|&(.., bytes)| bytes).sum();
        for (_, key, size) in recent {
            if count <= RECENT_TEXTURES && bytes <= RECENT_BYTES {
                break;
            }
            self.resident.remove(&key);
            count -= 1;
            bytes -= size;
        }
    }
}

fn bytes<T: Toolkit>(width: u32, height: u32, format: PixelFormat) -> usize {
    width as usize * height as usize * T::stride(format)
}

fn complete(image: &Image) -> bool {
    let pixels = (image.width as usize).checked_mul(image.height as usize);
    pixels.is_some_and(|pixels| {
        pixels != 0
            && pixels.checked_mul(4).is_some()
            && pixels.checked_mul(image.format.bytes_per_pixel()) == Some(image.pixels.len())
    })
}

fn pixel_anchor(cell: i32, size: u32, offset: u32) -> i64 {
    i64::from(cell) * i64::from(size) + i64::from(offset)
}

fn clamp_int(value: i64) -> i32 {
    value.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

#[cfg(test)]
mod tests {
    use super::*;
    use bkpr_protocol::{
        Cell, ColorSource, Cursor, CursorShape, Row, Size, Style,
        scene_wire::{decode, encode},
    };
    use std::sync::Arc;

    const SIDE: u32 = 4096;

    /// Counts `STRIDE` bytes per RGB pixel without holding any.
    struct Counted<const STRIDE: usize>;

    impl<const STRIDE: usize> Toolkit for Counted<STRIDE> {
        type Texture = ();

        fn copy(_: &Image) {}

        fn holds((): &(), _: &Image) -> bool {
            true
        }

        fn stride(_: PixelFormat) -> usize {
            STRIDE
        }
    }

    fn held<const STRIDE: usize>(sides: &[u32]) -> Textures<Counted<STRIDE>> {
        let mut textures = Textures::default();
        for (generation, &side) in (1..).zip(sides) {
            textures.resident.insert(
                ImageKey { id: 1, generation },
                Resident {
                    texture: (),
                    width: side,
                    height: side,
                    format: PixelFormat::Rgb,
                    last_drawn: 0,
                },
            );
        }
        textures
    }

    fn frame(generations: u64) -> Frame {
        Frame {
            size: Size {
                cols: 1,
                rows: 1,
                cell_width: 8,
                cell_height: 16,
            },
            rows: vec![Row {
                cells: vec![Cell {
                    text: " ".into(),
                    width: 1,
                    style: Style {
                        foreground: [220; 3],
                        background: [20; 3],
                        underline_color: [220; 3],
                        foreground_source: ColorSource::Default,
                        background_source: ColorSource::Default,
                        underline_source: ColorSource::Default,
                        bold: false,
                        italic: false,
                        faint: false,
                        blink: false,
                        inverse: false,
                        invisible: false,
                        strikethrough: false,
                        overline: false,
                        underline: 0,
                    },
                    hyperlink: None,
                }],
            }],
            cursor: Cursor {
                x: 0,
                y: 0,
                visible: false,
                blinking: false,
                shape: CursorShape::Block,
                color: None,
            },
            foreground: [220; 3],
            background: [20; 3],
            palette: Vec::new(),
            images: Vec::new(),
            placements: (1..=generations)
                .map(|generation| Placement {
                    image_id: 1,
                    generation,
                    placement_id: 0,
                    col: 0,
                    row: 0,
                    offset_x: 0,
                    offset_y: 0,
                    width: 8,
                    height: 16,
                    source_x: 0,
                    source_y: 0,
                    source_width: 1,
                    source_height: 1,
                    layer: ImageLayer::BelowText,
                    z: 0,
                })
                .collect(),
            alternate_screen: false,
            mouse_reporting: false,
            scrollback_total: 1,
            scrollback_offset: 0,
        }
    }

    fn drawable<const STRIDE: usize>(generations: u64) -> bool {
        let sides = vec![SIDE; generations as usize];
        let textures = held::<STRIDE>(&sides);
        let keys: Vec<_> = textures.resident.keys().copied().collect();
        let bytes = encode(&frame(generations), 1, None, 0, &keys).unwrap();
        textures.validate(&decode(&bytes).unwrap()).is_ok()
    }

    #[test]
    fn the_active_limit_counts_the_bytes_a_toolkit_keeps() {
        assert_eq!([drawable::<3>(5), drawable::<3>(6)], [true, false]);
        assert_eq!([drawable::<4>(4), drawable::<4>(5)], [true, false]);
    }

    fn kept<const STRIDE: usize>() -> usize {
        let mut textures = held::<STRIDE>(&[SIDE, 1]);
        textures.draw(&frame(0), |_, (), _| {});
        textures.len()
    }

    #[test]
    fn the_recent_limit_counts_the_bytes_a_toolkit_keeps() {
        assert_eq!((kept::<3>(), kept::<4>()), (2, 1));
    }

    /// Keeps a copy of the pixels.
    struct Copied;

    impl Toolkit for Copied {
        type Texture = Vec<u8>;

        fn copy(image: &Image) -> Vec<u8> {
            image.pixels.clone()
        }

        fn holds(texture: &Vec<u8>, image: &Image) -> bool {
            *texture == image.pixels
        }
    }

    fn pixel(generation: u64) -> Image {
        Image {
            id: 1,
            generation,
            width: 1,
            height: 1,
            format: PixelFormat::Rgb,
            pixels: vec![generation as u8; 3],
            source: None,
        }
    }

    /// A frame drawing exactly `generations`, with the pixels of `images`.
    fn drawing(generations: &[u64], images: impl IntoIterator<Item = Image>) -> Frame {
        let mut drawn = frame(generations.len() as u64);
        for (placement, &generation) in drawn.placements.iter_mut().zip(generations) {
            placement.generation = generation;
        }
        drawn.images = images.into_iter().map(Arc::new).collect();
        drawn
    }

    fn key(generation: u64) -> ImageKey {
        ImageKey { id: 1, generation }
    }

    /// Check `frame` as the scene a backend sends that knows `held` generations are kept.
    fn check(textures: &Textures<Copied>, frame: &Frame, held: &[ImageKey]) -> Result<(), String> {
        let bytes = encode(frame, 1, None, 0, held).unwrap();
        textures.validate(&decode(&bytes).unwrap())
    }

    /// Whether the frame draws a generation that is neither held nor part of it.
    fn missing(textures: &Textures<Copied>, frame: &Frame) -> bool {
        let incoming: HashSet<_> = frame.images.iter().map(|image| image.key()).collect();
        frame
            .placements
            .iter()
            .map(image_key)
            .any(|key| !textures.contains(&key) && !incoming.contains(&key))
    }

    #[test]
    fn a_generation_no_longer_drawn_is_reused_until_newer_ones_replace_it() {
        let mut textures = Textures::<Copied>::default();
        assert_eq!(textures.draw(&drawing(&[1], [pixel(1)]), |_, _, _| {}), 1);
        assert_eq!(textures.draw(&drawing(&[], []), |_, _, _| {}), 0);
        let again = drawing(&[1], []);
        assert!(!missing(&textures, &again));
        let mut shown = Vec::new();
        let created = textures.draw(&again, |key, texture, _| shown.push((key, texture.clone())));
        assert_eq!((created, shown), (0, vec![(key(1), vec![1; 3])]));

        let last = RECENT_TEXTURES as u64 + 2;
        for generation in 2..=last {
            let next = drawing(&[generation], [pixel(generation)]);
            assert_eq!(textures.draw(&next, |_, _, _| {}), 1);
        }
        assert_eq!(textures.len(), RECENT_TEXTURES + 1);
        assert!(textures.contains(&key(last)) && !textures.contains(&key(1)));
        assert!(missing(&textures, &again));
    }

    #[test]
    fn an_image_that_cannot_be_drawn_is_refused_and_named() {
        let mut textures = Textures::<Copied>::default();
        textures.draw(&drawing(&[1], [pixel(1)]), |_, _, _| {});
        let refused = |frame: &Frame, held: &[ImageKey], error: &str| {
            let refusal = check(&textures, frame, held).unwrap_err();
            assert!(refusal.contains(error), "{refusal}");
        };
        assert_eq!(check(&textures, &drawing(&[1], [pixel(1)]), &[]), Ok(()));

        refused(&drawing(&[2], []), &[key(2)], "missing image generation");
        let empty = Image {
            width: 0,
            pixels: Vec::new(),
            ..pixel(2)
        };
        refused(&drawing(&[2], [empty]), &[], "invalid image buffer");
        let changed = Image {
            pixels: vec![9; 3],
            ..pixel(1)
        };
        refused(&drawing(&[1], [changed]), &[], "changed pixels or format");
        let mut outside = drawing(&[1], [pixel(1)]);
        outside.placements[0].source_width = u32::MAX;
        refused(&outside, &[], "source rectangle outside image");
    }

    #[test]
    fn generations_kept_from_earlier_scenes_count_towards_the_active_limit() {
        let mut textures = Textures::<Copied>::default();
        let mut generations: Vec<u64> = (1..=ACTIVE_TEXTURES as u64).collect();
        let full = drawing(&generations, generations.iter().copied().map(pixel));
        assert_eq!(check(&textures, &full, &[]), Ok(()));
        textures.draw(&full, |_, _, _| {});

        let held: Vec<_> = generations.iter().copied().map(key).collect();
        let next = ACTIVE_TEXTURES as u64 + 1;
        generations.push(next);
        assert_eq!(
            check(&textures, &drawing(&generations, [pixel(next)]), &held),
            Err("active image cache limit exceeded".into())
        );
    }
}
