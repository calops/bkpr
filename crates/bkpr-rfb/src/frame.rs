use std::ops::Range;

/// Desktop dimensions in source pixels.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Size {
    /// Number of columns.
    pub width: u16,
    /// Number of rows.
    pub height: u16,
}

impl Size {
    pub(crate) fn bounds(self) -> Rect {
        Rect {
            x: 0,
            y: 0,
            width: self.width,
            height: self.height,
        }
    }

    fn pixels(self) -> usize {
        usize::from(self.width) * usize::from(self.height)
    }
}

/// A rectangle in source pixels; the right and bottom edges are exclusive.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Rect {
    /// Left edge.
    pub x: u16,
    /// Top edge.
    pub y: u16,
    /// Number of columns.
    pub width: u16,
    /// Number of rows.
    pub height: u16,
}

impl From<vnc::Rect> for Rect {
    fn from(rect: vnc::Rect) -> Self {
        Self {
            x: rect.x,
            y: rect.y,
            width: rect.width,
            height: rect.height,
        }
    }
}

/// A complete desktop baseline with opaque, tightly packed RGBA8 pixels.
#[derive(Clone, Copy, Debug)]
pub struct Frame<'a> {
    size: Size,
    rgba: &'a [u8],
}

impl<'a> Frame<'a> {
    /// Dimensions of the borrowed image.
    pub fn size(self) -> Size {
        self.size
    }

    /// The full image in row-major order, with no padding between rows.
    pub fn rgba(self) -> &'a [u8] {
        self.rgba
    }

    /// Borrow each tightly packed row of `rect`, or `None` for an empty or out-of-bounds rectangle.
    pub fn rows(self, rect: Rect) -> Option<impl ExactSizeIterator<Item = &'a [u8]>> {
        let right = u32::from(rect.x) + u32::from(rect.width);
        let bottom = u32::from(rect.y) + u32::from(rect.height);
        if rect.width == 0
            || rect.height == 0
            || right > self.size.width.into()
            || bottom > self.size.height.into()
        {
            return None;
        }
        Some((rect.y..rect.y + rect.height).map(move |y| {
            let range = row_pixels(self.size, rect, y);
            &self.rgba[range.start * 4..range.end * 4]
        }))
    }
}

pub(crate) struct Framebuffer {
    pub(crate) size: Size,
    rgba: Vec<u8>,
    missing: Option<Coverage>,
}

impl Framebuffer {
    pub(crate) fn new(size: Size) -> Self {
        let mut frame = Self {
            size,
            rgba: Vec::new(),
            missing: None,
        };
        frame.reset(size);
        frame
    }

    pub(crate) fn reset(&mut self, size: Size) {
        self.size = size;
        self.rgba.resize(size.pixels() * 4, 0);
        // Existing bytes are not valid after a server resize. Coverage keeps them private.
        self.missing = Some(Coverage::new(size.pixels()));
    }

    pub(crate) fn frame(&self) -> Option<Frame<'_>> {
        self.missing.is_none().then_some(Frame {
            size: self.size,
            rgba: &self.rgba,
        })
    }

    // Rectangles and their lengths have already been checked before decode by vnc-rs.
    pub(crate) fn draw(&mut self, rect: Rect, data: &[u8]) {
        for (dy, src) in data.chunks_exact(usize::from(rect.width) * 4).enumerate() {
            let dst = row_pixels(self.size, rect, rect.y + dy as u16);
            for (dst, src) in self.rgba[dst.start * 4..dst.end * 4]
                .chunks_exact_mut(4)
                .zip(src.chunks_exact(4))
            {
                dst.copy_from_slice(&[src[0], src[1], src[2], 255]);
            }
        }
        self.cover(rect);
    }

    pub(crate) fn fill(&mut self, rect: Rect, mut pixel: [u8; 4]) {
        pixel[3] = 255;
        for y in rect.y..rect.y + rect.height {
            let dst = row_pixels(self.size, rect, y);
            self.rgba[dst.start * 4..dst.end * 4]
                .as_chunks_mut::<4>()
                .0
                .fill(pixel);
        }
        self.cover(rect);
    }

    pub(crate) fn copy(&mut self, dst: Rect, src: Rect) -> bool {
        if let Some(missing) = &self.missing
            && (src.y..src.y + src.height).any(|y| !missing.contains(row_pixels(self.size, src, y)))
        {
            return false;
        }
        for dy in 0..dst.height {
            // Horizontal overlap is handled by memmove; vertical overlap needs row order.
            let dy = if dst.y > src.y {
                dst.height - 1 - dy
            } else {
                dy
            };
            let src = row_pixels(self.size, src, src.y + dy);
            let dst = row_pixels(self.size, dst, dst.y + dy);
            self.rgba
                .copy_within(src.start * 4..src.end * 4, dst.start * 4);
        }
        self.cover(dst);
        true
    }

    fn cover(&mut self, rect: Rect) {
        if let Some(missing) = &mut self.missing {
            for y in rect.y..rect.y + rect.height {
                missing.add(row_pixels(self.size, rect, y));
            }
            if missing.remaining == 0 {
                self.missing = None;
            }
        }
    }
}

fn row_pixels(size: Size, rect: Rect, y: u16) -> Range<usize> {
    let start = usize::from(y) * usize::from(size.width) + usize::from(rect.x);
    start..start + usize::from(rect.width)
}

struct Coverage {
    bits: Vec<u64>,
    remaining: usize,
}

impl Coverage {
    fn new(pixels: usize) -> Self {
        Self {
            bits: vec![0; pixels.div_ceil(64)],
            remaining: pixels,
        }
    }

    fn add(&mut self, range: Range<usize>) {
        for (word, mask) in word_masks(range) {
            self.remaining -= (mask & !self.bits[word]).count_ones() as usize;
            self.bits[word] |= mask;
        }
    }

    fn contains(&self, range: Range<usize>) -> bool {
        word_masks(range).all(|(word, mask)| (self.bits[word] & mask) == mask)
    }
}

fn word_masks(range: Range<usize>) -> impl Iterator<Item = (usize, u64)> {
    (range.start / 64..range.end.div_ceil(64)).map(move |word| {
        let start = range.start.saturating_sub(word * 64);
        let end = (range.end - word * 64).min(64);
        (word, (u64::MAX << start) & (u64::MAX >> (64 - end)))
    })
}

const MAX_REGIONS: usize = 128;

#[derive(Default)]
pub(crate) struct Damage {
    rects: Vec<Rect>,
    full: bool,
}

impl Damage {
    pub(crate) fn clear(&mut self) {
        self.rects.clear();
        self.full = false;
    }

    pub(crate) fn full(&mut self, size: Size) {
        self.rects.clear();
        self.rects.push(size.bounds());
        self.full = true;
    }

    pub(crate) fn add(&mut self, mut rect: Rect, size: Size) {
        if self.full {
            return;
        }
        while let Some(previous) = self.rects.last() {
            if previous.x == rect.x
                && previous.width == rect.width
                && previous.y + previous.height == rect.y
            {
                rect.y = previous.y;
                rect.height += previous.height;
            } else if previous.y == rect.y
                && previous.height == rect.height
                && previous.x + previous.width == rect.x
            {
                rect.x = previous.x;
                rect.width += previous.width;
            } else {
                break;
            }
            self.rects.pop();
        }
        if self.rects.len() == MAX_REGIONS || rect == size.bounds() {
            self.full(size);
        } else {
            self.rects.push(rect);
        }
    }

    pub(crate) fn regions(&self) -> &[Rect] {
        &self.rects
    }
}
