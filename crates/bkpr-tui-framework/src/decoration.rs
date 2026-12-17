//! Sparse rounded materials with caller-supplied geometry and colors.
//!
//! The continuous rounded-mask convolution and supersampling are adapted from
//! bkpr-zellij d7b40a37a63d4934054516f6f445488348075a62, files
//! zellij-server/src/output/recessed_frames/{depth,raster,raised}.rs.
//!
//! MIT License
//! Copyright (c) 2020 Zellij contributors
//!
//! Permission is hereby granted, free of charge, to any person obtaining a copy
//! of this software and associated documentation files (the "Software"), to deal
//! in the Software without restriction, including without limitation the rights
//! to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
//! copies of the Software, and to permit persons to whom the Software is
//! furnished to do so, subject to the following conditions:
//!
//! The above copyright notice and this permission notice shall be included in all
//! copies or substantial portions of the Software.
//!
//! THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
//! IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
//! FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
//! AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
//! LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
//! OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
//! SOFTWARE.
use crate::Rect;
use crate::render::{MAX_IMAGES, MAX_PLACEMENTS};
use bkpr_protocol::{Frame, Image, ImageLayer, Placement};
use std::sync::Arc;

/// Rounded perimeter material and interior coverage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecorationKind {
    /// Inward shadow with an opaque exterior and cell gutter.
    Recessed,
    /// Transparent overlay with an opaque mark rim along the contour.
    RecessedRim,
    /// Transparent overlay with opaque corner brackets near the four corners.
    CornerBrackets,
    /// Recess with a known opening fill, composited above backgrounds but below glyphs.
    RecessedOpaqueOpening,
    /// Exterior shadow with a transparent interior.
    Raised,
    /// Exterior shadow with an opaque interior in the sparse perimeter tiles.
    RaisedSurface,
    /// Shadowless raised face painted between the cell background and text.
    ButtonRaised,
    /// Shadowless recessed face painted between the cell background and text.
    ButtonPressed,
    /// Recessed below-text face with a solid fill, including the center tile.
    RecessedField,
    /// Flat rounded fill with transparent corners, painted below text.
    FlatSurface,
}

impl DecorationKind {
    fn fills_center(self) -> bool {
        matches!(
            self,
            Self::ButtonRaised | Self::ButtonPressed | Self::RecessedField | Self::FlatSurface
        )
    }
}

/// Physical-pixel material; fractional values use thousandths of a pixel or unit.
/// Unsupported geometry or preparation budgets leave the material unavailable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecorationStyle {
    /// Perimeter shading and coverage mode.
    pub kind: DecorationKind,
    /// RGB base for recessed gutters and raised surfaces.
    pub background: [u8; 3],
    /// RGB base for the recessed exterior and a raised highlight reference.
    pub surface: [u8; 3],
    /// RGB highlight reference.
    pub foreground: [u8; 3],
    /// RGB ink for `RecessedRim` and `CornerBrackets` mark overlays. Other
    /// kinds and `None` leave the frame unchanged.
    pub mark: Option<[u8; 3]>,
    /// Mark stroke width in thousandths of a pixel.
    pub mark_width_milli: u32,
    /// When present, marks are painted only inside a frame band of
    /// `[horizontal, vertical]` pixels from the relevant pane edges, keeping
    /// native content pixels clear.
    pub mark_frame_px: Option<[u32; 2]>,
    /// Leave the outer left gutter transparent for sidebar-adjacent panes.
    pub transparent_left_gutter: bool,
    /// Inward distance from each atlas tile's outer edge to the contour, in pixels.
    pub inset_px: [u32; 2],
    /// Output padding around the supplied logical rectangle, in physical pixels.
    pub outset_px: [u32; 2],
    /// Rounded-corner radius in physical pixels.
    pub radius_px: u32,
    /// Gaussian shadow standard deviation in thousandths of a pixel; must be nonzero.
    pub sigma_milli: u32,
    /// Shadow translation `[x, y]` in thousandths of a pixel.
    pub offset_milli: [i32; 2],
    /// Shadow opacity in thousandths, where 1000 is fully opaque.
    pub shadow_opacity_milli: u16,
    /// Bevel width in thousandths of a pixel.
    pub lip_width_milli: u32,
    /// Bevel highlight strength in thousandths.
    pub lip_highlight_milli: u16,
    /// Bevel shade strength in thousandths.
    pub lip_shade_milli: u16,
}

/// Absolute physical-pixel bounds and a half-open ownership clip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecorationGeometry {
    /// Signed `[left, top, right, bottom]` edges before material outset.
    pub bounds_px: [i64; 4],
    /// Half-open `[left, top, right, bottom]` clip, intersected with the frame.
    pub clip_px: [u32; 4],
}

/// Prepared 3×3 atlas whose eight perimeter tiles are placed without its center.
#[derive(Clone)]
pub(crate) struct PreparedDecoration {
    /// Material used to rasterize the atlas.
    pub style: DecorationStyle,
    /// Physical-pixel cell dimensions `[width, height]`.
    pub cell: [u32; 2],
    /// Shared RGBA atlas with a generation-scoped image identity.
    pub image: Arc<Image>,
    /// Verified encoded transport for the immutable atlas.
    pub(crate) png: Option<crate::PreparedTransport>,
}
impl PreparedDecoration {
    /// Append the perimeter in cell coordinates, reserving 64 IDs from `base`.
    /// Failure leaves the frame unchanged.
    pub fn place(&self, frame: &mut Frame, rect: Rect, base: u32) -> bool {
        self.place_clipped(frame, rect, base, &[])
    }

    /// Append the perimeter minus cell-coordinate exclusions.
    /// Reserve 64 IDs from `base`; failure leaves the frame unchanged.
    pub fn place_clipped(
        &self,
        frame: &mut Frame,
        rect: Rect,
        base: u32,
        exclusions: &[Rect],
    ) -> bool {
        let [cw, ch] = self.cell.map(i64::from);
        let geometry = DecorationGeometry {
            bounds_px: [
                i64::from(rect.x) * cw,
                i64::from(rect.y) * ch,
                (i64::from(rect.x) + i64::from(rect.width)) * cw,
                (i64::from(rect.y) + i64::from(rect.height)) * ch,
            ],
            clip_px: [
                0,
                0,
                u32::from(frame.size.cols) * self.cell[0],
                u32::from(frame.size.rows) * self.cell[1],
            ],
        };
        self.place_with_geometry(frame, rect, base, exclusions, geometry)
    }

    /// Append the perimeter at explicit pixel bounds, minus cell exclusions.
    /// Reserve 64 IDs from `base`; failure leaves the frame unchanged.
    pub fn place_with_geometry(
        &self,
        frame: &mut Frame,
        rect: Rect,
        base: u32,
        exclusions: &[Rect],
        geometry: DecorationGeometry,
    ) -> bool {
        let size = frame.size;
        let [cw, ch] = self.cell;
        let tw = self.image.width / 3;
        let th = self.image.height / 3;
        let [ox, oy] = self.style.outset_px;
        let [left, top, right, bottom] = geometry.bounds_px;
        let Some(width) = right
            .checked_sub(left)
            .and_then(|width| u32::try_from(width).ok())
            .and_then(|width| ox.checked_mul(2).and_then(|pad| width.checked_add(pad)))
        else {
            return false;
        };
        let Some(height) = bottom
            .checked_sub(top)
            .and_then(|height| u32::try_from(height).ok())
            .and_then(|height| oy.checked_mul(2).and_then(|pad| height.checked_add(pad)))
        else {
            return false;
        };
        let Some(origin_x) = left.checked_sub(i64::from(ox)) else {
            return false;
        };
        let Some(origin_y) = top.checked_sub(i64::from(oy)) else {
            return false;
        };
        if rect.width == 0
            || rect.height == 0
            || geometry
                .bounds_px
                .iter()
                .any(|edge| *edge < -i64::from(u32::MAX) || *edge > i64::from(u32::MAX))
            || width == 0
            || height == 0
            || origin_x.checked_add(i64::from(width)).is_none()
            || origin_y.checked_add(i64::from(height)).is_none()
            || u64::from(width)
                < 2 * (u64::from(self.style.inset_px[0]) + u64::from(self.style.radius_px))
            || u64::from(height)
                < 2 * (u64::from(self.style.inset_px[1]) + u64::from(self.style.radius_px))
            || u32::from(rect.x) + u32::from(rect.width) > u32::from(size.cols)
            || u32::from(rect.y) + u32::from(rect.height) > u32::from(size.rows)
            || [size.cell_width, size.cell_height] != self.cell
            || base.checked_add(63).is_none()
        {
            return false;
        }
        let clip_left = i64::from(geometry.clip_px[0]);
        let clip_top = i64::from(geometry.clip_px[1]);
        let clip_right = i64::from(geometry.clip_px[2]).min(i64::from(size.cols) * i64::from(cw));
        let clip_bottom = i64::from(geometry.clip_px[3]).min(i64::from(size.rows) * i64::from(ch));
        if clip_left >= clip_right || clip_top >= clip_bottom {
            return true;
        }
        // Opposing blur supports may meet in a small window. Crop at their
        // midpoint, never alter the requested radius/blur as the old atlas did.
        let ew = tw.min(width / 2);
        let eh = th.min(height / 2);
        // Keep both filtering neighbors inside the constant straight tile.
        let parts = [
            (0, 0, 0, 0, ew, eh),
            (ew, 0, tw + tw / 2, 0, width - 2 * ew, eh),
            (width - ew, 0, 3 * tw - ew, 0, ew, eh),
            (0, eh, 0, th + th / 2, ew, height - 2 * eh),
            (
                width - ew,
                eh,
                3 * tw - ew,
                th + th / 2,
                ew,
                height - 2 * eh,
            ),
            (0, height - eh, 0, 3 * th - eh, ew, eh),
            (
                ew,
                height - eh,
                tw + tw / 2,
                3 * th - eh,
                width - 2 * ew,
                eh,
            ),
            (width - ew, height - eh, 3 * tw - ew, 3 * th - eh, ew, eh),
            (
                ew,
                eh,
                tw + tw / 2,
                th + th / 2,
                width - 2 * ew,
                height - 2 * eh,
            ),
        ];
        // A bounded stack buffer keeps semantic caption cutouts allocation-free.
        // Source strips are constant along their stretched axis, so cuts retain
        // exact pixel coordinates without scaling an entire window-sized image.
        let mut fragments = [[0_u32; 8]; 64];
        let mut count = 0;
        for (index, (x, y, sx, sy, width, height)) in parts.into_iter().enumerate() {
            if matches!(self.style.kind, DecorationKind::CornerBrackets)
                && matches!(index, 1 | 3 | 4 | 6)
            {
                continue;
            }
            if index == 8 && !self.style.kind.fills_center() {
                break;
            }
            let left = (origin_x + i64::from(x)).max(clip_left);
            let top = (origin_y + i64::from(y)).max(clip_top);
            let right = (origin_x + i64::from(x + width)).min(clip_right);
            let bottom = (origin_y + i64::from(y + height)).min(clip_bottom);
            if left >= right || top >= bottom {
                continue;
            }
            let dx = (left - origin_x - i64::from(x)) as u32;
            let dy = (top - origin_y - i64::from(y)) as u32;
            let w = (right - left) as u32;
            let h = (bottom - top) as u32;
            let horizontal = matches!(index, 1 | 6 | 8);
            let vertical = matches!(index, 3 | 4 | 8);
            fragments[count] = [
                x + dx,
                y + dy,
                sx + if horizontal { 0 } else { dx },
                sy + if vertical { 0 } else { dy },
                w,
                h,
                if horizontal { 1 } else { w },
                if vertical { 1 } else { h },
            ];
            count += 1;
        }
        for exclusion in exclusions {
            let left = (i64::from(exclusion.x) * i64::from(cw) - origin_x)
                .clamp(0, i64::from(width)) as u32;
            let top = (i64::from(exclusion.y) * i64::from(ch) - origin_y)
                .clamp(0, i64::from(height)) as u32;
            let right = ((i64::from(exclusion.x) + i64::from(exclusion.width)) * i64::from(cw)
                - origin_x)
                .clamp(0, i64::from(width)) as u32;
            let bottom = ((i64::from(exclusion.y) + i64::from(exclusion.height)) * i64::from(ch)
                - origin_y)
                .clamp(0, i64::from(height)) as u32;
            if left >= right || top >= bottom {
                continue;
            }
            let mut next = [[0_u32; 8]; 64];
            let mut next_count = 0;
            for fragment in &fragments[..count] {
                let [x, y, sx, sy, w, h, sw, sh] = *fragment;
                let l = left.max(x);
                let r = right.min(x + w);
                let t = top.max(y);
                let b = bottom.min(y + h);
                let pieces = if l < r && t < b {
                    [
                        (x, y, w, t - y),
                        (x, b, w, y + h - b),
                        (x, t, l - x, b - t),
                        (r, t, x + w - r, b - t),
                    ]
                } else {
                    [(x, y, w, h), (0, 0, 0, 0), (0, 0, 0, 0), (0, 0, 0, 0)]
                };
                for (px, py, pw, ph) in pieces {
                    if pw == 0 || ph == 0 {
                        continue;
                    }
                    if next_count == next.len() {
                        return false;
                    }
                    next[next_count] = [
                        px,
                        py,
                        sx + if sw == 1 { 0 } else { px - x },
                        sy + if sh == 1 { 0 } else { py - y },
                        pw,
                        ph,
                        if sw == 1 { 1 } else { pw },
                        if sh == 1 { 1 } else { ph },
                    ];
                    next_count += 1;
                }
            }
            fragments = next;
            count = next_count;
        }
        if count > MAX_PLACEMENTS.saturating_sub(frame.placements.len()) {
            return false;
        }
        if !frame
            .images
            .iter()
            .any(|image| image.key() == self.image.key())
        {
            if frame.images.len() >= MAX_IMAGES {
                return false;
            }
            frame.images.push(Arc::clone(&self.image));
        }
        for (index, &[x, y, sx, sy, width, height, source_width, source_height]) in
            fragments[..count].iter().enumerate()
        {
            let x = (origin_x + i64::from(x)) as u32;
            let y = (origin_y + i64::from(y)) as u32;
            frame.placements.push(Placement {
                image_id: self.image.id,
                generation: self.image.generation,
                placement_id: base + index as u32,
                col: (x / cw) as i32,
                row: (y / ch) as i32,
                offset_x: x % cw,
                offset_y: y % ch,
                width,
                height,
                source_x: sx,
                source_y: sy,
                source_width,
                source_height,
                layer: if matches!(
                    self.style.kind,
                    DecorationKind::ButtonRaised
                        | DecorationKind::ButtonPressed
                        | DecorationKind::RecessedOpaqueOpening
                        | DecorationKind::RecessedField
                        | DecorationKind::FlatSurface
                ) {
                    ImageLayer::BelowText
                } else {
                    ImageLayer::AboveText
                },
                z: if self.style.kind == DecorationKind::FlatSurface {
                    -2
                } else {
                    0
                },
            });
        }
        true
    }
}

/// Return cell-aligned 3×3 atlas dimensions, or reject unsupported geometry.
pub(crate) fn atlas_size(style: DecorationStyle, cell: [u32; 2]) -> Option<[u32; 2]> {
    if cell.contains(&0) || cell.iter().any(|&side| side > 512) || style.sigma_milli == 0 {
        return None;
    }
    let sigma = f64::from(style.sigma_milli) / 1000.0;
    let marks = matches!(
        style.kind,
        DecorationKind::RecessedRim | DecorationKind::CornerBrackets
    );
    let support = if marks
        || matches!(
            style.kind,
            DecorationKind::ButtonRaised
                | DecorationKind::ButtonPressed
                | DecorationKind::FlatSurface
        ) {
        0.0
    } else {
        5.0 * sigma
    };
    let axis = |index: usize| {
        let extent = f64::from(style.inset_px[index])
            + f64::from(style.radius_px)
            + if marks {
                0.0
            } else {
                f64::from(style.offset_milli[index]).abs() / 1000.0 + support
            }
            + 1.0;
        if extent > f64::from(u32::MAX / 3) {
            return None;
        }
        (extent.ceil() as u32)
            .max(3)
            .div_ceil(cell[index])
            .checked_mul(cell[index])?
            .checked_mul(3)
    };
    Some([axis(0)?, axis(1)?])
}

struct Material {
    style: DecorationStyle,
    tile: [u32; 2],
    cell: [u32; 2],
}
impl Material {
    fn local(&self, tile: usize, mut x: f64, mut y: f64) -> (f64, f64) {
        if matches!(tile, 2 | 4 | 7) {
            x = f64::from(self.tile[0]) - x;
        }
        if matches!(tile, 5..=7) {
            y = f64::from(self.tile[1]) - y;
        }
        (x, y)
    }
    fn distance(&self, tile: usize, x: f64, y: f64) -> f64 {
        let (x, y) = self.local(tile, x, y);
        let [ix, iy] = self.style.inset_px.map(f64::from);
        match tile {
            1 | 6 => y - iy,
            3 | 4 => x - ix,
            _ => {
                let radius = f64::from(self.style.radius_px);
                let qx = ix + radius - x;
                let qy = iy + radius - y;
                radius - qx.max(0.0).hypot(qy.max(0.0)) - qx.max(qy).min(0.0)
            }
        }
    }
    fn blurred_outside(&self, tile: usize, x: f64, y: f64) -> f64 {
        let x = x - f64::from(self.style.offset_milli[0]) / 1000.0;
        let y = y - f64::from(self.style.offset_milli[1]) / 1000.0;
        let sigma = f64::from(self.style.sigma_milli) / 1000.0;
        let support = sigma * 5.0;
        let distance = self.distance(tile, x, y);
        if distance >= support {
            return 0.0;
        }
        if distance <= -support {
            return 1.0;
        }
        let (x, y) = self.local(tile, x, y);
        let [ix, iy] = self.style.inset_px.map(f64::from);
        let radius = f64::from(self.style.radius_px);
        let outside = match tile {
            1 | 6 => normal_cdf((iy - y) / sigma),
            3 | 4 => normal_cdf((ix - x) / sigma),
            _ if x >= ix + radius + support => normal_cdf((iy - y) / sigma),
            _ if y >= iy + radius + support => normal_cdf((ix - x) / sigma),
            _ => {
                let low = iy.max(y - support);
                let high = y + support;
                if high <= low {
                    return 1.0;
                }
                let step = (high - low) / 64.0;
                let mut inside = 0.0;
                for index in 0..64 {
                    let sample_y = low + (index as f64 + 0.5) * step;
                    let dy = (iy + radius - sample_y).max(0.0);
                    let boundary_x = ix + radius - (radius * radius - dy * dy).max(0.0).sqrt();
                    let z = (sample_y - y) / sigma;
                    let density =
                        (-0.5 * z * z).exp() / (sigma * (2.0 * std::f64::consts::PI).sqrt());
                    inside += density * normal_cdf((x - boundary_x) / sigma) * step;
                }
                1.0 - inside
            }
        };
        outside.clamp(0.0, 1.0)
    }
    fn bevel(&self, tile: usize, x: f64, y: f64, distance: f64) -> [f64; 3] {
        let inward = matches!(
            self.style.kind,
            DecorationKind::RaisedSurface
                | DecorationKind::ButtonRaised
                | DecorationKind::ButtonPressed
        );
        let base = if inward {
            self.style.background
        } else {
            self.style.surface
        };
        let width = f64::from(self.style.lip_width_milli) / 1000.0;
        let signed_distance = if inward { -distance } else { distance };
        let weight = if width == 0.0 {
            0.0
        } else {
            (1.0 + signed_distance / width).clamp(0.0, 1.0)
        };
        if weight == 0.0 {
            return base.map(f64::from);
        }
        let nx = self.distance(tile, x + 0.25, y) - self.distance(tile, x - 0.25, y);
        let ny = self.distance(tile, x, y + 0.25) - self.distance(tile, x, y - 0.25);
        let orientation = if inward && self.style.kind != DecorationKind::ButtonPressed {
            1.0
        } else {
            -1.0
        };
        let light = (orientation * (nx + ny) * std::f64::consts::FRAC_1_SQRT_2
            / nx.hypot(ny).max(f64::EPSILON))
        .clamp(-1.0, 1.0);
        std::array::from_fn(|c| {
            let surface = f64::from(base[c]);
            if light > 0.0 {
                let highlight = f64::from(
                    self.style.foreground[c]
                        .max(self.style.background[c])
                        .max(self.style.surface[c]),
                );
                surface
                    + (highlight - surface) * f64::from(self.style.lip_highlight_milli) / 1000.0
                        * light
                        * weight
            } else {
                surface * (1.0 + f64::from(self.style.lip_shade_milli) / 1000.0 * light * weight)
            }
        })
    }

    fn mark(&self, tile: usize, lx: f64, ly: f64, distance: f64) -> Option<[f64; 4]> {
        if distance >= 0.0 {
            return None;
        }
        let mark = self.style.mark?;
        let width = f64::from(self.style.mark_width_milli) / 1000.0;
        if width <= 0.0 || distance <= -width {
            return None;
        }
        let bracketed = match self.style.kind {
            DecorationKind::RecessedRim => true,
            DecorationKind::CornerBrackets => matches!(tile, 0 | 2 | 5 | 7),
            _ => false,
        };
        if !bracketed || !self.in_mark_frame(tile, lx, ly) {
            return None;
        }
        Some([
            f64::from(mark[0]),
            f64::from(mark[1]),
            f64::from(mark[2]),
            255.0,
        ])
    }
    fn in_mark_frame(&self, tile: usize, lx: f64, ly: f64) -> bool {
        let Some([band_x, band_y]) = self.style.mark_frame_px else {
            return true;
        };
        let horizontal = matches!(tile, 0 | 1 | 2 | 5 | 6 | 7).then_some(ly);
        let vertical = matches!(tile, 0 | 2 | 3 | 4 | 5 | 7).then_some(lx);
        horizontal.is_some_and(|edge| edge < f64::from(band_y))
            || vertical.is_some_and(|edge| edge < f64::from(band_x))
    }
    fn sample(&self, tile: usize, x: f64, y: f64) -> [f64; 4] {
        let distance = self.distance(tile, x, y);
        let (lx, ly) = self.local(tile, x, y);
        if matches!(
            self.style.kind,
            DecorationKind::RecessedRim | DecorationKind::CornerBrackets
        ) {
            return self.mark(tile, lx, ly, distance).unwrap_or([0.0; 4]);
        }
        let gutter = match tile {
            1 | 6 => ly < f64::from(self.cell[1]),
            3 | 4 => lx < f64::from(self.cell[0]),
            _ => lx < f64::from(self.cell[0]) || ly < f64::from(self.cell[1]),
        };
        let opacity = f64::from(self.style.shadow_opacity_milli) / 1000.0;
        let gutter_width = f64::from(self.style.lip_width_milli) / 1000.0;
        if self.style.transparent_left_gutter
            && (tile == 3 || matches!(tile, 0 | 5) && lx < f64::from(self.cell[0]))
            && distance < -gutter_width
        {
            return [0.0; 4];
        }
        match self.style.kind {
            DecorationKind::FlatSurface => {
                if distance < 0.0 {
                    [0.0; 4]
                } else {
                    let [r, g, b] = self.style.background.map(f64::from);
                    [r, g, b, 255.0]
                }
            }
            DecorationKind::ButtonRaised | DecorationKind::ButtonPressed => {
                if distance < 0.0 {
                    [0.0; 4]
                } else {
                    let [r, g, b] = self.bevel(tile, x, y, distance);
                    [r, g, b, 255.0]
                }
            }
            DecorationKind::Raised | DecorationKind::RaisedSurface => {
                if distance < 0.0 {
                    [
                        0.0,
                        0.0,
                        0.0,
                        (1.0 - self.blurred_outside(tile, x, y)) * opacity * 255.0,
                    ]
                } else if self.style.kind == DecorationKind::RaisedSurface {
                    let [r, g, b] = self.bevel(tile, x, y, distance);
                    [r, g, b, 255.0]
                } else {
                    [0.0; 4]
                }
            }
            DecorationKind::Recessed
            | DecorationKind::RecessedOpaqueOpening
            | DecorationKind::RecessedField
                if distance >= 0.0 =>
            {
                let shadow = opacity * self.blurred_outside(tile, x, y);
                if gutter
                    || matches!(
                        self.style.kind,
                        DecorationKind::RecessedOpaqueOpening | DecorationKind::RecessedField
                    )
                {
                    let [r, g, b] = self.style.background.map(|c| f64::from(c) * (1.0 - shadow));
                    [r, g, b, 255.0]
                } else {
                    [0.0, 0.0, 0.0, shadow * 255.0]
                }
            }
            // Rounded corners may reach into native content cells. Their
            // outside mask stays opaque, as in the source recessed material.
            DecorationKind::Recessed
            | DecorationKind::RecessedOpaqueOpening
            | DecorationKind::RecessedField => {
                let [r, g, b] = self.bevel(tile, x, y, distance);
                [r, g, b, 255.0]
            }
            // Mark overlays are handled above before any frame coverage.
            DecorationKind::RecessedRim | DecorationKind::CornerBrackets => [0.0; 4],
        }
    }
}

// Standard normal CDF; absolute error below 8e-8, as in the source material.
fn normal_cdf(value: f64) -> f64 {
    let x = value.abs();
    let t = 1.0 / (1.0 + 0.2316419 * x);
    let tail = (-0.5 * x * x).exp() / (2.0 * std::f64::consts::PI).sqrt()
        * t
        * (0.319381530
            + t * (-0.356563782 + t * (1.781477937 + t * (-1.821255978 + t * 1.330274429))));
    if value >= 0.0 { 1.0 - tail } else { tail }
}

/// Rasterize a straight-alpha RGBA atlas on the graphics worker.
/// Returns `None` for unsupported geometry or output exceeding 8 MiB.
pub(crate) fn rasterize(style: DecorationStyle, cell: [u32; 2]) -> Option<Vec<u8>> {
    let [width, height] = atlas_size(style, cell)?;
    let bytes = usize::try_from(width)
        .ok()?
        .checked_mul(usize::try_from(height).ok()?)?
        .checked_mul(4)?;
    if bytes > 8 * 1024 * 1024 {
        return None;
    }
    let tile = [width / 3, height / 3];
    let material = Material { style, tile, cell };
    let mut pixels = vec![0; bytes];
    if style.kind.fills_center() {
        for y in tile[1]..2 * tile[1] {
            let start = ((y * width + tile[0]) * 4) as usize;
            for pixel in pixels[start..start + tile[0] as usize * 4].chunks_exact_mut(4) {
                pixel[..3].copy_from_slice(&style.background);
                pixel[3] = 255;
            }
        }
    }
    for (index, (tx, ty)) in [
        (0, 0),
        (1, 0),
        (2, 0),
        (0, 1),
        (2, 1),
        (0, 2),
        (1, 2),
        (2, 2),
    ]
    .into_iter()
    .enumerate()
    {
        for y in 0..tile[1] {
            for x in 0..tile[0] {
                let dest = (((ty * tile[1] + y) * width + tx * tile[0] + x) * 4) as usize;
                let reused = if matches!(index, 1 | 6) && x > 0 {
                    Some(dest - x as usize * 4)
                } else if matches!(index, 3 | 4) && y > 0 {
                    Some(dest - (y * width) as usize * 4)
                } else {
                    None
                };
                if let Some(source) = reused {
                    pixels.copy_within(source..source + 4, dest);
                    continue;
                }
                let mut sum = [0.0; 4];
                for sy in 0..4 {
                    for sx in 0..4 {
                        let sample = material.sample(
                            index,
                            f64::from(x) + (f64::from(sx) + 0.5) / 4.0,
                            f64::from(y) + (f64::from(sy) + 0.5) / 4.0,
                        );
                        for c in 0..3 {
                            sum[c] += sample[c] * sample[3] / 255.0;
                        }
                        sum[3] += sample[3];
                    }
                }
                if sum[3] > 0.0 {
                    for c in 0..3 {
                        pixels[dest + c] =
                            (sum[c] * 255.0 / sum[3]).round().clamp(0.0, 255.0) as u8;
                    }
                    pixels[dest + 3] = (sum[3] / 16.0).round().clamp(0.0, 255.0) as u8;
                }
            }
        }
    }
    Some(pixels)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bkpr_protocol::{PixelFormat, Size};
    pub(super) fn material() -> DecorationStyle {
        DecorationStyle {
            kind: DecorationKind::Recessed,
            background: [30; 3],
            surface: [20; 3],
            foreground: [200; 3],
            mark: None,
            mark_width_milli: 0,
            mark_frame_px: None,
            transparent_left_gutter: false,
            inset_px: [5, 5],
            radius_px: 10,
            sigma_milli: 3000,
            outset_px: [0, 0],
            offset_milli: [3500, 3500],
            shadow_opacity_milli: 720,
            lip_width_milli: 1200,
            lip_highlight_milli: 240,
            lip_shade_milli: 240,
        }
    }

    #[test]
    fn transparent_left_gutter_preserves_bevel_and_inner_shadow() {
        let normal = material();
        let transparent = DecorationStyle {
            mark_width_milli: 4200,
            transparent_left_gutter: true,
            ..normal
        };
        let cell = [10, 20];
        let normal = Material {
            style: normal,
            tile: atlas_size(normal, cell).unwrap().map(|side| side / 3),
            cell,
        };
        let transparent = Material {
            style: transparent,
            tile: atlas_size(transparent, cell).unwrap().map(|side| side / 3),
            cell,
        };
        let lip = f64::from(normal.style.lip_width_milli) / 1000.0;
        let inset = f64::from(normal.style.inset_px[0]);
        for x in [0.0, inset - lip - 0.5] {
            assert_eq!(normal.sample(3, x, 20.0)[3], 255.0);
            assert_eq!(transparent.sample(3, x, 20.0), [0.0; 4]);
        }
        for x in [inset - lip / 2.0, inset, inset + 1.0, inset + 8.0] {
            assert_eq!(
                transparent.sample(3, x, 20.0),
                normal.sample(3, x, 20.0),
                "bevel and inner shadow must survive at {x}"
            );
        }
        for (left, right, exterior_y, straight_y) in [
            (0, 2, 1.0, 20.0),
            (
                5,
                7,
                f64::from(normal.tile[1]) - 1.0,
                f64::from(normal.tile[1]) - 20.0,
            ),
        ] {
            assert_eq!(normal.sample(left, 0.5, straight_y)[3], 255.0);
            assert_eq!(transparent.sample(left, 0.5, straight_y), [0.0; 4]);
            assert_eq!(transparent.sample(left, 0.5, exterior_y), [0.0; 4]);
            for (tile, x, y) in [
                (left, inset - lip / 2.0, straight_y),
                (left, inset + 1.0, straight_y),
                (left, f64::from(cell[0]) + 0.5, exterior_y),
                (right, f64::from(normal.tile[0]) - 0.5, exterior_y),
            ] {
                assert_eq!(transparent.sample(tile, x, y), normal.sample(tile, x, y));
            }
        }
    }

    #[test]
    fn rim_and_corner_marks_paint_opaque_marks_in_the_frame_band() {
        let base = material();
        let mark = [12, 220, 44];
        let cell = [10, 20];
        let tile = |style: DecorationStyle| {
            let [width, height] = atlas_size(style, cell).unwrap();
            Material {
                style,
                cell,
                tile: [width / 3, height / 3],
            }
        };
        let rim = tile(DecorationStyle {
            kind: DecorationKind::RecessedRim,
            mark: Some(mark),
            mark_width_milli: 1500,
            ..base
        });
        assert_eq!(rim.sample(3, 4.5, 20.0), [12.0, 220.0, 44.0, 255.0]);
        assert_eq!(rim.sample(3, 1.0, 20.0), [0.0; 4]);
        assert_eq!(rim.sample(3, 8.0, 20.0), [0.0; 4]);
        let brackets = tile(DecorationStyle {
            kind: DecorationKind::CornerBrackets,
            mark: Some(mark),
            mark_width_milli: 1500,
            ..base
        });
        assert_eq!(brackets.sample(0, 7.5, 7.5), [12.0, 220.0, 44.0, 255.0]);
        let opposite = f64::from(brackets.tile[0]) - 7.5;
        assert_eq!(
            brackets.sample(2, opposite, 7.5),
            [12.0, 220.0, 44.0, 255.0]
        );
        assert_eq!(brackets.sample(1, 4.5, 4.5), [0.0; 4]);
        assert_eq!(brackets.sample(0, 8.0, 8.0), [0.0; 4]);
        let unmarked = tile(DecorationStyle {
            kind: DecorationKind::RecessedRim,
            ..base
        });
        assert_eq!(unmarked.sample(3, 4.5, 20.0), [0.0; 4]);
    }

    #[test]
    fn transparent_left_gutter_preserves_focus_and_hover_marks() {
        let base = material();
        let mark = [12, 220, 44];
        for (kind, clear_tile, mark_tile) in [
            (DecorationKind::RecessedRim, (3, 0.5, 20.0), (3, 4.5, 20.0)),
            (
                DecorationKind::CornerBrackets,
                (0, 0.5, 20.0),
                (0, 7.5, 7.5),
            ),
        ] {
            let style = DecorationStyle {
                kind,
                mark: Some(mark),
                mark_width_milli: 1500,
                transparent_left_gutter: true,
                ..base
            };
            let cell = [10, 20];
            let [width, height] = atlas_size(style, cell).unwrap();
            let material = Material {
                style,
                cell,
                tile: [width / 3, height / 3],
            };
            let (tile, x, y) = clear_tile;
            assert_eq!(material.sample(tile, x, y), [0.0; 4]);
            let (tile, x, y) = mark_tile;
            assert_eq!(material.sample(tile, x, y), [12.0, 220.0, 44.0, 255.0]);
        }
        let hover = DecorationStyle {
            kind: DecorationKind::CornerBrackets,
            mark: Some(mark),
            mark_width_milli: 3000,
            transparent_left_gutter: true,
            inset_px: [9, 18],
            ..base
        };
        let cell = [10, 20];
        let [width, height] = atlas_size(hover, cell).unwrap();
        let material = Material {
            style: hover,
            cell,
            tile: [width / 3, height / 3],
        };
        assert_eq!(material.sample(3, 7.5, 20.0), [0.0; 4]);
    }

    #[test]
    fn mark_overlays_stay_outside_the_native_content_band() {
        let cell = [16, 16];
        let style = DecorationStyle {
            kind: DecorationKind::RecessedRim,
            mark: Some([12, 220, 44]),
            mark_width_milli: 4200,
            mark_frame_px: Some([32, 16]),
            inset_px: [16, 16],
            radius_px: 24,
            sigma_milli: 4800,
            lip_width_milli: 2000,
            ..material()
        };
        let [width, height] = atlas_size(style, cell).unwrap();
        let tile = [width / 3, height / 3];
        let material = Material { style, cell, tile };
        let mut mark_pixels = 0;
        let mut content_pixels = 0;
        for y in 0..tile[1] {
            for x in 0..tile[0] {
                let pixel = material.sample(0, f64::from(x) + 0.5, f64::from(y) + 0.5);
                if x < 32 && y < 16 && pixel[3] == 255.0 {
                    mark_pixels += 1;
                }
                if x >= 32 && y >= 16 {
                    content_pixels += 1;
                    assert_eq!(
                        pixel[3], 0.0,
                        "mark overlay entered native content at {x},{y}"
                    );
                }
            }
        }
        assert!(mark_pixels > 0);
        assert!(content_pixels > 0);
    }

    #[test]
    fn opaque_opening_keeps_child_color_beyond_the_cell_gutter() {
        let style = DecorationStyle {
            kind: DecorationKind::RecessedOpaqueOpening,
            ..material()
        };
        let material = Material {
            style,
            cell: [10, 20],
            tile: atlas_size(style, [10, 20]).unwrap().map(|side| side / 3),
        };
        assert_eq!(material.sample(1, 1.5, 0.5), [20.0, 20.0, 20.0, 255.0]);
        let [r, g, b, alpha] = material.sample(1, 1.5, 25.5);
        assert_eq!(alpha, 255.0);
        for channel in [r, g, b] {
            assert!((channel - 30.0).abs() < 0.1);
        }
    }

    #[test]
    fn stretched_edges_do_not_filter_neighboring_corner_tiles() {
        let transparent = DecorationStyle {
            transparent_left_gutter: true,
            ..material()
        };
        let raised = DecorationStyle {
            kind: DecorationKind::RaisedSurface,
            ..material()
        };
        let minimal = DecorationStyle {
            inset_px: [0, 0],
            radius_px: 0,
            sigma_milli: 1,
            offset_milli: [0, 0],
            lip_width_milli: 0,
            ..transparent
        };
        for (style, cell) in [
            (transparent, [10, 19]),
            (raised, [8, 16]),
            (minimal, [1, 1]),
        ] {
            let [width, height] = atlas_size(style, cell).unwrap();
            let image = Arc::new(Image {
                id: 1,
                generation: 1,
                width,
                height,
                format: PixelFormat::Rgba,
                pixels: rasterize(style, cell).unwrap(),
                source: None,
            });
            let decoration = PreparedDecoration {
                style,
                cell,
                image,
                png: None,
            };
            let mut frame = crate::graphics_frame(Size {
                cols: 120,
                rows: 60,
                cell_width: cell[0],
                cell_height: cell[1],
            });
            assert!(decoration.place(
                &mut frame,
                Rect {
                    x: 0,
                    y: 0,
                    width: 120,
                    height: 60
                },
                1,
            ));
            let pixel = |x, y| {
                let offset = ((y * width + x) * 4) as usize;
                &decoration.image.pixels[offset..offset + 4]
            };
            for placement in &frame.placements {
                let horizontal = placement.source_width == 1 && placement.width > 1;
                let vertical = placement.source_height == 1 && placement.height > 1;
                if !horizontal && !vertical {
                    continue;
                }
                let length = if horizontal {
                    placement.source_height
                } else {
                    placement.source_width
                };
                for offset in 0..length {
                    let x = placement.source_x + if horizontal { 0 } else { offset };
                    let y = placement.source_y + if vertical { 0 } else { offset };
                    let (dx, dy) = if horizontal { (1, 0) } else { (0, 1) };
                    let center = pixel(x, y);
                    assert_eq!(pixel(x - dx, y - dy), center, "{style:?}, cell={cell:?}");
                    assert_eq!(pixel(x + dx, y + dy), center, "{style:?}, cell={cell:?}");
                }
            }
        }
    }
    fn prepared() -> PreparedDecoration {
        let style = material();
        let cell = [10, 20];
        let [width, height] = atlas_size(style, cell).unwrap();
        PreparedDecoration {
            style,
            cell,
            png: None,
            image: Arc::new(Image {
                id: 1,
                generation: 1,
                width,
                height,
                format: PixelFormat::Rgba,
                pixels: vec![0; (width * height * 4) as usize],
                source: None,
            }),
        }
    }
    #[test]
    fn sparse_material_preserves_canonical_text_cursor_and_native_geometry() {
        let decoration = prepared();
        let mut frame = crate::blank(Size {
            cols: 80,
            rows: 24,
            cell_width: 10,
            cell_height: 20,
        });
        crate::text(&mut frame, 2, 2, "native content", false);
        let rows = frame.rows.clone();
        let cursor = frame.cursor.clone();
        assert!(decoration.place(
            &mut frame,
            Rect {
                x: 0,
                y: 0,
                width: 80,
                height: 24
            },
            30
        ));
        assert_eq!(frame.rows, rows);
        assert_eq!(frame.cursor, cursor);
        assert_eq!(frame.placements.len(), 8);
        assert_eq!(frame.images.len(), 1);
        assert!(frame.images[0].pixels.len() < 80 * 24 * 10 * 20 * 4);
    }

    #[test]
    fn odd_height_button_faces_are_seamless_and_share_the_plain_accent() {
        use crate::button::{Button, Materials, State};
        use crate::color::luminance;
        use palette::color_difference::Wcag21RelativeContrast;

        let cell = [9, 19];
        let [cw, ch] = cell;
        let size = Size {
            cols: 10,
            rows: 6,
            cell_width: cw,
            cell_height: ch,
        };
        let button = Button::new("Copy");
        let rect = Rect {
            x: 2,
            y: 3,
            width: button.width(),
            height: 1,
        };
        let left = u32::from(rect.x) * cw;
        let top = u32::from(rect.y) * ch;
        let right = left + u32::from(rect.width) * cw;
        let mid_x = (left + right) / 2;
        let mid_y = top + ch / 2;
        let (label_x, label_y) = (usize::from(rect.x) + 1, usize::from(rect.y));

        for (accent, hover_darkens) in [([52, 105, 170], false), ([246, 236, 225], true)] {
            let ink = bkpr_protocol::Style {
                foreground: accent,
                foreground_source: bkpr_protocol::ColorSource::Rgb(accent),
                ..crate::default_style()
            };
            let mut plain = crate::blank(size);
            button.paint(&mut plain, rect, &ink, State::Idle, false);
            let plain_label = &plain.rows[label_y].cells[label_x];
            assert_eq!(plain_label.text, "C");
            assert_eq!(plain_label.style.foreground, accent);

            let materials = Materials::new(accent, 3, 1620, 400, 420);
            let [idle, hover, pressed] = [State::Idle, State::Hover, State::Pressed].map(|state| {
                let style = materials.styles()[state as usize];
                let [width, height] = atlas_size(style, cell).unwrap();
                let decoration = PreparedDecoration {
                    style,
                    cell,
                    image: Arc::new(Image {
                        id: 1,
                        generation: 1,
                        width,
                        height,
                        format: PixelFormat::Rgba,
                        pixels: rasterize(style, cell).unwrap(),
                        source: None,
                    }),
                    png: None,
                };
                let mut frame = crate::blank(size);
                let graphical = decoration.place(&mut frame, rect, 1);
                assert!(graphical);
                button.paint(&mut frame, rect, &ink, state, graphical);
                assert_eq!(frame.rows[label_y].cells[label_x].text, plain_label.text);
                for p in &frame.placements {
                    let x = p.col as u32 * cw + p.offset_x;
                    let y = p.row as u32 * ch + p.offset_y;
                    assert!(x >= left && x + p.width <= right);
                    assert!(y >= top && y + p.height <= top + ch);
                    assert_eq!(p.layer, ImageLayer::BelowText);
                }
                let pixel = |x: u32, y: u32| {
                    let (p, dx, dy) = frame
                        .placements
                        .iter()
                        .find_map(|p| {
                            let dx = x.checked_sub(p.col as u32 * cw + p.offset_x)?;
                            let dy = y.checked_sub(p.row as u32 * ch + p.offset_y)?;
                            (dx < p.width && dy < p.height).then_some((p, dx, dy))
                        })
                        .unwrap_or_else(|| panic!("missing {state:?} material at ({x}, {y})"));
                    let sx = p.source_x + dx * p.source_width / p.width;
                    let sy = p.source_y + dy * p.source_height / p.height;
                    let offset = ((sy * width + sx) * 4) as usize;
                    <[u8; 4]>::try_from(&frame.images[0].pixels[offset..offset + 4]).unwrap()
                };
                let center = pixel(mid_x, mid_y);
                assert_eq!(center[3], 255);
                for x in left + 2..right - 2 {
                    for y in mid_y - 1..=mid_y + 1 {
                        assert_eq!(pixel(x, y), center, "{state:?} face seam at ({x}, {y})");
                    }
                }
                assert_eq!(pixel(left, top)[3], 0, "corner must be shadowless");
                let light = |[r, g, b, alpha]: [u8; 4]| {
                    assert_eq!(alpha, 255);
                    luminance([r, g, b]).luma
                };
                let upper = light(pixel(mid_x, top));
                let face = light(center);
                let lower = light(pixel(mid_x, top + ch - 1));
                if state == State::Pressed {
                    assert!(upper < face && face < lower, "pressed bevel must recede");
                } else {
                    assert!(upper > face && face > lower, "{state:?} bevel must rise");
                }
                let [r, g, b, _] = center;
                [r, g, b]
            });

            assert_eq!(idle, plain_label.style.foreground);
            assert_eq!(luminance(hover).luma < luminance(idle).luma, hover_darkens);
            assert!(luminance(hover).relative_contrast(luminance(idle)) >= 1.1);
            assert_ne!(pressed, idle);
            assert_ne!(pressed, hover);
        }
    }

    #[test]
    fn raised_light_surfaces_keep_a_visible_upper_left_facet() {
        let style = DecorationStyle {
            kind: DecorationKind::RaisedSurface,
            background: [225, 230, 235],
            surface: [250; 3],
            foreground: [25, 30, 35],
            ..material()
        };
        let [width, height] = atlas_size(style, [10, 20]).unwrap();
        let pixels = rasterize(style, [10, 20]).unwrap();
        let pixel = |x, y| {
            let start = ((y * width + x) * 4) as usize;
            &pixels[start..start + 4]
        };
        for sample in [
            pixel(width / 2, style.inset_px[1]),
            pixel(style.inset_px[0], height / 2),
        ] {
            assert_eq!(sample[3], 255);
            assert!(
                sample[..3]
                    .iter()
                    .zip(style.background)
                    .all(|(&channel, base)| channel > base)
            );
        }
        let shade = pixel(width / 2, height - style.inset_px[1] - 1);
        assert_eq!(shade[3], 255);
        assert!(
            shade[..3]
                .iter()
                .zip(style.background)
                .all(|(&channel, base)| channel < base)
        );
    }
    #[test]
    fn material_does_not_silently_shrink_to_fit_tiny_geometry() {
        let decoration = prepared();
        let mut frame = crate::blank(Size {
            cols: 2,
            rows: 1,
            cell_width: 10,
            cell_height: 20,
        });
        let original = frame.clone();
        assert!(!decoration.place(
            &mut frame,
            Rect {
                x: 0,
                y: 0,
                width: 2,
                height: 1
            },
            1
        ));
        assert_eq!(frame, original);
        let larger = DecorationStyle {
            sigma_milli: 6000,
            ..decoration.style
        };
        assert!(atlas_size(larger, decoration.cell).unwrap()[0] > decoration.image.width);
    }
    #[test]
    fn inset_shadow_is_directional_continuous_and_has_no_outer_stroke() {
        let style = material();
        let size = atlas_size(style, [10, 20]).unwrap();
        let m = Material {
            style,
            tile: [size[0] / 3, size[1] / 3],
            cell: [10, 20],
        };
        let upper = m.sample(1, 0.5, 20.5)[3];
        let lower = m.sample(6, 0.5, f64::from(m.tile[1]) - 20.5)[3];
        assert!(upper > lower);
        assert_eq!(m.sample(0, 20.0, 20.0)[..3], [0.0; 3]);
        let pixels = rasterize(style, [10, 20]).unwrap();
        let center = ((size[1] / 2 * size[0] + size[0] / 2) * 4 + 3) as usize;
        assert_eq!(pixels[center], 0);
        assert!(pixels.chunks_exact(4).any(|p| p[3] > 0 && p[3] < 255));
    }
    #[test]
    fn rounded_aperture_masks_its_exterior_beyond_the_reserved_gutter() {
        let style = DecorationStyle {
            inset_px: [8, 16],
            radius_px: 12,
            sigma_milli: 2400,
            offset_milli: [2800; 2],
            ..material()
        };
        let size = atlas_size(style, [8, 16]).unwrap();
        let m = Material {
            style,
            tile: [size[0] / 3, size[1] / 3],
            cell: [8, 16],
        };
        // Both coordinates are in native content, past its reserved gutter.
        assert!(m.distance(0, 9.0, 17.0) < 0.0);
        assert_eq!(m.sample(0, 9.0, 17.0)[3], 255.0);
        assert!(m.distance(0, 15.0, 24.0) > 0.0);
        let inside = m.sample(0, 15.0, 24.0);
        assert_eq!(inside[..3], [0.0; 3]);
        assert!(inside[3] > 0.0 && inside[3] < 255.0);
    }
    #[test]
    fn raised_material_has_only_black_translucent_outer_shadow() {
        let style = DecorationStyle {
            kind: DecorationKind::Raised,
            ..material()
        };
        let size = atlas_size(style, [10, 20]).unwrap();
        let m = Material {
            style,
            tile: [size[0] / 3, size[1] / 3],
            cell: [10, 20],
        };
        let sample = m.sample(6, 0.5, f64::from(m.tile[1]) - 4.5);
        assert_eq!(sample[..3], [0.0; 3]);
        assert!(sample[3] > 0.0 && sample[3] < 255.0);
    }
    #[test]
    fn raised_surface_bevel_is_directional_and_leaves_center_and_outer_shadow_unchanged() {
        let cell = [10, 20];
        let style = DecorationStyle {
            kind: DecorationKind::RaisedSurface,
            background: [80, 100, 120],
            inset_px: [20, 20],
            outset_px: [20, 20],
            shadow_opacity_milli: 450,
            ..material()
        };
        let [width, height] = atlas_size(style, cell).unwrap();
        let tw = width / 3;
        let th = height / 3;
        let pixels = rasterize(style, cell).unwrap();
        let pixel = |pixels: &[u8], x, y| {
            let index = ((y * width + x) * 4) as usize;
            <[u8; 4]>::try_from(&pixels[index..index + 4]).unwrap()
        };
        let top = pixel(&pixels, tw, 20);
        let left = pixel(&pixels, 20, th);
        let bottom = pixel(&pixels, tw, 3 * th - 21);
        let right = pixel(&pixels, 3 * tw - 21, th);
        assert_eq!(top, left);
        assert_eq!(bottom, right);
        assert_eq!(top[3], 255);
        assert_eq!(bottom[3], 255);
        for channel in 0..3 {
            assert!(top[channel] > style.background[channel]);
            assert!(bottom[channel] < style.background[channel]);
        }
        assert_eq!(pixel(&pixels, tw, 24), [80, 100, 120, 255]);
        let plain = rasterize(
            DecorationStyle {
                lip_width_milli: 0,
                ..style
            },
            cell,
        )
        .unwrap();
        assert_eq!(pixel(&plain, tw, 20), [80, 100, 120, 255]);
        for (x, y) in [(0, th), (19, th), (3 * tw - 20, th)] {
            assert_eq!(pixel(&pixels, x, y), pixel(&plain, x, y));
        }
        let shadow = DecorationStyle {
            kind: DecorationKind::Raised,
            ..style
        };
        assert_eq!(
            rasterize(shadow, cell).unwrap(),
            rasterize(
                DecorationStyle {
                    lip_width_milli: 0,
                    ..shadow
                },
                cell
            )
            .unwrap(),
        );
    }
    #[test]
    fn raised_surface_raster_fills_only_the_opening_and_excludes_retained_body_cells() {
        let cell = [10, 20];
        let style = DecorationStyle {
            kind: DecorationKind::RaisedSurface,
            background: [80, 100, 120],
            inset_px: [20, 20],
            outset_px: [20, 20],
            shadow_opacity_milli: 450,
            lip_width_milli: 0,
            ..material()
        };
        let [width, height] = atlas_size(style, cell).unwrap();
        let image = Arc::new(Image {
            id: 12,
            generation: 1,
            width,
            height,
            format: PixelFormat::Rgba,
            pixels: rasterize(style, cell).unwrap(),
            source: None,
        });
        let tw = width / 3;
        let th = height / 3;
        let pixel = |x, y| {
            let index = ((y * width + x) * 4) as usize;
            <[u8; 4]>::try_from(&image.pixels[index..index + 4]).unwrap()
        };
        assert_eq!(pixel(22, th), [80, 100, 120, 255]);
        assert_eq!(pixel(0, th)[3], 0);
        let shadow = pixel(2 * tw + tw - 19, th);
        assert_eq!(shadow[..3], [0; 3]);
        assert!(shadow[3] > 0 && shadow[3] < 255);
        assert_eq!(pixel(3 * tw - 1, th)[3], 0);
        let decoration = PreparedDecoration {
            style,
            cell,
            image,
            png: None,
        };
        let mut frame = crate::blank(Size {
            cols: 80,
            rows: 24,
            cell_width: 10,
            cell_height: 20,
        });
        crate::text(&mut frame, 7, 5, "retained guide body", false);
        let rows = frame.rows.clone();
        let cursor = frame.cursor.clone();
        let body = Rect {
            x: 7,
            y: 5,
            width: 26,
            height: 6,
        };
        assert!(decoration.place_clipped(
            &mut frame,
            Rect {
                x: 5,
                y: 4,
                width: 30,
                height: 8
            },
            128,
            &[body],
        ));
        assert_eq!(frame.rows, rows);
        assert_eq!(frame.cursor, cursor);
        assert!(frame.placements.iter().all(|p| {
            let x = p.col as u32 * 10 + p.offset_x;
            let y = p.row as u32 * 20 + p.offset_y;
            x + p.width <= 70 || x >= 330 || y + p.height <= 100 || y >= 220
        }));
        assert_eq!(frame.images.len(), 1);
        assert!(Arc::ptr_eq(&frame.images[0], &decoration.image));
    }
    #[test]
    fn caption_cutout_preserves_text_and_only_removes_its_material_pixels() {
        let decoration = prepared();
        let mut frame = crate::blank(Size {
            cols: 80,
            rows: 24,
            cell_width: 10,
            cell_height: 20,
        });
        crate::text(&mut frame, 1, 23, " pane title ", false);
        let original_rows = frame.rows.clone();
        let caption = Rect {
            x: 1,
            y: 23,
            width: 12,
            height: 1,
        };
        assert!(decoration.place_clipped(
            &mut frame,
            Rect {
                x: 0,
                y: 0,
                width: 80,
                height: 24
            },
            64,
            &[caption]
        ));
        assert_eq!(frame.rows, original_rows);
        assert!(frame.placements.iter().all(|p| {
            let x = p.col as u32 * 10 + p.offset_x;
            let y = p.row as u32 * 20 + p.offset_y;
            x >= 130 || x + p.width <= 10 || y >= 480 || y + p.height <= 460
        }));
        assert!(
            frame
                .placements
                .iter()
                .any(|p| p.row == 22 && p.width > 100)
        );
    }
    #[test]
    fn raised_shadow_extends_outside_popup_and_clips_at_the_screen_origin() {
        let style = DecorationStyle {
            kind: DecorationKind::Raised,
            inset_px: [20, 20],
            outset_px: [20, 20],
            shadow_opacity_milli: 450,
            lip_width_milli: 0,
            lip_highlight_milli: 0,
            lip_shade_milli: 0,
            ..material()
        };
        let [width, height] = atlas_size(style, [10, 20]).unwrap();
        let decoration = PreparedDecoration {
            style,
            cell: [10, 20],
            png: None,
            image: Arc::new(Image {
                id: 2,
                generation: 1,
                width,
                height,
                format: PixelFormat::Rgba,
                pixels: rasterize(style, [10, 20]).unwrap(),
                source: None,
            }),
        };
        let size = Size {
            cols: 80,
            rows: 24,
            cell_width: 10,
            cell_height: 20,
        };
        let mut frame = crate::graphics_frame(size);
        assert!(decoration.place(
            &mut frame,
            Rect {
                x: 5,
                y: 4,
                width: 30,
                height: 8
            },
            0
        ));
        assert!(frame.rows.is_empty());
        assert!(frame.placements.iter().any(|p| p.col < 5 || p.row < 4));
        let mut edge = crate::graphics_frame(size);
        assert!(decoration.place(
            &mut edge,
            Rect {
                x: 0,
                y: 0,
                width: 30,
                height: 8
            },
            0
        ));
        assert!(edge.placements.iter().all(|p| p.col >= 0 && p.row >= 0));
    }
    #[test]
    fn four_straight_edges_are_constant_axis_textures_not_per_cell_images() {
        let mut decoration = prepared();
        Arc::get_mut(&mut decoration.image).unwrap().pixels =
            rasterize(decoration.style, decoration.cell).unwrap();
        let image = &decoration.image;
        let tw = image.width / 3;
        let th = image.height / 3;
        let pixel = |x, y| {
            let start = ((y * image.width + x) * 4) as usize;
            &image.pixels[start..start + 4]
        };
        for (tx, ty) in [(1, 0), (1, 2)] {
            for y in 0..th {
                for x in 1..tw {
                    assert_eq!(pixel(tx * tw, ty * th + y), pixel(tx * tw + x, ty * th + y));
                }
            }
        }
        for (tx, ty) in [(0, 1), (2, 1)] {
            for x in 0..tw {
                for y in 1..th {
                    assert_eq!(pixel(tx * tw + x, ty * th), pixel(tx * tw + x, ty * th + y));
                }
            }
        }
        for cols in [80, 120, 240] {
            let size = Size {
                cols,
                rows: 40,
                cell_width: 10,
                cell_height: 20,
            };
            let mut frame = crate::graphics_frame(size);
            assert!(decoration.place(
                &mut frame,
                Rect {
                    x: 0,
                    y: 0,
                    width: cols,
                    height: 40
                },
                0
            ));
            assert_eq!(frame.placements.len(), 8);
            assert_eq!(
                frame
                    .placements
                    .iter()
                    .filter(|p| p.source_width == 1)
                    .count(),
                2
            );
            assert_eq!(
                frame
                    .placements
                    .iter()
                    .filter(|p| p.source_height == 1)
                    .count(),
                2
            );
            assert!(Arc::ptr_eq(&frame.images[0], image));
        }
    }
    #[test]
    fn physical_openings_match_native_columns_and_both_separator_axes() {
        for cell in [[8, 16], [9, 20], [14, 9]] {
            let [cw, ch] = cell;
            let style = DecorationStyle {
                inset_px: cell,
                radius_px: (cw * 3 / 2).min(2 * ch),
                shadow_opacity_milli: 0,
                lip_width_milli: 0,
                ..material()
            };
            let [width, height] = atlas_size(style, cell).unwrap();
            let decoration = PreparedDecoration {
                style,
                cell,
                png: None,
                image: Arc::new(Image {
                    id: 7,
                    generation: 1,
                    width,
                    height,
                    format: PixelFormat::Rgba,
                    pixels: rasterize(style, cell).unwrap(),
                    source: None,
                }),
            };
            let size = Size {
                cols: 40,
                rows: 24,
                cell_width: cw,
                cell_height: ch,
            };
            let delta = i64::from(ch.saturating_sub(cw));
            let floor = delta.div_euclid(2);
            let ceil = delta - floor;
            for horizontal in [false, true] {
                let mut frame = crate::blank(size);
                crate::text(&mut frame, 2, 2, "native", false);
                let native_rows = frame.rows.clone();
                let native_cursor = frame.cursor.clone();
                let (rects, bounds, clips, start) = if horizontal {
                    let mid = 11 * ch + ch / 2;
                    (
                        [
                            Rect {
                                x: 0,
                                y: 0,
                                width: 40,
                                height: 12,
                            },
                            Rect {
                                x: 0,
                                y: 11,
                                width: 40,
                                height: 13,
                            },
                        ],
                        [
                            [0, -delta, i64::from(40 * cw), i64::from(12 * ch) + floor],
                            [
                                0,
                                i64::from(11 * ch) - ceil,
                                i64::from(40 * cw),
                                i64::from(24 * ch) + delta,
                            ],
                        ],
                        [[0, 0, 40 * cw, mid], [0, mid, 40 * cw, 24 * ch]],
                        (i64::from(11 * ch) + floor) as u32,
                    )
                } else {
                    let mid = 19 * cw + cw / 2;
                    (
                        [
                            Rect {
                                x: 0,
                                y: 0,
                                width: 20,
                                height: 24,
                            },
                            Rect {
                                x: 19,
                                y: 0,
                                width: 21,
                                height: 24,
                            },
                        ],
                        [
                            [0, -delta, i64::from(20 * cw), i64::from(24 * ch) + delta],
                            [
                                i64::from(19 * cw),
                                -delta,
                                i64::from(40 * cw),
                                i64::from(24 * ch) + delta,
                            ],
                        ],
                        [[0, 0, mid, 24 * ch], [mid, 0, 40 * cw, 24 * ch]],
                        19 * cw,
                    )
                };
                for i in 0..2 {
                    assert!(decoration.place_with_geometry(
                        &mut frame,
                        rects[i],
                        i as u32 * 64,
                        &[],
                        DecorationGeometry {
                            bounds_px: bounds[i],
                            clip_px: clips[i]
                        },
                    ));
                }
                let pixel = |coordinate| {
                    let (x, y) = if horizontal {
                        (20 * cw, coordinate)
                    } else {
                        (coordinate, 12 * ch)
                    };
                    let p = frame
                        .placements
                        .iter()
                        .find(|p| {
                            let left = p.col as u32 * cw + p.offset_x;
                            let top = p.row as u32 * ch + p.offset_y;
                            x >= left && x < left + p.width && y >= top && y < top + p.height
                        })
                        .unwrap();
                    let sx = p.source_x
                        + if p.source_width == 1 {
                            0
                        } else {
                            x - p.col as u32 * cw - p.offset_x
                        };
                    let sy = p.source_y
                        + if p.source_height == 1 {
                            0
                        } else {
                            y - p.row as u32 * ch - p.offset_y
                        };
                    let index = ((sy * width + sx) * 4) as usize;
                    <[u8; 4]>::try_from(&decoration.image.pixels[index..index + 4]).unwrap()
                };
                let thickness = if horizontal { cw.min(ch) } else { cw };
                for coordinate in start..start + thickness {
                    assert_eq!(
                        pixel(coordinate),
                        [20, 20, 20, 255],
                        "{cell:?}, horizontal={horizontal}"
                    );
                }
                for coordinate in [start - 1, start + thickness] {
                    assert_eq!(pixel(coordinate)[3], 0);
                }
                assert_eq!(frame.rows, native_rows);
                assert_eq!(frame.cursor, native_cursor);
                assert_eq!(frame.images.len(), 1);
                assert!(Arc::ptr_eq(&frame.images[0], &decoration.image));
            }
        }
    }
}
