//! Bkpr's embedded decorative artwork. Generic preparation and scene resources
//! belong to the terminal UI framework; this wrapper owns only marker policy.
use crate::appearance::Region;
use bkpr_protocol::{ColorSource, Frame, ImageKey, Size};
use bkpr_tui_framework::{
    ColorProbe, Rect,
    decoration::{DecorationGeometry, DecorationStyle},
    graphics::{SvgAsset, SvgGraphics},
};
use std::{io, os::fd::RawFd};

#[used]
static NOTICES: &str = concat!(
    include_str!("../assets/NOTICE"),
    include_str!("../assets/MaterialDesign-LICENSE"),
    include_str!("../assets/Apache-2.0.txt"),
);
static ASSETS: &[SvgAsset] = &[
    SvgAsset {
        id: 1,
        svg: include_str!("../assets/bee.svg"),
    },
    SvgAsset {
        id: 2,
        svg: include_str!("../assets/hive.svg"),
    },
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Artwork {
    Bee,
    BeeHidden,
    Hive,
}

type DecorationEvidence = (
    bool,
    Option<[u8; 3]>,
    Option<[u8; 3]>,
    u32,
    u32,
    [Option<[u8; 3]>; 5],
);

#[derive(Default)]
struct PaneGeometry {
    cell: [u32; 2],
    rects: Vec<Rect>,
    placements: Vec<DecorationGeometry>,
}

impl PaneGeometry {
    fn prepare(&mut self, size: Size, rects: impl Iterator<Item = Rect> + Clone) {
        let cell = [size.cell_width, size.cell_height];
        if self.cell == cell && self.rects.iter().copied().eq(rects.clone()) {
            return;
        }
        self.cell = cell;
        self.rects.clear();
        self.rects.extend(rects);
        self.placements.clear();
        let [cw, ch] = cell;
        let excess = i64::from(ch.saturating_sub(cw));
        for rect in &self.rects {
            let left = u32::from(rect.x);
            let top = u32::from(rect.y);
            let right = left + u32::from(rect.width);
            let bottom = top + u32::from(rect.height);
            let mut shared = [false; 4];
            for other in &self.rects {
                if std::ptr::eq(rect, other) {
                    continue;
                }
                let ol = u32::from(other.x);
                let ot = u32::from(other.y);
                let or = ol + u32::from(other.width);
                let ob = ot + u32::from(other.height);
                // Native split frames overlap by one cell. A corner-only
                // contact does not own any part of the straight separator.
                if bottom.min(ob).saturating_sub(top.max(ot)) > 1 {
                    shared[0] |= or == left + 1;
                    shared[2] |= ol + 1 == right;
                }
                if right.min(or).saturating_sub(left.max(ol)) > 1 {
                    shared[1] |= ob == top + 1;
                    shared[3] |= ot + 1 == bottom;
                }
            }
            let [left, top, right, bottom] = [left * cw, top * ch, right * cw, bottom * ch];
            self.placements.push(DecorationGeometry {
                bounds_px: [
                    i64::from(left),
                    i64::from(top) - if shared[1] { (excess + 1) / 2 } else { excess },
                    i64::from(right),
                    i64::from(bottom) + if shared[3] { excess / 2 } else { excess },
                ],
                clip_px: [
                    left + if shared[0] { cw / 2 } else { 0 },
                    top + if shared[1] { ch / 2 } else { 0 },
                    right - if shared[2] { cw - cw / 2 } else { 0 },
                    bottom - if shared[3] { ch - ch / 2 } else { 0 },
                ],
            });
        }
    }

    fn geometry(
        &self,
        index: usize,
        inset: Option<[u32; 2]>,
    ) -> Option<(Rect, DecorationGeometry)> {
        let (&rect, &geometry) = self.rects.get(index).zip(self.placements.get(index))?;
        if rect.width < 3 || rect.height < 3 {
            return None;
        }
        let geometry = match inset {
            Some(inset) => inset_geometry(geometry, inset)?,
            None => geometry,
        };
        Some((rect, geometry))
    }

    fn place(
        &self,
        graphics: &SvgGraphics,
        frame: &mut Frame,
        index: usize,
        base: u32,
        style: DecorationStyle,
        exclusions: &[Rect],
    ) -> bool {
        let Some((rect, geometry)) = self.geometry(index, None) else {
            return false;
        };
        graphics.decorate_window_with_geometry(frame, rect, style, base, exclusions, geometry)
    }
}

fn inset_geometry(geometry: DecorationGeometry, inset: [u32; 2]) -> Option<DecorationGeometry> {
    let [ix, iy] = inset.map(i64::from);
    let [left, top, right, bottom] = geometry.bounds_px;
    let bounds_px = [
        left.checked_add(ix)?,
        top.checked_add(iy)?,
        right.checked_sub(ix)?,
        bottom.checked_sub(iy)?,
    ];
    (bounds_px[0] < bounds_px[2] && bounds_px[1] < bounds_px[3]).then_some(DecorationGeometry {
        bounds_px,
        ..geometry
    })
}

const NATIVE_PANE: usize = 0;
const RAISED_PANE: usize = 1;
const SIDEBAR_EDGE_PANE: usize = 11;
const CHAT_PANE: usize = 12;
const CYAN_PANE: usize = 13;
const CHAT_CARD: usize = 23;
const FOCUS_PANE: usize = 24;
const HOVER_PANE: usize = 25;
const PANE_STYLES: usize = 26;
const PANE_MATERIAL_INDICES: [usize; 4] = [NATIVE_PANE, SIDEBAR_EDGE_PANE, FOCUS_PANE, HOVER_PANE];

/// Shared scene resource ceilings available to pane chrome.
#[derive(Clone, Copy)]
pub(crate) struct PaneLimits {
    /// Maximum distinct images the chrome frame may hold in this scene.
    pub(crate) images: usize,
    /// Maximum placements the chrome frame may hold in this scene.
    pub(crate) placements: usize,
}

/// Base pane frame placement request.
#[derive(Clone, Copy)]
pub(crate) struct PaneBase<'a> {
    pub(crate) transparent_left_gutter: bool,
    pub(crate) exclusions: &'a [Rect],
    pub(crate) limits: PaneLimits,
}

/// Focus or hover overlay placement request.
#[derive(Clone, Copy)]
pub(crate) struct PaneOverlay<'a> {
    pub(crate) chrome: bkpr_tui_framework::window::PaneChrome,
    pub(crate) exclusions: &'a [Rect],
    pub(crate) limits: PaneLimits,
}

pub(crate) enum FormControlFace {
    Action,
    Neutral,
    Recessed { focused: bool },
}

impl From<bkpr_tui_framework::button::Choice> for FormControlFace {
    fn from(choice: bkpr_tui_framework::button::Choice) -> Self {
        match choice {
            bkpr_tui_framework::button::Choice::Cancel => Self::Neutral,
            bkpr_tui_framework::button::Choice::Affirm => Self::Action,
        }
    }
}

#[derive(Default)]
struct SplitGeometry {
    workspace: PaneGeometry,
    chat: PaneGeometry,
    chat_cutouts: Vec<Rect>,
}
pub(crate) struct ChromeGraphics(
    SvgGraphics,
    Option<[DecorationStyle; PANE_STYLES]>,
    Option<DecorationEvidence>,
    SplitGeometry,
    Option<[bkpr_tui_framework::button::Materials; 2]>,
    Option<bkpr_tui_framework::form::RecessedFields>,
);
impl ChromeGraphics {
    pub(crate) fn new(cache_root: Option<std::path::PathBuf>) -> io::Result<Self> {
        std::hint::black_box(NOTICES);
        SvgGraphics::new_with_cache(ASSETS, 2, 1, cache_root)
            .map(|graphics| Self(graphics, None, None, SplitGeometry::default(), None, None))
    }
    pub(crate) fn register_uploads(&mut self, terminal: &mut bkpr_tui_framework::TerminalGuard) {
        self.0.register_uploads(terminal);
    }
    pub(crate) fn wake_fd(&self) -> RawFd {
        self.0.wake_fd()
    }
    pub(crate) fn decorations_ready(&self) -> bool {
        let Some(styles) = self.1 else {
            return false;
        };
        self.0.decoration_key(styles[NATIVE_PANE]).is_some()
            || self.0.decoration_key(styles[SIDEBAR_EDGE_PANE]).is_some()
    }
    pub(crate) fn drain(&mut self) -> io::Result<bool> {
        self.0.drain()
    }
    /// Select decorative presentation only; native pane images and actual host
    /// capability evidence are independent. Call before preparing each frame.
    pub(crate) fn set_enabled(&mut self, enabled: bool) -> bool {
        self.0.set_enabled(enabled)
    }
    pub(crate) fn prepare_tree_guides(&mut self, theme: &bkpr_tui_framework::Theme) {
        self.0.tree_guide_inks([
            theme.ink(bkpr_tui_framework::Role::Base, false),
            crate::appearance::inactive_tree_guide_ink(theme),
        ]);
    }

    pub(crate) fn draw_tree_guides(
        &self,
        rows: &[crate::controller::GuideRow],
        artwork: &mut bkpr_tui_framework::CellArtwork,
    ) {
        for row in rows {
            row.prefix
                .paint_fancy(&self.0, artwork, row.bounds, row.focus);
        }
    }

    pub(crate) fn prepare(&mut self, host: &ColorProbe, size: Size, sources: &[ColorSource]) {
        if !self.0.is_enabled() {
            return;
        }
        let evidence = (
            host.truecolor,
            host.foreground,
            host.background,
            size.cell_width,
            size.cell_height,
            [1, 2, 3, 4, 6].map(|index| host.palette.get(&index).copied()),
        );
        if self.2 != Some(evidence) {
            self.4 = None;
            self.5 = None;
            self.1 = crate::appearance::decoration_styles(host, size).map(|[pane, popup]| {
                let guide = |accent| DecorationStyle {
                    background: crate::appearance::guide_background(host, accent)
                        .unwrap_or(popup.background),
                    ..popup
                };
                let region = |region: Region| DecorationStyle {
                    background: region.background(host).unwrap_or(popup.background),
                    ..popup
                };
                let [neutral, cyan, parent] =
                    crate::appearance::chat_backgrounds(host).unwrap_or([pane.background; 3]);
                let chat_pane = |background| DecorationStyle {
                    kind: bkpr_tui_framework::decoration::DecorationKind::RecessedOpaqueOpening,
                    background,
                    surface: parent,
                    ..pane
                };
                let sidebar_edge = DecorationStyle {
                    transparent_left_gutter: true,
                    ..pane
                };
                let [focus, hovered] = crate::appearance::pane_emphasis_styles(host, size, pane);
                let muted_face = crate::appearance::blend(pane.foreground, pane.background, 8);
                let buttons =
                    crate::appearance::button_materials(host, size).with_disabled(muted_face);
                let fields = crate::appearance::field_materials(pane.background, size);
                self.4 = Some([buttons, fields]);
                let tile = bkpr_tui_framework::tile::Materials::from_palette(
                    pane.foreground,
                    neutral,
                    size.cell_width,
                    size.cell_height,
                );
                let [idle, hover, pressed] = *buttons.styles();
                let [field, field_hover, field_pressed] = *fields.styles();
                let recesses = crate::appearance::recessed_fields(size, pane);
                let [recessed, recessed_focus] = *recesses.styles();
                self.5 = Some(recesses);
                [
                    pane,
                    popup,
                    guide(None),
                    guide(Some(4)),
                    guide(Some(3)),
                    region(Region::Panel),
                    region(Region::Search),
                    region(Region::Error),
                    region(Region::Finder),
                    region(Region::Rename),
                    region(Region::Create),
                    sidebar_edge,
                    chat_pane(neutral),
                    chat_pane(cyan),
                    idle,
                    hover,
                    pressed,
                    field,
                    field_hover,
                    field_pressed,
                    buttons
                        .disabled_style()
                        .expect("disabled button face configured"),
                    recessed,
                    recessed_focus,
                    tile.style(),
                    focus,
                    hovered,
                ]
            });
            self.2 = Some(evidence);
        }
        if let Some(styles) = self.1 {
            let mut ordered = [styles[NATIVE_PANE]; PANE_STYLES];
            let mut count = 0;
            for index in PANE_MATERIAL_INDICES {
                ordered[count] = styles[index];
                count += 1;
            }
            for (index, style) in styles.iter().enumerate() {
                if PANE_MATERIAL_INDICES.contains(&index) {
                    continue;
                }
                ordered[count] = *style;
                count += 1;
            }
            self.0
                .prepare_with_decorations(host, size, sources, &ordered[..count]);
        } else {
            self.0.prepare_with_decorations(host, size, sources, &[]);
        }
    }

    pub(crate) fn render_context<'a>(
        &'a self,
        cells: &'a mut Frame,
        effects: &'a mut Frame,
        theme: &'a bkpr_tui_framework::Theme,
        backdrop: ColorSource,
        placement_base: u32,
    ) -> bkpr_tui_framework::tile::RenderContext<'a> {
        bkpr_tui_framework::tile::RenderContext::new(
            cells,
            effects,
            theme,
            &self.0,
            backdrop,
            self.4.map(|controls| controls[0]),
            placement_base,
        )
    }

    pub(crate) fn popup_context<'a>(
        &'a self,
        theme: &'a bkpr_tui_framework::Theme,
        size: Size,
        accent: Option<u8>,
    ) -> bkpr_tui_framework::popup::RenderContext<'a> {
        let index = match accent {
            Some(4) => 3,
            Some(3) => 4,
            _ => 2,
        };
        bkpr_tui_framework::popup::RenderContext::new(
            theme,
            &self.0,
            size,
            self.1.map(|styles| styles[index]),
        )
    }

    /// Ready sources that can affect the dedicated chat control graphics layer.
    pub(crate) fn chat_control_sources(&self) -> [Option<ImageKey>; 8] {
        let Some([actions, fields]) = self.4.as_ref() else {
            return [None; 8];
        };
        let ready = |style| self.0.decoration_key(style);
        let [idle, hover, pressed] = actions.styles().map(ready);
        let [field, field_hover, field_pressed] = fields.styles().map(ready);
        [
            self.1.as_ref().and_then(|styles| ready(styles[CHAT_CARD])),
            idle,
            hover,
            pressed,
            actions.disabled_style().and_then(ready),
            field,
            field_hover,
            field_pressed,
        ]
    }

    pub(crate) fn button_keys(&self) -> [Option<bkpr_protocol::ImageKey>; 3] {
        self.4.map_or([None; 3], |[buttons, _]| {
            buttons.styles().map(|style| self.0.decoration_key(style))
        })
    }

    pub(crate) fn button_painter(
        &self,
        enabled: bool,
    ) -> impl FnMut(&mut Frame, Rect, bkpr_tui_framework::button::State) -> bool + '_ {
        let mut place = self.form_control_painter();
        move |frame, rect, state| {
            enabled
                && state != bkpr_tui_framework::button::State::Disabled
                && place(frame, rect, state, FormControlFace::Action)
        }
    }

    pub(crate) fn form_control_painter(
        &self,
    ) -> impl FnMut(&mut Frame, Rect, bkpr_tui_framework::button::State, FormControlFace) -> bool + '_
    {
        let mut base = 1;
        let mut retained = [false; 2];
        move |frame, rect, state, face| {
            let id = base;
            base += 64;
            let index = match face {
                FormControlFace::Action => 0,
                FormControlFace::Neutral => 1,
                FormControlFace::Recessed { focused } => {
                    return self
                        .5
                        .as_ref()
                        .is_some_and(|fields| fields.place(&self.0, frame, rect, focused, id));
                }
            };
            self.4.is_some_and(|materials| {
                let material = &materials[index];
                if !material.place(&self.0, frame, rect, state, id) {
                    return false;
                }
                if !retained[index] {
                    self.0
                        .retain_decoration_sources(frame, material.styles(), usize::MAX);
                    if let Some(disabled) = material.disabled_style() {
                        self.0
                            .retain_decoration_sources(frame, &[disabled], usize::MAX);
                    }
                    retained[index] = true;
                }
                true
            })
        }
    }

    /// Cache the visible frames' geometry in paint order, independent of pane IDs.
    pub(crate) fn prepare_panes(&mut self, size: Size, rects: impl Iterator<Item = Rect> + Clone) {
        if self.0.is_enabled() {
            self.3.workspace.prepare(size, rects);
        }
    }

    /// Request the single main-like passive item/details material. Geometry
    /// changes do not invalidate finder/guide/perimeter raster caches.
    pub(crate) fn prepare_joined(
        &mut self,
        size: Size,
        popup: Option<(Rect, Rect)>,
        background: [u8; 3],
    ) {
        let request = popup.and_then(|(popup, item)| {
            let style = DecorationStyle {
                background,
                ..self.1?[1]
            };
            crate::appearance::joined_surface(size, popup, item, style)
        });
        self.0.prepare_joined(request);
    }

    pub(crate) fn joined_ready(&self) -> bool {
        self.0.joined_ready()
    }

    pub(crate) fn joined_opaque_spans(&self) -> &[bkpr_tui_framework::joined::OpaqueSpan] {
        self.0.joined_opaque_spans()
    }

    pub(crate) fn decorate_joined(
        &self,
        frame: &mut Frame,
        base: u32,
        exclusions: &[Rect],
    ) -> bool {
        self.0.decorate_joined(frame, base, exclusions)
    }

    #[allow(clippy::too_many_arguments)]
    fn place_pane_material(
        &self,
        frame: &mut Frame,
        rect: Rect,
        index: usize,
        placement_base: u32,
        style: DecorationStyle,
        exclusions: &[Rect],
        limits: PaneLimits,
    ) -> bool {
        if self.3.workspace.rects.get(index) != Some(&rect) {
            return false;
        }
        let Some(key) = self.0.decoration_key(style) else {
            return false;
        };
        if !frame.images.iter().any(|image| image.key() == key)
            && frame.images.len() >= limits.images
        {
            return false;
        }
        let saved_images = frame.images.len();
        let saved_placements = frame.placements.len();
        let placed =
            self.3
                .workspace
                .place(&self.0, frame, index, placement_base, style, exclusions);
        if !placed
            || frame.images.len() > limits.images
            || frame.placements.len() > limits.placements
            || frame.placements.len() == saved_placements
        {
            frame.images.truncate(saved_images);
            frame.placements.truncate(saved_placements);
            return false;
        }
        true
    }

    /// Paint the cached workspace pane's base frame and split clip.
    pub(crate) fn place_pane_base(
        &self,
        frame: &mut Frame,
        rect: Rect,
        index: usize,
        placement_base: u32,
        base: PaneBase<'_>,
    ) -> bool {
        let Some(styles) = self.1.as_ref() else {
            return false;
        };
        let style = if base.transparent_left_gutter {
            styles[SIDEBAR_EDGE_PANE]
        } else {
            styles[NATIVE_PANE]
        };
        self.place_pane_material(
            frame,
            rect,
            index,
            placement_base,
            style,
            base.exclusions,
            base.limits,
        )
    }

    /// Paint the focused or hovered mark overlay above the base pane frame.
    pub(crate) fn place_pane_overlay(
        &self,
        frame: &mut Frame,
        rect: Rect,
        index: usize,
        placement_base: u32,
        overlay: PaneOverlay<'_>,
    ) -> bool {
        use bkpr_tui_framework::window::PaneChrome;
        let Some(styles) = self.1.as_ref() else {
            return false;
        };
        let style = match overlay.chrome {
            PaneChrome::Normal => return true,
            PaneChrome::Focused => styles[FOCUS_PANE],
            PaneChrome::Hovered => styles[HOVER_PANE],
        };
        self.place_pane_material(
            frame,
            rect,
            index,
            placement_base,
            style,
            overlay.exclusions,
            overlay.limits,
        )
    }

    /// Retain inactive pane variants within the remaining image budget.
    pub(crate) fn retain_pane_materials(
        &self,
        frame: &mut Frame,
        image_limit: usize,
        prefer_edge: bool,
    ) {
        let Some(styles) = self.1.as_ref() else {
            return;
        };
        let (base, other) = if prefer_edge {
            (SIDEBAR_EDGE_PANE, NATIVE_PANE)
        } else {
            (NATIVE_PANE, SIDEBAR_EDGE_PANE)
        };
        let styles = [
            styles[base],
            styles[FOCUS_PANE],
            styles[HOVER_PANE],
            styles[other],
        ];
        self.0
            .retain_decoration_sources(frame, &styles, image_limit);
    }

    /// Paint a pane with the shared raised popup material, inset to the same
    /// contour as recessed panes so the bevel hugs the content. The pane rect,
    /// clip, terminal cells and hit geometry are unchanged; callers exclude the
    /// native content rectangle so only the frame/padding band is decorated.
    pub(crate) fn decorate_raised_pane(
        &self,
        frame: &mut Frame,
        rect: Rect,
        index: usize,
        base: u32,
        exclusions: &[Rect],
    ) -> bool {
        let Some(styles) = self.1.as_ref() else {
            return false;
        };
        let Some((cached, geometry)) = self
            .3
            .workspace
            .geometry(index, Some(styles[NATIVE_PANE].inset_px))
        else {
            return false;
        };
        cached == rect
            && self.0.decorate_window_with_geometry(
                frame,
                rect,
                styles[RAISED_PANE],
                base,
                exclusions,
                geometry,
            )
    }

    /// Paint the tiled sections in the native graphics frame, beneath any overlays.
    /// Returns the bitmask of section borders replaced by native materials.
    pub(crate) fn decorate_chat_panes(
        &mut self,
        frame: &mut Frame,
        origin: Rect,
        sections: &[(Rect, Rect, Option<u8>)],
        base: u32,
        exclusions: impl Iterator<Item = Rect>,
    ) -> u8 {
        let Some(styles) = self.1.as_ref().filter(|_| self.0.is_enabled()) else {
            return 0;
        };
        self.3.chat.prepare(
            frame.size,
            sections.iter().map(|&(rect, _, _)| Rect {
                x: origin.x + rect.x,
                y: origin.y + rect.y,
                ..rect
            }),
        );
        // These terminal backgrounds must remain visible beneath their text.
        let cutouts = &mut self.3.chat_cutouts;
        cutouts.clear();
        cutouts.extend(exclusions.map(|rect| Rect {
            x: origin.x + rect.x,
            y: origin.y + rect.y,
            ..rect
        }));
        let mut ready = 0;
        for (index, &(_, _, accent)) in sections.iter().enumerate() {
            let style = match accent {
                None => styles[CHAT_PANE],
                Some(6) => styles[CYAN_PANE],
                _ => continue,
            };
            if self.3.chat.place(
                &self.0,
                frame,
                index,
                base + index as u32 * 64,
                style,
                cutouts,
            ) {
                ready |= 1 << index;
            }
        }
        ready
    }

    /// Add static material without changing text/cursor/native geometry.
    /// Raised output needs a root-sized graphics-only frame for its outer halo.
    /// Callers provide semantic title/caption cutouts and reserve 64 IDs.
    /// A false result leaves their complete text-border fallback untouched.
    pub(crate) fn decorate_window_in_clipped(
        &self,
        frame: &mut Frame,
        rect: Rect,
        raised: bool,
        base: u32,
        exclusions: &[Rect],
    ) -> bool {
        self.1.is_some_and(|styles| {
            self.0.decorate_window_clipped(
                frame,
                rect,
                styles[usize::from(raised)],
                base,
                exclusions,
            )
        })
    }

    /// Place a pane contour without moving its native content rectangle.
    /// Pixel bounds translate cached curves; the clip owns shared separators.
    #[cfg(test)]
    pub(crate) fn decorate_window_with_geometry(
        &self,
        frame: &mut Frame,
        rect: Rect,
        raised: bool,
        base: u32,
        exclusions: &[Rect],
        geometry: DecorationGeometry,
    ) -> bool {
        self.1.is_some_and(|styles| {
            self.0.decorate_window_with_geometry(
                frame,
                rect,
                styles[usize::from(raised)],
                base,
                exclusions,
                geometry,
            )
        })
    }

    /// Place an independently shaded rounded card with a half-cell-width margin
    /// on both physical axes. The caller projects only `text_body` as opaque
    /// cells; the retained atlas fills the rest without a square cell underlay.
    /// Both rectangles use the destination frame's screen coordinates.
    pub(crate) fn decorate_region(
        &self,
        frame: &mut Frame,
        card: Rect,
        text_body: Rect,
        base: u32,
        region: Region,
    ) -> bool {
        let index = 5 + region as usize;
        if !self.0.is_enabled()
            || text_body.width == 0
            || text_body.height == 0
            || text_body.x < card.x
            || text_body.y < card.y
            || u32::from(text_body.x) + u32::from(text_body.width)
                > u32::from(card.x) + u32::from(card.width)
            || u32::from(text_body.y) + u32::from(text_body.height)
                > u32::from(card.y) + u32::from(card.height)
        {
            return false;
        }
        let Some(styles) = self.1 else {
            return false;
        };
        let cw = i64::from(frame.size.cell_width);
        let ch = i64::from(frame.size.cell_height);
        let margin = (cw + 1) / 2;
        let geometry = DecorationGeometry {
            bounds_px: [
                i64::from(card.x) * cw + margin,
                i64::from(card.y) * ch + margin,
                (i64::from(card.x) + i64::from(card.width)) * cw - margin,
                (i64::from(card.y) + i64::from(card.height)) * ch - margin,
            ],
            clip_px: [
                0,
                0,
                u32::from(frame.size.cols) * frame.size.cell_width,
                u32::from(frame.size.rows) * frame.size.cell_height,
            ],
        };
        self.0.decorate_window_with_geometry(
            frame,
            card,
            styles[index],
            base,
            &[text_body],
            geometry,
        )
    }

    /// Blank existing decorative marker cells after a retained tree repaint.
    pub(crate) fn suppress_marker_cells(
        frame: &mut Frame,
        artwork: Artwork,
        position: [u16; 2],
    ) -> bool {
        let [col, row] = position;
        let marker = match artwork {
            Artwork::Bee | Artwork::Hive => ["●", " "],
            Artwork::BeeHidden => ["◌", " "],
        };
        let range = usize::from(col)..usize::from(col) + marker.len();
        if range.end > usize::from(frame.size.cols)
            || row >= frame.size.rows
            || (artwork == Artwork::Hive && col == 0)
        {
            return false;
        }
        let Some(cells) = frame
            .rows
            .get_mut(usize::from(row))
            .and_then(|r| r.cells.get_mut(range))
        else {
            return false;
        };
        if cells.iter().any(|cell| cell.width != 1) {
            return false;
        }
        if !cells
            .iter()
            .zip(marker)
            .all(|(cell, marker)| cell.text == marker)
            && !cells.iter().all(|cell| cell.text == " ")
        {
            return false;
        }
        for cell in cells {
            cell.text.clear();
            cell.text.push(' ');
        }
        true
    }

    /// Replace only an existing decorative marker, never a label or pane
    /// activity glyph. Unready/unsupported restores its text fallback.
    /// The root-sized resource-only `artwork_frame` must be composed after
    /// passive sidebar contours and before true modal content. The hive extends
    /// half a cell into the border gutter; marker-cell cutouts would crop it.
    pub(crate) fn decorate(
        &self,
        frame: &mut Frame,
        artwork_frame: &mut Frame,
        artwork: Artwork,
        position: [u16; 2],
        source: Option<ColorSource>,
        placement_id: u32,
    ) -> bool {
        let [col, row] = position;
        let marker = match artwork {
            Artwork::Bee | Artwork::Hive => ["●", " "],
            Artwork::BeeHidden => ["◌", " "],
        };
        let range = usize::from(col)..usize::from(col) + marker.len();
        if artwork_frame.size != frame.size
            || range.end > usize::from(frame.size.cols)
            || row >= frame.size.rows
            || (artwork == Artwork::Hive && col == 0)
        {
            return false;
        }
        let Some(cells) = frame
            .rows
            .get(usize::from(row))
            .and_then(|r| r.cells.get(range.clone()))
        else {
            return false;
        };
        if cells.iter().any(|cell| cell.width != 1) {
            return false;
        }
        if !cells
            .iter()
            .zip(marker)
            .all(|(cell, marker)| cell.text == marker)
            && !cells.iter().all(|cell| cell.text == " ")
        {
            return false;
        }
        // Retained UI cells may still contain blanks from the previous icon.
        // Restore the product's marker before a resize/color/capability fallback.
        for (cell, marker) in frame.rows[usize::from(row)].cells[range.clone()]
            .iter_mut()
            .zip(marker)
        {
            cell.text.clear();
            cell.text.push_str(marker);
        }
        let Some(source) = source else { return false };
        let (id, x, offset_x) = match artwork {
            Artwork::Bee | Artwork::BeeHidden => (1, i32::from(col), 0),
            // MAIN positions the hive half a cell left into its tree gutter.
            Artwork::Hive => (2, i32::from(col) - 1, frame.size.cell_width / 2),
        };
        if !self.0.place(
            artwork_frame,
            id,
            [x, i32::from(row)],
            [offset_x, 0],
            source,
            placement_id,
        ) {
            return false;
        }
        Self::suppress_marker_cells(frame, artwork, position);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits() -> PaneLimits {
        PaneLimits {
            images: usize::MAX,
            placements: usize::MAX,
        }
    }

    fn pane_base(transparent_left_gutter: bool, exclusions: &[Rect]) -> PaneBase<'_> {
        PaneBase {
            transparent_left_gutter,
            exclusions,
            limits: limits(),
        }
    }

    fn pane_overlay(
        chrome: bkpr_tui_framework::window::PaneChrome,
        exclusions: &[Rect],
    ) -> PaneOverlay<'_> {
        PaneOverlay {
            chrome,
            exclusions,
            limits: limits(),
        }
    }

    #[test]
    fn raised_pane_reuses_shared_material_without_moving_cells_or_content() {
        let mut host = ColorProbe::default();
        let query = host.graphics.begin();
        let query = std::str::from_utf8(&query).unwrap();
        let id = query.split("i=").nth(1).unwrap().split(',').next().unwrap();
        host.feed(format!("graphics;Gi={id};OK").as_bytes());
        host.foreground = Some([205, 214, 244]);
        host.background = Some([30, 30, 46]);
        host.truecolor = true;
        let size = Size {
            cols: 48,
            rows: 14,
            cell_width: 10,
            cell_height: 20,
        };
        let rect = Rect {
            x: 5,
            y: 2,
            width: 32,
            height: 9,
        };
        let body = Rect {
            x: 7,
            y: 3,
            width: 28,
            height: 7,
        };
        let mut chrome = ChromeGraphics::new(None).unwrap();
        chrome.prepare(&host, size, &[]);
        chrome.prepare_panes(size, std::iter::once(rect));
        let mut poll = libc::pollfd {
            fd: chrome.wake_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(unsafe { libc::poll(&mut poll, 1, 5000) }, 1);
        assert!(chrome.drain().unwrap());

        let mut raised = bkpr_tui_framework::blank(size);
        bkpr_tui_framework::text(&mut raised, 9, 5, "native terminal content", false);
        let original = raised.clone();
        assert!(chrome.decorate_raised_pane(&mut raised, rect, 0, 64, &[body]));
        assert_eq!(raised.rows, original.rows);
        assert_eq!(raised.cursor, original.cursor);
        assert_eq!(raised.images.len(), 1);

        let pixel_bounds = |rect: Rect| {
            [
                i64::from(rect.x) * 10,
                i64::from(rect.y) * 20,
                i64::from(rect.x + rect.width) * 10,
                i64::from(rect.y + rect.height) * 20,
            ]
        };
        let bounds = |placement: &bkpr_protocol::Placement| {
            let left = i64::from(placement.col) * 10 + i64::from(placement.offset_x);
            let top = i64::from(placement.row) * 20 + i64::from(placement.offset_y);
            [
                left,
                top,
                left + i64::from(placement.width),
                top + i64::from(placement.height),
            ]
        };
        let pane = pixel_bounds(rect);
        let body_px = pixel_bounds(body);
        for placement in &raised.placements {
            let [left, top, right, bottom] = bounds(placement);
            assert!(
                left >= pane[0] && top >= pane[1] && right <= pane[2] && bottom <= pane[3],
                "raised halo must stay clipped to the pane rect: {placement:?}"
            );
            assert!(
                right <= body_px[0]
                    || left >= body_px[2]
                    || bottom <= body_px[1]
                    || top >= body_px[3],
                "raised material covers native content: {placement:?}"
            );
        }
        assert!(
            raised.placements.iter().any(|placement| {
                let [left, top, right, bottom] = bounds(placement);
                left < body_px[0] || top < body_px[1] || right > body_px[2] || bottom > body_px[3]
            }),
            "raised material should occupy the frame/padding band"
        );
        let geometry = chrome.3.workspace.placements[0];
        let reference_geometry = DecorationGeometry {
            bounds_px: [60, 50, 360, 210],
            clip_px: geometry.clip_px,
        };
        let mut reference = bkpr_tui_framework::blank(size);
        bkpr_tui_framework::text(&mut reference, 9, 5, "native terminal content", false);
        assert!(chrome.decorate_window_with_geometry(
            &mut reference,
            rect,
            true,
            64,
            &[body],
            reference_geometry,
        ));
        assert_eq!(raised.placements, reference.placements);

        let mut recessed = bkpr_tui_framework::blank(size);
        assert!(chrome.place_pane_base(&mut recessed, rect, 0, 64, pane_base(false, &[body])));
        assert!(!std::sync::Arc::ptr_eq(
            &raised.images[0],
            &recessed.images[0]
        ));

        chrome.set_enabled(false);
        chrome.prepare(&host, size, &[]);
        let mut plain = bkpr_tui_framework::blank(size);
        let plain_original = plain.clone();
        assert!(!chrome.decorate_raised_pane(&mut plain, rect, 0, 64, &[body]));
        assert_eq!(plain, plain_original);
    }

    #[test]
    fn pane_emphasis_materials_follow_semantic_state_and_preserve_frame_fields() {
        use bkpr_tui_framework::decoration::DecorationKind;
        use bkpr_tui_framework::window::PaneChrome;
        let mut host = ColorProbe::default();
        let query = host.graphics.begin();
        let query = std::str::from_utf8(&query).unwrap();
        let id = query.split("i=").nth(1).unwrap().split(',').next().unwrap();
        host.feed(format!("graphics;Gi={id};OK").as_bytes());
        host.foreground = Some([205, 214, 244]);
        host.background = Some([30, 30, 46]);
        host.truecolor = true;
        host.palette.insert(4, [137, 180, 250]);
        host.palette.insert(6, [148, 226, 213]);
        let size = Size {
            cols: 48,
            rows: 14,
            cell_width: 10,
            cell_height: 20,
        };
        let rect = Rect {
            x: 5,
            y: 2,
            width: 32,
            height: 9,
        };
        let mut theme = bkpr_tui_framework::Theme::default();
        crate::appearance::update_theme(&mut theme, &host);
        let mut chrome = ChromeGraphics::new(None).unwrap();
        chrome.prepare(&host, size, &[]);
        chrome.prepare_panes(size, std::iter::once(rect));
        let mut poll = libc::pollfd {
            fd: chrome.wake_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(unsafe { libc::poll(&mut poll, 1, 5000) }, 1);
        assert!(chrome.drain().unwrap());
        let styles = chrome.1.as_ref().unwrap();
        let normal = styles[NATIVE_PANE];
        let focused = styles[FOCUS_PANE];
        let hovered = styles[HOVER_PANE];
        assert_eq!(focused.kind, DecorationKind::RecessedRim);
        assert_eq!(
            focused.mark,
            Some(crate::appearance::focus_ring_ink(
                &host,
                normal.surface,
                Some(normal.background),
                theme.style(bkpr_tui_framework::Role::Border).foreground
            ))
        );
        assert_eq!(hovered.kind, DecorationKind::CornerBrackets);
        assert_eq!(
            hovered.mark,
            Some(
                theme
                    .style(bkpr_tui_framework::Role::HoverBorder)
                    .foreground
            )
        );
        assert_ne!(focused.mark, hovered.mark);
        let mark_frame = Some([20, 20]);
        for style in [focused, hovered] {
            assert!(!style.transparent_left_gutter);
            assert_eq!(style.mark_frame_px, mark_frame);
            assert_eq!(style.background, normal.background);
            assert_eq!(style.surface, normal.surface);
            assert_eq!(style.foreground, normal.foreground);
            assert_eq!(style.inset_px, normal.inset_px);
            assert_eq!(style.outset_px, normal.outset_px);
            assert_eq!(style.radius_px, normal.radius_px);
            assert_eq!(style.sigma_milli, normal.sigma_milli);
            assert_eq!(style.offset_milli, normal.offset_milli);
            assert_eq!(style.shadow_opacity_milli, normal.shadow_opacity_milli);
            assert_eq!(style.lip_width_milli, normal.lip_width_milli);
            assert_eq!(style.lip_highlight_milli, normal.lip_highlight_milli);
            assert_eq!(style.lip_shade_milli, normal.lip_shade_milli);
        }
        let decorate = |state, edge| {
            let mut frame = bkpr_tui_framework::blank(size);
            bkpr_tui_framework::text(&mut frame, 9, 5, "native terminal content", false);
            let rows = frame.rows.clone();
            let cursor = frame.cursor.clone();
            assert!(chrome.place_pane_base(&mut frame, rect, 0, 64, pane_base(edge, &[])));
            if state != PaneChrome::Normal {
                assert!(chrome.place_pane_overlay(
                    &mut frame,
                    rect,
                    0,
                    128,
                    pane_overlay(state, &[])
                ));
            }
            chrome.retain_pane_materials(&mut frame, usize::MAX, edge);
            assert_eq!(frame.rows, rows);
            assert_eq!(frame.cursor, cursor);
            frame
        };
        let normal_frame = decorate(PaneChrome::Normal, false);
        let focus_frame = decorate(PaneChrome::Focused, false);
        let hover_frame = decorate(PaneChrome::Hovered, false);
        let focus_edge_frame = decorate(PaneChrome::Focused, true);
        let hover_edge_frame = decorate(PaneChrome::Hovered, true);
        let image = |frame: &Frame, style| {
            let key = chrome.0.decoration_key(style).unwrap();
            frame
                .images
                .iter()
                .find(|image| image.key() == key)
                .cloned()
                .unwrap()
        };
        for frame in [&focus_frame, &hover_frame] {
            let focus = std::ptr::eq(frame, &focus_frame);
            let style = if focus { focused } else { hovered };
            let image = image(frame, style);
            let [r, g, b] = style.mark.unwrap();
            assert!(
                image
                    .pixels
                    .chunks_exact(4)
                    .any(|pixel| pixel == [r, g, b, 255]),
                "prepared pane overlay must contain its opaque theme mark"
            );
            assert_eq!(
                frame
                    .placements
                    .iter()
                    .filter(|placement| placement.image_id == image.id)
                    .count(),
                if focus { 8 } else { 4 }
            );
        }
        for style in [styles[SIDEBAR_EDGE_PANE], focused, hovered] {
            let key = chrome.0.decoration_key(style).unwrap();
            assert!(
                normal_frame.images.iter().any(|image| image.key() == key),
                "inactive pane variants must stay resident for hover transitions"
            );
        }
        let normal_image = image(&normal_frame, normal);
        let focus_image = image(&focus_frame, focused);
        let hover_image = image(&hover_frame, hovered);
        assert_ne!(normal_image.key(), focus_image.key());
        assert_ne!(focus_image.key(), hover_image.key());
        assert!(
            normal_frame
                .placements
                .iter()
                .all(|placement| placement.image_id != focus_image.id
                    && placement.image_id != hover_image.id)
        );
        for (frame, base) in [
            (&focus_edge_frame, styles[SIDEBAR_EDGE_PANE]),
            (&hover_edge_frame, styles[SIDEBAR_EDGE_PANE]),
        ] {
            let base = image(frame, base);
            assert!(
                frame
                    .placements
                    .iter()
                    .any(|placement| placement.image_id == base.id)
            );
        }
    }

    #[test]
    fn pane_decoration_falls_back_before_exceeding_its_image_limit() {
        let mut host = ColorProbe::default();
        let query = host.graphics.begin();
        let query = std::str::from_utf8(&query).unwrap();
        let id = query.split("i=").nth(1).unwrap().split(',').next().unwrap();
        host.feed(format!("graphics;Gi={id};OK").as_bytes());
        host.foreground = Some([205, 214, 244]);
        host.background = Some([30, 30, 46]);
        host.truecolor = true;
        host.palette.insert(4, [137, 180, 250]);
        host.palette.insert(6, [148, 226, 213]);
        let size = Size {
            cols: 48,
            rows: 14,
            cell_width: 10,
            cell_height: 20,
        };
        let rect = Rect {
            x: 5,
            y: 2,
            width: 32,
            height: 9,
        };
        let mut chrome = ChromeGraphics::new(None).unwrap();
        chrome.prepare(&host, size, &[]);
        chrome.prepare_panes(size, std::iter::once(rect));
        let mut poll = libc::pollfd {
            fd: chrome.wake_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(unsafe { libc::poll(&mut poll, 1, 5000) }, 1);
        assert!(chrome.drain().unwrap());
        let decorate = |chrome: &ChromeGraphics, state, limits| {
            let mut frame = bkpr_tui_framework::blank(size);
            let base = chrome.place_pane_base(
                &mut frame,
                rect,
                0,
                64,
                PaneBase {
                    transparent_left_gutter: false,
                    exclusions: &[],
                    limits,
                },
            );
            let overlay = base
                && match state {
                    bkpr_tui_framework::window::PaneChrome::Normal => true,
                    state => chrome.place_pane_overlay(
                        &mut frame,
                        rect,
                        0,
                        128,
                        PaneOverlay {
                            chrome: state,
                            exclusions: &[],
                            limits,
                        },
                    ),
                };
            if base {
                chrome.retain_pane_materials(&mut frame, limits.images, false);
            }
            (base && overlay, frame)
        };
        let empty_limits = PaneLimits {
            images: 0,
            placements: 0,
        };
        let (placed, empty) = decorate(
            &chrome,
            bkpr_tui_framework::window::PaneChrome::Focused,
            empty_limits,
        );
        assert!(!placed);
        assert!(empty.images.is_empty());
        assert!(empty.placements.is_empty());
        let one_image = PaneLimits {
            images: 1,
            placements: 4096,
        };
        let (placed, normal) = decorate(
            &chrome,
            bkpr_tui_framework::window::PaneChrome::Normal,
            one_image,
        );
        assert!(placed);
        assert_eq!(normal.images.len(), 1);
        let focused_limits = PaneLimits {
            images: 2,
            placements: 16,
        };
        let (placed, focused) = decorate(
            &chrome,
            bkpr_tui_framework::window::PaneChrome::Focused,
            focused_limits,
        );
        assert!(placed);
        assert_eq!(focused.images.len(), 2);
        assert_eq!(focused.placements.len(), 16);
        let mut partial = bkpr_tui_framework::blank(size);
        assert!(chrome.place_pane_base(
            &mut partial,
            rect,
            0,
            64,
            PaneBase {
                transparent_left_gutter: false,
                exclusions: &[],
                limits: PaneLimits {
                    images: 2,
                    placements: 12,
                },
            }
        ));
        let snapshot = partial.clone();
        assert!(!chrome.place_pane_overlay(
            &mut partial,
            rect,
            0,
            128,
            PaneOverlay {
                chrome: bkpr_tui_framework::window::PaneChrome::Focused,
                exclusions: &[],
                limits: PaneLimits {
                    images: 2,
                    placements: 12,
                },
            }
        ));
        assert_eq!(partial, snapshot);
    }

    #[test]
    fn pane_overlay_excludes_actual_content_cells() {
        let mut host = ColorProbe::default();
        let query = host.graphics.begin();
        let query = std::str::from_utf8(&query).unwrap();
        let id = query.split("i=").nth(1).unwrap().split(',').next().unwrap();
        host.feed(format!("graphics;Gi={id};OK").as_bytes());
        host.foreground = Some([205, 214, 244]);
        host.background = Some([30, 30, 46]);
        host.truecolor = true;
        host.palette.insert(4, [137, 180, 250]);
        host.palette.insert(6, [148, 226, 213]);
        let size = Size {
            cols: 20,
            rows: 10,
            cell_width: 16,
            cell_height: 8,
        };
        let rect = Rect {
            x: 1,
            y: 1,
            width: 4,
            height: 6,
        };
        let mut chrome = ChromeGraphics::new(None).unwrap();
        chrome.prepare(&host, size, &[]);
        chrome.prepare_panes(size, std::iter::once(rect));
        let mut poll = libc::pollfd {
            fd: chrome.wake_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(unsafe { libc::poll(&mut poll, 1, 5000) }, 1);
        assert!(chrome.drain().unwrap());
        let mut frame = bkpr_tui_framework::blank(size);
        assert!(chrome.place_pane_base(&mut frame, rect, 0, 64, pane_base(false, &[])));
        let content = Rect {
            x: rect.x + 1,
            y: rect.y + 1,
            width: rect.width - 2,
            height: rect.height - 2,
        };
        let base_placements = frame.placements.len();
        assert!(chrome.place_pane_overlay(
            &mut frame,
            rect,
            0,
            128,
            PaneOverlay {
                chrome: bkpr_tui_framework::window::PaneChrome::Focused,
                exclusions: std::slice::from_ref(&content),
                limits: limits(),
            }
        ));
        let overlay = &frame.placements[base_placements..];
        assert!(!overlay.is_empty());
        let left = i64::from(content.x) * i64::from(size.cell_width);
        let top = i64::from(content.y) * i64::from(size.cell_height);
        let right = left + i64::from(content.width) * i64::from(size.cell_width);
        let bottom = top + i64::from(content.height) * i64::from(size.cell_height);
        for placement in overlay {
            let x = i64::from(placement.col) * i64::from(size.cell_width)
                + i64::from(placement.offset_x);
            let y = i64::from(placement.row) * i64::from(size.cell_height)
                + i64::from(placement.offset_y);
            let placement_right = x + i64::from(placement.width);
            let placement_bottom = y + i64::from(placement.height);
            assert!(
                placement_right <= left || x >= right || placement_bottom <= top || y >= bottom,
                "overlay marks entered native content: {placement:?}"
            );
        }
    }

    #[test]
    fn pane_materials_are_admitted_as_a_group_at_large_cells() {
        let mut host = ColorProbe::default();
        let query = host.graphics.begin();
        let query = std::str::from_utf8(&query).unwrap();
        let id = query.split("i=").nth(1).unwrap().split(',').next().unwrap();
        host.feed(format!("graphics;Gi={id};OK").as_bytes());
        host.foreground = Some([205, 214, 244]);
        host.background = Some([30, 30, 46]);
        host.truecolor = true;
        host.palette.insert(4, [137, 180, 250]);
        host.palette.insert(6, [148, 226, 213]);
        let size = Size {
            cols: 90,
            rows: 20,
            cell_width: 36,
            cell_height: 72,
        };
        let mut chrome = ChromeGraphics::new(None).unwrap();
        chrome.prepare(&host, size, &[]);
        let mut poll = libc::pollfd {
            fd: chrome.wake_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(unsafe { libc::poll(&mut poll, 1, 10000) }, 1);
        assert!(chrome.drain().unwrap());
        let styles = chrome.1.unwrap();
        for index in [NATIVE_PANE, SIDEBAR_EDGE_PANE, FOCUS_PANE, HOVER_PANE] {
            assert!(
                chrome.0.decoration_key(styles[index]).is_some(),
                "pane material {index} was displaced by lower-priority materials"
            );
        }
    }

    #[test]
    fn usage_popup_renders_the_prepared_shared_guide_chrome() {
        use bkpr_tui_framework::{Role, Theme, metric_card, popup};
        let mut host = ColorProbe::default();
        let query = host.graphics.begin();
        let query = std::str::from_utf8(&query).unwrap();
        let id = query.split("i=").nth(1).unwrap().split(',').next().unwrap();
        host.feed(format!("graphics;Gi={id};OK").as_bytes());
        host.foreground = Some([205, 214, 244]);
        host.background = Some([30, 30, 46]);
        host.truecolor = true;
        let size = Size {
            cols: 32,
            rows: 5,
            cell_width: 10,
            cell_height: 22,
        };
        let mut chrome = ChromeGraphics::new(None).unwrap();
        chrome.prepare(&host, size, &[]);
        let mut poll = libc::pollfd {
            fd: chrome.wake_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(unsafe { libc::poll(&mut poll, 1, 5000) }, 1);
        assert!(chrome.drain().unwrap());
        let mut theme = Theme::default();
        crate::appearance::update_guide_theme(&mut theme, &host, None);
        let mut card = popup::Popup::new(size);
        let layout = metric_card::Layout::new(
            popup::Layout::new(Rect {
                x: 0,
                y: 0,
                width: 32,
                height: 5,
            })
            .unwrap(),
            1,
            metric_card::Viewport::default(),
        );
        card.metrics(
            &chrome.popup_context(&theme, size, None),
            layout,
            1,
            [metric_card::Row::Text {
                deemphasized: false,
                icon: None,
                label: "5h",
                value: "34% used",
                badge: None,
                role: Role::Success,
            }],
        );
        assert!(!card.effects().placements.is_empty());
        let text: String = card
            .frame()
            .rows
            .iter()
            .flat_map(|row| &row.cells)
            .map(|cell| cell.text.as_str())
            .collect();
        assert!(text.contains("34% used"));
    }
    #[test]
    fn hive_retains_full_gutter_extent_in_a_resource_only_layer() {
        for cell_width in [9, 10] {
            let mut host = ColorProbe::default();
            let query = host.graphics.begin();
            let query = std::str::from_utf8(&query).unwrap();
            let id = query.split("i=").nth(1).unwrap().split(',').next().unwrap();
            host.feed(format!("graphics;Gi={id};OK").as_bytes());
            host.feed(b"10;rgb:ffff/ffff/ffff");
            host.feed(b"11;rgb:2222/2222/2222");
            host.truecolor = true;
            let size = Size {
                cols: 20,
                rows: 4,
                cell_width,
                cell_height: 20,
            };
            let mut chrome = ChromeGraphics::new(None).unwrap();
            chrome.prepare(&host, size, &[]);
            let mut poll = libc::pollfd {
                fd: chrome.wake_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            assert_eq!(unsafe { libc::poll(&mut poll, 1, 5000) }, 1);
            assert!(chrome.drain().unwrap());
            let mut frame = bkpr_tui_framework::blank(size);
            bkpr_tui_framework::text(&mut frame, 0, 1, "│● Workspace !", false);
            bkpr_tui_framework::text(&mut frame, 0, 2, "│● Selected !", true);
            frame.cursor.x = 1;
            frame.cursor.y = 2;
            let original = frame.clone();
            let mut effects = bkpr_tui_framework::graphics_frame(size);
            for row in [1, 2] {
                assert!(chrome.decorate(
                    &mut frame,
                    &mut effects,
                    Artwork::Hive,
                    [1, row],
                    Some(ColorSource::Default),
                    u32::from(row),
                ));
            }
            assert!(effects.rows.is_empty());
            assert!(!effects.cursor.visible);
            assert_eq!(effects.images.len(), 1);
            assert_eq!(effects.placements.len(), 2);
            assert!(frame.images.is_empty());
            assert!(frame.placements.is_empty());
            assert_eq!(frame.cursor, original.cursor);
            let mut expected = original;
            for row in [1, 2] {
                expected.rows[row].cells[1].text = " ".into();
            }
            assert_eq!(frame, expected);
            for placement in &effects.placements {
                assert_eq!(placement.col, 0);
                assert_eq!(placement.offset_x, cell_width / 2);
                assert_eq!(placement.width, 2 * cell_width);
                assert_eq!(placement.height, size.cell_height);
                assert_eq!(placement.source_x, 0);
                assert_eq!(placement.source_y, 0);
                assert_eq!(placement.source_width, placement.width);
                assert_eq!(placement.source_height, placement.height);
                assert_eq!(placement.layer, bkpr_protocol::ImageLayer::AboveText);
                assert_eq!(placement.z, 0);
                assert!(placement.offset_x + placement.width < 3 * cell_width);
            }
            // The SVG has real ink to the left of the logical marker cells:
            // clipping the border column would remove it, not just transparency.
            let image = &effects.images[0];
            assert_eq!(image.format, bkpr_protocol::PixelFormat::Rgba);
            let gutter_width = cell_width - cell_width / 2;
            assert!(
                image
                    .pixels
                    .chunks_exact(4)
                    .enumerate()
                    .any(|(index, pixel)| {
                        (index % image.width as usize) < gutter_width as usize && pixel[3] != 0
                    })
            );
        }
    }

    #[test]
    fn artwork_rejects_out_of_bounds_mismatched_and_semantic_markers() {
        let chrome = ChromeGraphics::new(None).unwrap();
        let size = Size {
            cols: 8,
            rows: 2,
            cell_width: 10,
            cell_height: 20,
        };
        let mut frame = bkpr_tui_framework::blank(size);
        bkpr_tui_framework::text(&mut frame, 1, 0, "! Status", false);
        let original = frame.clone();
        let mut effects = bkpr_tui_framework::graphics_frame(size);
        for (col, row) in [(1, 0), (0, 0), (7, 0), (1, 2)] {
            assert!(!chrome.decorate(
                &mut frame,
                &mut effects,
                Artwork::Hive,
                [col, row],
                Some(ColorSource::Default),
                1,
            ));
        }
        assert_eq!(frame, original);
        assert!(effects.images.is_empty());
        assert!(effects.placements.is_empty());
        bkpr_tui_framework::text(&mut frame, 1, 0, "● ", false);
        effects.size.cell_width += 1;
        let original = frame.clone();
        assert!(!chrome.decorate(
            &mut frame,
            &mut effects,
            Artwork::Hive,
            [1, 0],
            Some(ColorSource::Default),
            1,
        ));
        assert_eq!(frame, original);
        assert!(effects.images.is_empty());
        assert!(effects.placements.is_empty());
    }

    #[test]
    fn preference_toggle_restores_markers_and_disables_every_material_path() {
        let mut host = ColorProbe::default();
        let query = host.graphics.begin();
        let query = std::str::from_utf8(&query).unwrap();
        let id = query.split("i=").nth(1).unwrap().split(',').next().unwrap();
        host.feed(format!("graphics;Gi={id};OK").as_bytes());
        host.feed(b"10;rgb:ffff/ffff/ffff");
        host.feed(b"11;rgb:2222/2222/2222");
        host.feed(b"4;6;rgb:0000/ffff/ffff");
        host.truecolor = true;
        let size = Size {
            cols: 80,
            rows: 24,
            cell_width: 10,
            cell_height: 20,
        };
        let rect = Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        };
        let geometry = DecorationGeometry {
            bounds_px: [0, 0, 800, 480],
            clip_px: [0, 0, 800, 480],
        };
        let guide = Rect {
            x: 10,
            y: 4,
            width: 40,
            height: 12,
        };
        let mut chrome = ChromeGraphics::new(None).unwrap();
        let prepared = |chrome: &mut ChromeGraphics| {
            let mut poll = libc::pollfd {
                fd: chrome.wake_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            assert_eq!(unsafe { libc::poll(&mut poll, 1, 5000) }, 1);
            assert!(chrome.drain().unwrap());
        };
        chrome.prepare(&host, size, &[]);
        chrome.prepare_panes(size, std::iter::once(rect));
        prepared(&mut chrome);
        let mut markers = Vec::new();
        for artwork in [Artwork::Hive, Artwork::Bee, Artwork::BeeHidden] {
            let mut frame = bkpr_tui_framework::blank(size);
            let mut effects = bkpr_tui_framework::graphics_frame(size);
            let marker = if artwork == Artwork::BeeHidden {
                "◌"
            } else {
                "●"
            };
            bkpr_tui_framework::text(&mut frame, 1, 1, &format!("{marker} label"), false);
            let original = frame.clone();
            assert!(chrome.decorate(
                &mut frame,
                &mut effects,
                artwork,
                [1, 1],
                Some(ColorSource::Default),
                1,
            ));
            let image = std::sync::Arc::clone(&effects.images[0]);
            markers.push((artwork, frame, effects, original, image));
        }
        let mut rich = bkpr_tui_framework::blank(size);
        assert!(chrome.place_pane_base(&mut rich, rect, 0, 64, pane_base(false, &[])));
        for raised in [false, true] {
            assert!(chrome.decorate_window_in_clipped(&mut rich, rect, raised, 128, &[]));
            assert!(chrome.decorate_window_with_geometry(
                &mut rich,
                rect,
                raised,
                192,
                &[],
                geometry,
            ));
        }
        let mut guide_popup = bkpr_tui_framework::popup::Popup::new(size);
        let mut guide_theme = bkpr_tui_framework::Theme::default();
        let guide_layout = bkpr_tui_framework::popup::Layout::new(guide).unwrap();
        for accent in [None, Some(4), Some(3)] {
            crate::appearance::update_guide_theme(&mut guide_theme, &host, accent);
            guide_popup.text(
                &chrome.popup_context(&guide_theme, size, accent),
                guide_layout,
                1,
                &["Retained content".into()],
                &[],
            );
            assert!(!guide_popup.effects().placements.is_empty());
        }
        let origin = Rect {
            height: 20,
            ..guide
        };
        let split = [
            Rect {
                x: 0,
                y: 0,
                width: 21,
                height: 20,
            },
            Rect {
                x: 20,
                y: 0,
                width: 20,
                height: 12,
            },
            Rect {
                x: 20,
                y: 11,
                width: 20,
                height: 9,
            },
        ];
        let absolute = split.map(|rect| Rect {
            x: rect.x + origin.x,
            y: rect.y + origin.y,
            ..rect
        });
        let mut sections = split.map(|rect| (rect, crate::controller::content(rect), None));
        let mut chat = bkpr_tui_framework::graphics_frame(size);
        assert_eq!(
            chrome.decorate_chat_panes(&mut chat, origin, &sections, 1, std::iter::empty()),
            0b111
        );
        let mut native = bkpr_tui_framework::graphics_frame(size);
        chrome.prepare_panes(size, absolute.into_iter());
        for (index, rect) in absolute.into_iter().enumerate() {
            assert!(chrome.place_pane_base(
                &mut native,
                rect,
                index,
                1 + index as u32 * 64,
                pane_base(false, &[])
            ));
        }
        assert_eq!(chat.images.len(), 1);
        assert_ne!(chat.images[0].pixels, native.images[0].pixels);
        assert_eq!(chat.placements.len(), native.placements.len());
        sections[2].2 = Some(6);
        let mut tinted = bkpr_tui_framework::graphics_frame(size);
        assert_eq!(
            chrome.decorate_chat_panes(&mut tinted, origin, &sections, 1, std::iter::empty()),
            0b111
        );
        assert_eq!(tinted.images.len(), 2);
        assert_eq!(tinted.placements.len(), native.placements.len());
        for (mut tinted, native) in tinted.placements.into_iter().zip(native.placements) {
            assert_ne!(tinted.image_id, native.image_id);
            tinted.image_id = native.image_id;
            tinted.generation = native.generation;
            assert_eq!(tinted.layer, bkpr_protocol::ImageLayer::BelowText);
            tinted.layer = native.layer;
            assert_eq!(tinted, native);
        }

        chrome.set_enabled(false);
        chrome.prepare(&host, size, &[]);
        chrome.prepare_panes(size, std::iter::empty());
        for (artwork, frame, effects, original, _) in &mut markers {
            effects.images.clear();
            effects.placements.clear();
            assert!(!chrome.decorate(
                frame,
                effects,
                *artwork,
                [1, 1],
                Some(ColorSource::Default),
                1,
            ));
            assert_eq!(frame, original);
        }
        let mut plain = bkpr_tui_framework::blank(size);
        bkpr_tui_framework::text(&mut plain, 1, 1, "retained title and content", false);
        let original = plain.clone();
        assert!(!chrome.place_pane_base(&mut plain, rect, 0, 64, pane_base(false, &[])));
        assert_eq!(
            chrome.decorate_chat_panes(&mut plain, origin, &sections, 1, std::iter::empty()),
            0
        );
        for raised in [false, true] {
            assert!(!chrome.decorate_window_in_clipped(&mut plain, rect, raised, 128, &[]));
            assert!(!chrome.decorate_window_with_geometry(
                &mut plain,
                rect,
                raised,
                192,
                &[],
                geometry,
            ));
        }
        for accent in [None, Some(4), Some(3)] {
            crate::appearance::update_guide_theme(&mut guide_theme, &host, accent);
            guide_popup.text(
                &chrome.popup_context(&guide_theme, size, accent),
                guide_layout,
                1,
                &["Retained content".into()],
                &[],
            );
            assert!(guide_popup.effects().placements.is_empty());
        }
        assert_eq!(plain, original);
        assert!(host.graphics.supported());

        chrome.set_enabled(true);
        chrome.prepare(&host, size, &[]);
        chrome.prepare_panes(size, std::iter::once(rect));
        prepared(&mut chrome);
        for (artwork, frame, effects, _, image) in &mut markers {
            assert!(chrome.decorate(
                frame,
                effects,
                *artwork,
                [1, 1],
                Some(ColorSource::Default),
                1,
            ));
            assert!(std::sync::Arc::ptr_eq(image, &effects.images[0]));
        }
        assert!(chrome.place_pane_base(&mut plain, rect, 0, 64, pane_base(false, &[])));
    }

    #[test]
    fn compact_geometry_caches_nested_t_neighbors_and_odd_pixel_ownership() {
        let size = Size {
            cols: 40,
            rows: 24,
            cell_width: 9,
            cell_height: 20,
        };
        let rects = [
            Rect {
                x: 0,
                y: 0,
                width: 21,
                height: 24,
            },
            Rect {
                x: 20,
                y: 0,
                width: 20,
                height: 13,
            },
            Rect {
                x: 20,
                y: 12,
                width: 20,
                height: 12,
            },
        ];
        let mut cache = PaneGeometry::default();
        cache.prepare(size, rects.into_iter());
        assert_eq!(
            cache.placements,
            [
                DecorationGeometry {
                    bounds_px: [0, -11, 189, 491],
                    clip_px: [0, 0, 184, 480]
                },
                DecorationGeometry {
                    bounds_px: [180, -11, 360, 265],
                    clip_px: [184, 0, 360, 250]
                },
                DecorationGeometry {
                    bounds_px: [180, 234, 360, 491],
                    clip_px: [184, 250, 360, 480]
                },
            ]
        );
        let rect_storage = cache.rects.as_ptr();
        let placement_storage = cache.placements.as_ptr();
        cache.prepare(size, rects.into_iter());
        assert_eq!(cache.rects.as_ptr(), rect_storage);
        assert_eq!(cache.placements.as_ptr(), placement_storage);
        // The fork saturates excess height: unusually wide cells never produce
        // inverse contour translations or unsigned subtraction underflow.
        cache.prepare(
            Size {
                cell_width: 20,
                cell_height: 9,
                ..size
            },
            rects.into_iter(),
        );
        assert_eq!(cache.placements[1].bounds_px, [400, 0, 800, 117]);
        assert_eq!(cache.placements[2].bounds_px, [400, 108, 800, 216]);
    }

    #[test]
    fn corner_only_contacts_do_not_translate_or_clip_a_straight_edge() {
        let size = Size {
            cols: 20,
            rows: 20,
            cell_width: 9,
            cell_height: 20,
        };
        let rects = [
            Rect {
                x: 0,
                y: 0,
                width: 10,
                height: 10,
            },
            Rect {
                x: 9,
                y: 9,
                width: 10,
                height: 10,
            },
        ];
        let mut cache = PaneGeometry::default();
        cache.prepare(size, rects.into_iter());
        assert_eq!(
            cache.placements[0],
            DecorationGeometry {
                bounds_px: [0, -11, 90, 211],
                clip_px: [0, 0, 90, 200],
            }
        );
    }

    #[test]
    fn unready_artwork_preserves_marker_label_and_cursor() {
        let chrome = ChromeGraphics::new(None).unwrap();
        let mut frame = bkpr_tui_framework::blank(Size {
            cols: 8,
            rows: 2,
            cell_width: 10,
            cell_height: 20,
        });
        bkpr_tui_framework::text(&mut frame, 1, 0, "● label", false);
        let original = frame.clone();
        let mut effects = bkpr_tui_framework::graphics_frame(frame.size);
        assert!(!chrome.decorate(
            &mut frame,
            &mut effects,
            Artwork::Bee,
            [1, 0],
            Some(ColorSource::Default),
            1
        ));
        assert!(!chrome.decorate(
            &mut frame,
            &mut effects,
            Artwork::Hive,
            [1, 0],
            Some(ColorSource::Default),
            2
        ));
        assert_eq!(frame, original);
    }
    #[test]
    fn hierarchy_gutters_preserve_text_markers_until_artwork_is_ready() {
        let chrome = ChromeGraphics::new(None).unwrap();
        let mut frame = bkpr_tui_framework::blank(Size {
            cols: 28,
            rows: 3,
            cell_width: 10,
            cell_height: 20,
        });
        bkpr_tui_framework::text(&mut frame, 0, 0, " ● Workspace", false);
        bkpr_tui_framework::text(&mut frame, 0, 1, "    ● Terminal", false);
        bkpr_tui_framework::text(&mut frame, 0, 2, "    ◌ Hidden", false);
        let original = frame.clone();
        let mut effects = bkpr_tui_framework::graphics_frame(frame.size);
        assert!(!chrome.decorate(
            &mut frame,
            &mut effects,
            Artwork::Hive,
            [1, 0],
            Some(ColorSource::Default),
            1
        ));
        assert!(!chrome.decorate(
            &mut frame,
            &mut effects,
            Artwork::Bee,
            [4, 1],
            Some(ColorSource::Default),
            2
        ));
        assert!(!chrome.decorate(
            &mut frame,
            &mut effects,
            Artwork::BeeHidden,
            [4, 2],
            Some(ColorSource::Default),
            3
        ));
        assert_eq!(frame, original);
    }
}
