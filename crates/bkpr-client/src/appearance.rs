//! Bkpr's terminal-derived visual policy. The framework stores resolved styles only.
use bkpr_protocol::{ColorSource, Size, Style};
use bkpr_tui_framework::{
    ColorProbe, Role, Theme, ThemeStyles,
    color::{ColorTones, Intent, Metric, Tone},
    decoration::DecorationStyle,
    default_style,
};
use std::cell::Cell;

type CachedGuideInk = Option<(u64, [u8; 3], [u8; 3], [u8; 3])>;

thread_local! {
    static INACTIVE_GUIDE_INK: Cell<CachedGuideInk> = const { Cell::new(None) };
    static CHAT_DIVIDER_INK: Cell<Option<([u8; 3], [u8; 3])>> = const { Cell::new(None) };
    static FINDER_BACKGROUND: Cell<Option<([u8; 3], [u8; 3])>> = const { Cell::new(None) };
}

fn inferred_face(base: [u8; 3], references: &[[u8; 3]], intent: Intent) -> [u8; 3] {
    intent
        .resolve(Some(base), Some(references))
        .expect("inferred face inputs are present")
}

fn derive_inks(
    styles: &mut [Style; Role::COUNT],
    evidence: &ColorProbe,
    foreground: [u8; 3],
    background: [u8; 3],
) {
    for (role, intent) in [
        (Role::Muted, Intent::MutedInk),
        (Role::Border, Intent::BorderInk),
        (Role::Title, Intent::TitleInk),
    ] {
        let color = inferred_face(foreground, &[background], intent);
        let style = &mut styles[role as usize];
        style.foreground = color;
        style.foreground_source = ColorSource::Rgb(color);
        style.faint = false;
    }
    for (role, index) in [
        (Role::Accent, 4),
        (Role::Success, 2),
        (Role::Warning, 3),
        (Role::Error, 1),
        (Role::Info, 6),
        (Role::Secondary, 5),
        (Role::BrightAccent, 12),
        (Role::BrightInfo, 14),
    ] {
        if let Some(color) = evidence.palette.get(&index).copied() {
            let color = inferred_face(color, &[background], Intent::AccentInk);
            let style = &mut styles[role as usize];
            style.foreground = color;
            style.foreground_source = ColorSource::Rgb(color);
        }
    }
    if evidence.truecolor && evidence.background.is_some() {
        for (role, index) in [(Role::MarkdownHeading, 4), (Role::MarkdownStrong, 5)] {
            if let Some(&accent) = evidence.palette.get(&index) {
                let color = markdown_ink(foreground, background, accent);
                let style = &mut styles[role as usize];
                style.foreground = color;
                style.foreground_source = ColorSource::Rgb(color);
            }
        }
    }
    let inactive = styles[Role::Border as usize].foreground;
    let ink = focus_ring_ink(evidence, background, None, inactive);
    let focused = &mut styles[Role::FocusedBorder as usize];
    focused.foreground = ink;
    focused.foreground_source = ColorSource::Rgb(ink);
    let hover_accent = evidence.palette.get(&6).copied().unwrap_or(foreground);
    let hover_ink = inferred_face(hover_accent, &[background, inactive], Intent::FocusedInk);
    let hovered = &mut styles[Role::HoverBorder as usize];
    hovered.foreground = hover_ink;
    hovered.foreground_source = ColorSource::Rgb(hover_ink);
}

const FOCUS_RING_ACCENT_PERCENT: u16 = 60;

pub(crate) fn focus_ring_ink(
    evidence: &ColorProbe,
    background: [u8; 3],
    exterior: Option<[u8; 3]>,
    inactive: [u8; 3],
) -> [u8; 3] {
    let fallback = evidence.foreground.unwrap_or(background);
    let accent = evidence.palette.get(&4).copied().unwrap_or(fallback);
    let subtle = blend(accent, background, FOCUS_RING_ACCENT_PERCENT);
    let plain = [background, inactive];
    let with_exterior = [background, exterior.unwrap_or(background), inactive];
    let references: &[[u8; 3]] = if exterior.is_some() {
        &with_exterior
    } else {
        &plain
    };
    inferred_face(subtle, references, Intent::FocusedInk)
}

fn markdown_ink(foreground: [u8; 3], background: [u8; 3], accent: [u8; 3]) -> [u8; 3] {
    let intent = Intent::ReadableInk;
    let (minimum, _) = intent.bounds();
    let tint = blend(accent, foreground, 60);
    std::iter::once(tint)
        .chain(
            [45, 35, 25, 17]
                .into_iter()
                .map(|amount| blend(accent, foreground, amount)),
        )
        .find(|&color| Metric::Contrast.measure(color, background) >= minimum)
        .unwrap_or_else(|| inferred_face(tint, &[background], intent))
}

/// Native PTYs and pointer coordinates use the same gutter in rich and plain modes.
pub(crate) const PANE_BORDER: u16 = 1;

/// Extra columns inside each side of a graphics-backed pane.
pub(crate) const FANCY_PANE_PADDING: u16 = 1;

/// Whether the host has the color evidence and cell metrics needed for pane contours.
pub(crate) fn supports_decoration(host: &ColorProbe, size: Size) -> bool {
    host.truecolor
        && host.foreground.is_some()
        && host.background.is_some()
        && (2..=512).contains(&size.cell_width)
        && (2..=512).contains(&size.cell_height)
}

/// Ordinary local dialogs dim lower surfaces; palette previews and passive hints do not.
pub(crate) const MODAL_BACKGROUND_FAINT: bool = true;

/// Material policy from main 9ad93bd and retained fork 18890b23:
/// compact frames anchor the opening at the native content boundary;
/// their placement translates horizontal edges to equalize physical spacing.
/// Raised surfaces use the inverse shadow mask and the same bevel.
/// The sidebar itself is a plain matte surface, not a decorated window.
pub(crate) fn decoration_styles(host: &ColorProbe, size: Size) -> Option<[DecorationStyle; 2]> {
    use bkpr_tui_framework::decoration::DecorationKind;
    if !supports_decoration(host, size) {
        return None;
    }
    let (fg, bg) = (host.foreground?, host.background?);
    let cw = size.cell_width;
    let ch = size.cell_height;
    let thickness = cw.div_ceil(2).min(ch - 1);
    let popup_radius = (cw * 2 - thickness).min(ch - thickness);
    let pane_radius = (cw * 3 / 2).min(2 * cw).min(2 * ch);
    let surface = surface(fg, bg);
    let sigma_milli = (cw * 300).max(750);
    let offset_milli = cw * 180;
    let support = (offset_milli + sigma_milli * 5 + 1000).div_ceil(1000);
    let padding = [support.div_ceil(cw) * cw, support.div_ceil(ch) * ch];
    let recessed = DecorationStyle {
        kind: DecorationKind::Recessed,
        background: bg,
        surface,
        foreground: fg,
        mark: None,
        mark_width_milli: 0,
        mark_frame_px: None,
        transparent_left_gutter: false,
        inset_px: [cw, ch],
        outset_px: [0, 0],
        radius_px: pane_radius,
        sigma_milli,
        offset_milli: [offset_milli as i32; 2],
        shadow_opacity_milli: 720,
        lip_width_milli: (cw * 120).clamp(750, 2000),
        lip_highlight_milli: 240,
        lip_shade_milli: 240,
    };
    Some([
        recessed,
        DecorationStyle {
            kind: DecorationKind::RaisedSurface,
            // The supplied rect is the popup opening, not its shadow bounds.
            inset_px: padding,
            outset_px: padding,
            radius_px: popup_radius,
            shadow_opacity_milli: 450,
            ..recessed
        },
    ])
}

/// Pane materials for focused and hovered frames, derived from the same theme
/// roles and geometry as ordinary panes so native content cannot alter them.
pub(crate) fn pane_emphasis_styles(
    host: &ColorProbe,
    size: Size,
    pane: DecorationStyle,
) -> [DecorationStyle; 2] {
    use bkpr_tui_framework::decoration::DecorationKind;
    let styles = theme_styles(host);
    let inactive = styles.base[Role::Border as usize].foreground;
    let focused = focus_ring_ink(host, pane.surface, Some(pane.background), inactive);
    let hovered = styles.base[Role::HoverBorder as usize].foreground;
    let max = size.cell_width.saturating_mul(900).max(900);
    let focus_width = (size.cell_width.saturating_mul(360))
        .clamp(2000, 4200)
        .min(max);
    let hover_width = (size.cell_width.saturating_mul(340))
        .clamp(2000, 3800)
        .min(max);
    let mark_frame_px = Some([
        u32::from(PANE_BORDER + FANCY_PANE_PADDING) * size.cell_width,
        u32::from(PANE_BORDER) * size.cell_height,
    ]);
    [
        DecorationStyle {
            kind: DecorationKind::RecessedRim,
            mark: Some(focused),
            mark_width_milli: focus_width,
            mark_frame_px,
            transparent_left_gutter: false,
            ..pane
        },
        DecorationStyle {
            kind: DecorationKind::CornerBrackets,
            mark: Some(hovered),
            mark_width_milli: hover_width,
            mark_frame_px,
            transparent_left_gutter: false,
            ..pane
        },
    ]
}

/// Button faces follow the panel palette. The hover accent changes only the face,
/// while the framework reverses its bevel independently on press.
pub(crate) fn button_materials(
    host: &ColorProbe,
    size: Size,
) -> bkpr_tui_framework::button::Materials {
    let accent = theme_styles(host).base[Role::Accent as usize].foreground;
    control_materials(accent, size)
}

pub(crate) fn field_materials(
    background: [u8; 3],
    size: Size,
) -> bkpr_tui_framework::button::Materials {
    let face = inferred_face(background, &[background], Intent::MutedFace);
    control_materials(face, size)
}

pub(crate) fn recessed_fields(
    size: Size,
    pane: DecorationStyle,
) -> bkpr_tui_framework::form::RecessedFields {
    let face = inferred_face(
        pane.background,
        &[pane.background, pane.surface],
        Intent::MutedFace,
    );
    bkpr_tui_framework::form::RecessedFields::new(
        pane,
        pane.surface,
        [pane.background, face],
        control_radius(size),
        size.cell_width,
    )
}

fn control_radius(size: Size) -> u32 {
    (size.cell_width / 2).clamp(1, 7).min(size.cell_height / 3)
}

fn control_materials(face: [u8; 3], size: Size) -> bkpr_tui_framework::button::Materials {
    bkpr_tui_framework::button::Materials::new(
        face,
        control_radius(size),
        (size.cell_width * 180).clamp(1000, 2600),
        400,
        420,
    )
}

/// Physical passive-card attachment from retained fork 18890b23 joined.rs.
/// The bridge overlaps by one radius before the generic contour removes seams.
pub(crate) fn joined_surface(
    size: Size,
    popup: bkpr_tui_framework::Rect,
    item: bkpr_tui_framework::Rect,
    style: DecorationStyle,
) -> Option<bkpr_tui_framework::joined::JoinedSurface> {
    let cw = i32::try_from(size.cell_width).ok()?;
    let ch = i32::try_from(size.cell_height).ok()?;
    if !(2..=512).contains(&cw) || !(2..=512).contains(&ch) {
        return None;
    }
    let margin_x = cw - (cw + 1) / 2;
    let vertical_pad = ((cw + 3) / 4).min(ch / 8);
    let radius = i32::try_from(style.radius_px).ok()?;
    let popup_px = [
        i32::from(popup.x) * cw + margin_x,
        i32::from(popup.y) * ch + ch - vertical_pad,
        (i32::from(popup.x) + i32::from(popup.width)) * cw - margin_x,
        (i32::from(popup.y) + i32::from(popup.height)) * ch - ch + vertical_pad,
    ];
    if popup_px[2] - popup_px[0] < 2 * radius
        || popup_px[3] - popup_px[1] < 2 * radius
        || item.width == 0
        || item.height == 0
    {
        return None;
    }
    let mut item_px = [
        i32::from(item.x) * cw + margin_x,
        (i32::from(item.y) * ch - vertical_pad).max(0),
        (i32::from(item.x) + i32::from(item.width)) * cw - margin_x,
        (i32::from(item.y) + i32::from(item.height)) * ch + vertical_pad,
    ];
    if u32::from(item.x) + u32::from(item.width) <= u32::from(popup.x) + 1 {
        item_px[2] = popup_px[0] + radius;
    } else if u32::from(popup.x) + u32::from(popup.width) <= u32::from(item.x) + 1 {
        item_px[0] = popup_px[2] - radius;
    } else {
        return None;
    }
    Some(bkpr_tui_framework::joined::JoinedSurface {
        rects_px: [popup_px, item_px],
        style: DecorationStyle {
            inset_px: [0, 0],
            outset_px: [0, 0],
            ..style
        },
    })
}
const ROLES: [Role; Role::COUNT] = [
    Role::Base,
    Role::Panel,
    Role::Border,
    Role::FocusedBorder,
    Role::HoverBorder,
    Role::Muted,
    Role::Title,
    Role::Selected,
    Role::Hover,
    Role::Accent,
    Role::Success,
    Role::Warning,
    Role::Error,
    Role::Info,
    Role::Secondary,
    Role::BrightAccent,
    Role::BrightInfo,
    Role::MarkdownHeading,
    Role::MarkdownStrong,
];

/// Apply the sidebar's hover contrast to a recessed list's own fill.
pub(crate) fn hover_background(theme: &Theme, surface: ColorSource) -> ColorSource {
    match (theme.ink(Role::Base, false), surface) {
        (ColorSource::Rgb(fg), ColorSource::Rgb(surface)) => {
            ColorSource::Rgb(inferred_face(surface, &[surface, fg], Intent::HoverFace))
        }
        _ => theme.background(Role::Hover, false),
    }
}

fn interaction_faces(background: [u8; 3], foreground: [u8; 3]) -> ([u8; 3], [u8; 3]) {
    let hover = inferred_face(background, &[background, foreground], Intent::HoverFace);
    let mut selected = inferred_face(background, &[background, foreground], Intent::SelectedFace);
    if selected == hover {
        selected = inferred_face(
            background,
            &[background, foreground, hover],
            Intent::SelectedFace,
        );
    }
    (hover, selected)
}

fn apply_base_background(styles: &mut ThemeStyles, evidence: &ColorProbe, background: [u8; 3]) {
    for role in ROLES {
        if !matches!(role, Role::Selected | Role::Hover) {
            let style = &mut styles.base[role as usize];
            style.background = background;
            style.background_source = ColorSource::Rgb(background);
        }
    }
    let Some(foreground) = evidence.foreground else {
        return;
    };
    derive_inks(&mut styles.base, evidence, foreground, background);
    let (hover, selection) = interaction_faces(background, foreground);
    for (role, color) in [(Role::Selected, selection), (Role::Hover, hover)] {
        let style = &mut styles.base[role as usize];
        style.background = color;
        style.background_source = ColorSource::Rgb(color);
        style.inverse = false;
        style.underline = 0;
    }
    for role in ROLES {
        let style = &mut styles.selected[role as usize];
        style.background = selection;
        style.background_source = ColorSource::Rgb(selection);
        style.inverse = false;
    }
    derive_inks(&mut styles.selected, evidence, foreground, selection);
}

struct Recipe<'a> {
    evidence: &'a ColorProbe,
    styles: [Style; Role::COUNT],
    selected: [Style; Role::COUNT],
    panels: [Style; Role::COUNT],
}
impl Recipe<'_> {
    fn defaults(&self) -> ([u8; 3], [u8; 3]) {
        let fallback = default_style();
        (
            self.evidence.foreground.unwrap_or(fallback.foreground),
            self.evidence.background.unwrap_or(fallback.background),
        )
    }
    fn rebuild(&mut self) {
        let (fg, bg) = self.defaults();
        self.styles = std::array::from_fn(|_| {
            let mut style = default_style();
            style.foreground = fg;
            style.background = bg;
            style.underline_color = fg;
            style
        });
        self.styles[Role::Border as usize].faint = true;
        self.styles[Role::Muted as usize].faint = true;
        self.styles[Role::Title as usize].bold = true;
        self.styles[Role::Selected as usize].inverse = true;
        self.styles[Role::Hover as usize].underline = 1;
        for (role, index) in [
            (Role::FocusedBorder, 4),
            (Role::HoverBorder, 6),
            (Role::Accent, 4),
            (Role::Success, 2),
            (Role::Warning, 3),
            (Role::Error, 1),
            (Role::Info, 6),
            (Role::Secondary, 5),
            (Role::BrightAccent, 12),
            (Role::BrightInfo, 14),
        ] {
            let style = &mut self.styles[role as usize];
            style.foreground_source = ColorSource::Palette(index);
            // RGB is a resolution payload, not evidence about an unknown ANSI entry.
            style.foreground = self
                .evidence
                .palette
                .get(&usize::from(index))
                .copied()
                .unwrap_or(fg);
        }
        if let (true, Some(fg), Some(bg)) = (
            self.evidence.truecolor,
            self.evidence.foreground,
            self.evidence.background,
        ) {
            let surface = surface(fg, bg);
            for style in &mut self.styles {
                // UI palettes may differ from (or outlive missing) host defaults.
                style.foreground_source = ColorSource::Rgb(fg);
                style.background = surface;
                style.background_source = ColorSource::Rgb(surface);
            }
            self.styles[Role::Panel as usize].background = bg;
            self.styles[Role::Panel as usize].background_source = ColorSource::Rgb(bg);
            derive_inks(&mut self.styles, self.evidence, fg, surface);
            let (hover, selection) = interaction_faces(surface, fg);
            for (role, color) in [(Role::Selected, selection), (Role::Hover, hover)] {
                let style = &mut self.styles[role as usize];
                style.background = color;
                style.background_source = ColorSource::Rgb(color);
                style.inverse = false;
                style.underline = 0;
            }
        }
        self.selected = self.styles.clone();
        for role in ROLES {
            let selection = &self.styles[Role::Selected as usize];
            let style = &mut self.selected[role as usize];
            style.background = selection.background;
            style.background_source = selection.background_source;
            style.inverse = selection.inverse;
            style.faint = false;
        }
        if let (true, Some(fg), Some(_)) = (
            self.evidence.truecolor,
            self.evidence.foreground,
            self.evidence.background,
        ) {
            let selection = self.styles[Role::Selected as usize].background;
            derive_inks(&mut self.selected, self.evidence, fg, selection);
        }
        self.panels = self.styles.clone();
        for role in ROLES {
            if matches!(role, Role::Selected | Role::Hover | Role::Panel) {
                continue;
            }
            let style = &mut self.panels[role as usize];
            style.background = self.styles[Role::Panel as usize].background;
            style.background_source = self.styles[Role::Panel as usize].background_source;
        }
        if let (true, Some(fg), Some(bg)) = (
            self.evidence.truecolor,
            self.evidence.foreground,
            self.evidence.background,
        ) {
            derive_inks(&mut self.panels, self.evidence, fg, bg);
        }
    }
}
pub(crate) fn update_theme(theme: &mut Theme, host: &ColorProbe) -> bool {
    theme.update(host, 0, theme_styles)
}

pub(crate) fn inactive_tree_guide_ink(theme: &Theme) -> ColorSource {
    match (
        theme.ink(Role::Base, false),
        theme.background(Role::Base, false),
    ) {
        (ColorSource::Rgb(foreground), ColorSource::Rgb(background)) => {
            let key = (theme.revision(), foreground, background);
            let color = INACTIVE_GUIDE_INK.with(|cache| {
                if let Some((revision, cached_fg, cached_bg, color)) = cache.get()
                    && (revision, cached_fg, cached_bg) == key
                {
                    return color;
                }
                let color = inferred_face(foreground, &[background], Intent::GuideInk);
                cache.set(Some((key.0, foreground, background, color)));
                color
            });
            ColorSource::Rgb(color)
        }
        _ => ColorSource::Palette(8),
    }
}

pub(crate) fn update_guide_theme(theme: &mut Theme, host: &ColorProbe, accent: Option<u8>) -> bool {
    theme.update(
        host,
        accent.map_or(1, |index| 2 + u64::from(index)),
        |evidence| {
            let mut styles = theme_styles(evidence);
            if let Some(background) = guide_background(evidence, accent) {
                for style in styles
                    .base
                    .iter_mut()
                    .chain(&mut styles.selected)
                    .chain(&mut styles.panel)
                {
                    style.background = background;
                    style.background_source = ColorSource::Rgb(background);
                }
            }
            styles
        },
    )
}

/// Bkpr popup faces shared by terminal cells and cached chrome materials.
#[derive(Clone, Copy)]
pub(crate) enum Region {
    /// Neutral raised panel.
    Panel,
    /// Cyan-tinted query field.
    Search,
    /// Destructive action or failure.
    Error,
    /// Distinct pane finder body neighbouring the sidebar surface.
    Finder,
    /// Rename form.
    Rename,
    /// Creation form.
    Create,
}

impl Region {
    /// Choose a card's face for either its rim or its content.
    pub(crate) fn card(self, index: usize) -> Self {
        if index == 0 { Self::Search } else { self }
    }

    /// Resolve the face from the active palette, or retain native colors without RGB evidence.
    pub(crate) fn background(self, host: &ColorProbe) -> Option<[u8; 3]> {
        if !host.truecolor {
            return None;
        }
        let background = host.background?;
        let accent = match self {
            Self::Finder => return Some(finder_background(background)),
            Self::Panel => None,
            Self::Search => Some(6),
            Self::Error => Some(1),
            Self::Rename => Some(3),
            Self::Create => Some(4),
        };
        let foreground = host.foreground?;
        let lifted = std::array::from_fn(|channel| {
            encoded(linear(background[channel]) * 0.94 + linear(foreground[channel]) * 0.06)
        });
        Some(
            accent
                .and_then(|index| host.palette.get(&index))
                .map_or(lifted, |&color| mode_tint(lifted, color, 0.65)),
        )
    }
}

fn finder_background(background: [u8; 3]) -> [u8; 3] {
    FINDER_BACKGROUND.with(|cache| {
        if let Some((cached, color)) = cache.get()
            && cached == background
        {
            return color;
        }
        let color = inferred_face(background, &[background], Intent::SurfaceNeighbour);
        cache.set(Some((background, color)));
        color
    })
}

pub(crate) fn update_region_theme(theme: &mut Theme, host: &ColorProbe, region: Region) -> bool {
    theme.update(host, 256 + region as u64, |evidence| {
        let mut styles = theme_styles(evidence);
        if let Some(background) = region.background(evidence) {
            apply_base_background(&mut styles, evidence, background);
            styles.panel.clone_from(&styles.base);
        }
        styles
    })
}

/// Theme chat against its actual list fill, keeping the recessed panel for Markdown code.
pub(crate) fn update_chat_theme(
    theme: &mut Theme,
    host: &ColorProbe,
    background: Option<[u8; 3]>,
) -> bool {
    theme.update(host, 512, |evidence| {
        let mut styles = theme_styles(evidence);
        if let Some(background) = background {
            apply_base_background(&mut styles, evidence, background);
        }
        styles
    })
}

/// The chat's own surfaces and theme, which a maximized widget also lies on.
pub(crate) struct ChatPalette {
    source: Option<ChatColors>,
    surface: Option<[u8; 3]>,
    /// List, composer and parent fills, see [`chat_backgrounds`].
    pub(crate) backgrounds: [ColorSource; 3],
    pub(crate) theme: Theme,
}

/// What the fills are mixed from: truecolor support, foreground, background and cyan.
type ChatColors = (bool, Option<[u8; 3]>, Option<[u8; 3]>, Option<[u8; 3]>);

impl Default for ChatPalette {
    fn default() -> Self {
        Self {
            source: None,
            surface: None,
            backgrounds: [ColorSource::Default; 3],
            theme: Theme::default(),
        }
    }
}

impl ChatPalette {
    /// Follow the terminal's colors. Call it before painting anything that uses them.
    pub(crate) fn update(&mut self, host: &ColorProbe) {
        let source = (
            host.truecolor,
            host.foreground,
            host.background,
            host.palette.get(&6).copied(),
        );
        if self.source != Some(source) {
            self.source = Some(source);
            let fills = chat_backgrounds(host);
            self.backgrounds = fills.map_or([ColorSource::Default; 3], |fills| {
                fills.map(ColorSource::Rgb)
            });
            self.surface = fills.map(|fills| fills[0]);
        }
        update_chat_theme(&mut self.theme, host, self.surface);
    }
}

/// The colors a chat widget starts from, in the order its host names them: background, card,
/// text, secondary text, separator, hover, press, accent, success, warning, error, second
/// accent, info. `None` without evidence of the terminal's own colors.
pub(crate) fn widget_colors(theme: &Theme) -> Option<[[u8; 3]; 13]> {
    let ink = |role| theme.ink(role, false);
    let face = |role| theme.background(role, false);
    let colors = [
        face(Role::Base),
        theme.panel_style(Role::Base).background_source,
        ink(Role::Base),
        ink(Role::Muted),
        ink(Role::Border),
        face(Role::Hover),
        face(Role::Selected),
        ink(Role::Accent),
        ink(Role::Success),
        ink(Role::Warning),
        ink(Role::Error),
        ink(Role::Secondary),
        ink(Role::Info),
    ];
    let mut known = [[0; 3]; 13];
    for (known, color) in known.iter_mut().zip(colors) {
        let ColorSource::Rgb(color) = color else {
            return None;
        };
        *known = color;
    }
    Some(known)
}

/// Section fills over either the card frames or their inset text bodies.
pub(crate) fn picker_backgrounds(
    host: &ColorProbe,
    body: Region,
    layout: &bkpr_tui_framework::picker::PickerLayout,
    framed: bool,
) -> [bkpr_tui_framework::BackgroundSpan; 3] {
    std::array::from_fn(|index| bkpr_tui_framework::BackgroundSpan {
        rect: layout
            .cards()
            .get(index)
            .map_or_else(
                Default::default,
                |&(outer, body)| {
                    if framed { outer } else { body }
                },
            ),
        background: body
            .card(index)
            .background(host)
            .map_or(ColorSource::Default, ColorSource::Rgb),
    })
}

pub(crate) fn guide_background(host: &ColorProbe, accent: Option<u8>) -> Option<[u8; 3]> {
    if !host.truecolor {
        return None;
    }
    let background = host.background?;
    Some(
        accent
            .and_then(|index| host.palette.get(&usize::from(index)))
            .map_or(background, |&color| mode_tint(background, color, 0.40)),
    )
}

/// List, composer, and parent fills for the nested workspace chat pane.
pub(crate) fn chat_backgrounds(host: &ColorProbe) -> Option<[[u8; 3]; 3]> {
    let parent = guide_background(host, None)?;
    let neutral = inferred_face(parent, &[parent], Intent::ChatFill);
    let accent = host.palette.get(&6).copied();
    let composer = Intent::ChatComposer
        .resolve_tinted(Some(neutral), Some(&[neutral, parent]), accent)
        .expect("chat composer inputs are present");
    Some([neutral, composer, parent])
}

/// Divider ink that remains a visible but muted neighbour of a chat fill.
pub(crate) fn chat_divider_ink(fill: [u8; 3]) -> [u8; 3] {
    CHAT_DIVIDER_INK.with(|cache| {
        if let Some((cached_fill, color)) = cache.get()
            && cached_fill == fill
        {
            return color;
        }
        let best = inferred_face(fill, &[fill], Intent::Divider);
        cache.set(Some((fill, best)));
        best
    })
}

fn theme_styles(evidence: &ColorProbe) -> ThemeStyles {
    let mut recipe = Recipe {
        evidence,
        styles: std::array::from_fn(|_| default_style()),
        selected: std::array::from_fn(|_| default_style()),
        panels: std::array::from_fn(|_| default_style()),
    };
    recipe.rebuild();
    ThemeStyles {
        base: recipe.styles,
        selected: recipe.selected,
        panel: recipe.panels,
    }
}

// Fork 18890b23 output/recessed_frames/colors.rs:24–56.
// Zellij's MIT notice is retained in the framework decoration module.
fn mode_tint(background: [u8; 3], accent: [u8; 3], mut amount: f64) -> [u8; 3] {
    let base = background.map(linear);
    let accent = accent.map(linear);
    let light = linear_luminance(base);
    let accent_light = linear_luminance(accent);
    if light == 0.0 || accent_light == 0.0 {
        return background;
    }
    let target = accent.map(|channel| channel * light / accent_light);
    for channel in 0..3 {
        let delta = target[channel] - base[channel];
        if delta > 0.0 {
            amount = amount.min((1.0 - base[channel]) / delta);
        }
    }
    std::array::from_fn(|channel| {
        encoded(base[channel] + amount * (target[channel] - base[channel]))
    })
}
fn encoded(value: f64) -> u8 {
    let value = if value <= 0.0031308 {
        value * 12.92
    } else {
        1.055 * value.powf(1.0 / 2.4) - 0.055
    };
    (value * 255.0).round().clamp(0.0, 255.0) as u8
}
pub(crate) fn blend(fg: [u8; 3], bg: [u8; 3], percent: u16) -> [u8; 3] {
    std::array::from_fn(|index| {
        ((u16::from(fg[index]) * percent + u16::from(bg[index]) * (100 - percent) + 50) / 100) as u8
    })
}
fn linear(channel: u8) -> f64 {
    let value = f64::from(channel) / 255.0;
    if value <= 0.04045 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}
fn linear_luminance(rgb: [f64; 3]) -> f64 {
    rgb[0] * 0.2126 + rgb[1] * 0.7152 + rgb[2] * 0.0722
}
fn luminance(color: [u8; 3]) -> f64 {
    linear_luminance(color.map(linear))
}

/// Vivid and subdued project inks normalized for the actual sidebar background.
pub(crate) fn project_color_tones(background: [u8; 3]) -> ColorTones {
    let light = luminance(background) > 0.4;
    ColorTones {
        bright: Tone::vivid(background, 4.5),
        muted: Tone::new(if light { 0.62 } else { 0.56 }, 0.18),
    }
}

pub(crate) fn muted_ink(foreground: [u8; 3], background: [u8; 3]) -> [u8; 3] {
    inferred_face(foreground, &[background], Intent::MutedInk)
}

pub(crate) fn surface(fg: [u8; 3], bg: [u8; 3]) -> [u8; 3] {
    inferred_face(bg, &[bg, fg], Intent::SurfaceNeighbour)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(test)]
    fn contrast(left: [u8; 3], right: [u8; 3]) -> f64 {
        let (left, right) = (luminance(left), luminance(right));
        (left.max(right) + 0.05) / (left.min(right) + 0.05)
    }

    fn palette_probe(foreground: [u8; 3], background: [u8; 3]) -> ColorProbe {
        let mut host = ColorProbe {
            truecolor: true,
            foreground: Some(foreground),
            background: Some(background),
            ..ColorProbe::default()
        };
        host.palette.insert(1, [210, 70, 80]);
        host.palette.insert(2, [80, 190, 110]);
        host.palette.insert(3, [215, 175, 65]);
        host.palette.insert(4, [70, 120, 220]);
        host.palette.insert(5, [185, 95, 200]);
        host.palette.insert(6, [65, 190, 195]);
        host.palette.insert(12, [100, 160, 240]);
        host.palette.insert(14, [80, 210, 220]);
        host
    }

    #[test]
    fn focused_ring_blends_accent_toward_its_actual_background() {
        let host = palette_probe([205, 214, 244], [30, 30, 46]);
        let accent = host.palette[&4];
        let mut theme = Theme::default();
        update_theme(&mut theme, &host);
        let focused = theme.style(Role::FocusedBorder);
        let background = focused.background;
        let (floor, _) = Intent::FocusedInk.bounds();
        assert_ne!(focused.foreground, accent);
        let separation = Metric::OkLab.measure(focused.foreground, background);
        assert!(separation >= floor);
        assert!(separation < Metric::OkLab.measure(accent, background));
        let size = Size {
            cols: 40,
            rows: 10,
            cell_width: 9,
            cell_height: 18,
        };
        let pane = decoration_styles(&host, size).unwrap()[0];
        let [focus_mark, hover_mark] = pane_emphasis_styles(&host, size, pane);
        let mark = focus_mark.mark.unwrap();
        assert_ne!(mark, accent);
        let inactive = theme.style(Role::Border).foreground;
        assert_eq!(
            mark,
            focus_ring_ink(&host, pane.surface, Some(pane.background), inactive)
        );
        let floor = Intent::FocusedInk.bounds().0;
        for reference in [pane.surface, pane.background, inactive] {
            assert!(Metric::OkLab.measure(mark, reference) >= floor);
        }
        assert!(
            Metric::OkLab.measure(mark, pane.surface) < Metric::OkLab.measure(accent, pane.surface)
        );
        assert_ne!(mark, hover_mark.mark.unwrap());
    }

    #[test]
    fn focused_ring_keeps_visibility_floor_for_missing_and_coincident_accents() {
        let size = Size {
            cols: 40,
            rows: 10,
            cell_width: 9,
            cell_height: 18,
        };
        let (floor, ceiling) = Intent::FocusedInk.bounds();
        for accent in [None, Some([30, 30, 46]), Some([32, 31, 47])] {
            let mut host = palette_probe([205, 214, 244], [30, 30, 46]);
            if let Some(color) = accent {
                host.palette.insert(4, color);
            } else {
                host.palette.remove(&4);
            }
            let mut theme = Theme::default();
            update_theme(&mut theme, &host);
            let inactive = theme.style(Role::Border).foreground;
            let focused = theme.style(Role::FocusedBorder);
            assert!(Metric::OkLab.measure(focused.foreground, focused.background) >= floor);
            assert!(Metric::OkLab.measure(focused.foreground, focused.background) <= ceiling);
            assert!(Metric::OkLab.measure(focused.foreground, inactive) >= floor);
            let pane = decoration_styles(&host, size).unwrap()[0];
            let [focus, hover] = pane_emphasis_styles(&host, size, pane);
            let mark = focus.mark.unwrap();
            for reference in [pane.surface, pane.background, inactive] {
                assert!(
                    Metric::OkLab.measure(mark, reference) >= floor,
                    "{accent:?}"
                );
            }
            assert!(Metric::OkLab.measure(mark, pane.surface) <= ceiling);
            assert_ne!(mark, hover.mark.unwrap());
        }
    }

    #[test]
    fn inferred_faces_stay_distinct_across_light_and_dark_palette_extremes() {
        for (foreground, background) in [
            ([255; 3], [0; 3]),
            ([0; 3], [255; 3]),
            ([250; 3], [5; 3]),
            ([5; 3], [250; 3]),
        ] {
            let host = palette_probe(foreground, background);
            let mut theme = Theme::default();
            update_theme(&mut theme, &host);
            let base = theme.style(Role::Base);
            let ColorSource::Rgb(surface) = base.background_source else {
                panic!("complete evidence must resolve the base surface");
            };
            assert_ne!(surface, background, "{background:?}");
            assert!(
                contrast(surface, background) > 1.0,
                "{background:?} -> {surface:?}"
            );
            for role in [
                Role::Muted,
                Role::Border,
                Role::Title,
                Role::FocusedBorder,
                Role::HoverBorder,
                Role::Accent,
                Role::Success,
                Role::Warning,
                Role::Error,
                Role::Info,
                Role::Secondary,
                Role::BrightAccent,
                Role::BrightInfo,
            ] {
                let style = theme.style(role);
                assert!(matches!(style.foreground_source, ColorSource::Rgb(_)));
                assert!(
                    contrast(style.foreground, surface) > 1.0,
                    "{role:?} {:?} against {surface:?}",
                    style.foreground
                );
            }
            for role in [Role::Selected, Role::Hover] {
                let face = theme.style(role).background;
                assert!(
                    contrast(face, surface) > 1.0,
                    "{role:?} {face:?} against {surface:?}"
                );
                assert!(contrast(face, foreground) > 1.0);
            }
            assert_ne!(
                theme.style(Role::Selected).background,
                theme.style(Role::Hover).background
            );
            let hover = hover_background(&theme, base.background_source);
            let ColorSource::Rgb(hover) = hover else {
                panic!("complete evidence must resolve the hover face");
            };
            assert!(contrast(hover, surface) > 1.0);
            let other = [120, 80, 200];
            let ColorSource::Rgb(other_hover) = hover_background(&theme, ColorSource::Rgb(other))
            else {
                panic!("complete evidence must resolve a contrasting hover face");
            };
            assert_ne!(other_hover, other);
            assert!(contrast(other_hover, other) > 1.0);
            let finder = Region::Finder.background(&host).unwrap();
            assert!(
                contrast(finder, background) > 1.0,
                "finder {finder:?} against {background:?}"
            );
            let chat = chat_backgrounds(&host).unwrap();
            assert!(
                contrast(chat[0], chat[2]) > 1.0,
                "chat neutral {:?} against parent {:?}",
                chat[0],
                chat[2]
            );
            let size = Size {
                cols: 40,
                rows: 10,
                cell_width: 9,
                cell_height: 18,
            };
            let field = field_materials(background, size).styles()[0].background;
            assert!(
                contrast(field, background) > 1.0,
                "field {field:?} against {background:?}"
            );
        }
    }

    #[test]
    fn border_ink_and_interaction_faces_stay_visible_near_white() {
        let host = palette_probe([105; 3], [255; 3]);
        let mut theme = Theme::default();
        update_theme(&mut theme, &host);
        let panel = theme.panel_style(Role::Border);
        assert!(contrast(panel.foreground, panel.background) > 1.0);
        let base = theme.style(Role::Base);
        assert!(contrast(theme.style(Role::Border).foreground, base.background) > 1.0);

        let white_host = palette_probe([255; 3], [247; 3]);
        update_theme(&mut theme, &white_host);
        let base = theme.style(Role::Base);
        let selected = theme.style(Role::Selected).background;
        let hover = theme.style(Role::Hover).background;
        for face in [selected, hover] {
            assert_ne!(face, base.background);
            assert_ne!(face, white_host.foreground.unwrap());
            assert!(contrast(face, base.background) > 1.0);
            assert!(contrast(face, white_host.foreground.unwrap()) > 1.0);
        }
        assert_ne!(selected, hover);
    }

    #[test]
    fn coincident_defaults_still_derive_a_distinct_surface() {
        for surface_color in [[0; 3], [255; 3]] {
            let host = palette_probe(surface_color, surface_color);
            let mut theme = Theme::default();
            update_theme(&mut theme, &host);
            let base = theme.style(Role::Base).background;
            assert_ne!(base, surface_color);
            assert_ne!(surface(surface_color, surface_color), surface_color);
        }
    }

    #[test]
    fn chat_faces_stay_distinct_at_light_dark_and_coincident_extremes() {
        let (min_divider, max_divider) = Intent::Divider.bounds();
        let divider_metric = Intent::Divider.metric();
        for accent in [true, false] {
            for (foreground, background) in [
                ([255; 3], [0; 3]),
                ([0; 3], [255; 3]),
                ([250; 3], [5; 3]),
                ([5; 3], [250; 3]),
                ([0; 3], [0; 3]),
                ([255; 3], [255; 3]),
                ([20, 40, 160], [20, 40, 160]),
            ] {
                let mut host = palette_probe(foreground, background);
                if !accent {
                    host.palette.remove(&6);
                }
                let [neutral, composer, parent] = chat_backgrounds(&host).unwrap();
                assert_ne!(neutral, parent, "{background:?} accent={accent}");
                assert!(contrast(neutral, parent) > 1.0, "{background:?}");
                assert_ne!(composer, neutral, "{background:?} accent={accent}");
                assert!(contrast(composer, neutral) > 1.0, "{background:?}");
                assert_ne!(composer, parent, "{background:?} accent={accent}");
                assert!(contrast(composer, parent) > 1.0, "{background:?}");
                for fill in [neutral, composer] {
                    let divider = chat_divider_ink(fill);
                    let delta = divider
                        .into_iter()
                        .zip(fill)
                        .map(|(a, b)| a.abs_diff(b))
                        .max()
                        .unwrap();
                    assert!(delta > 0, "{background:?} accent={accent}");
                    assert!(
                        delta <= 32,
                        "{background:?} accent={accent}: {fill:?} -> {divider:?}"
                    );
                    let contrast = divider_metric.measure(divider, fill);
                    assert!(
                        (min_divider..=max_divider).contains(&contrast),
                        "{background:?} accent={accent}: {fill:?} -> {divider:?} ΔE {contrast}"
                    );
                    let fill_spread =
                        fill.into_iter().max().unwrap() - fill.into_iter().min().unwrap();
                    let divider_spread =
                        divider.into_iter().max().unwrap() - divider.into_iter().min().unwrap();
                    if fill_spread <= 4 {
                        assert!(divider_spread <= fill_spread + 2, "{fill:?} -> {divider:?}");
                    }
                }
            }
        }
        for fill in [
            [0; 3],
            [255; 3],
            [5, 5, 20],
            [255, 255, 254],
            [247, 243, 232],
            [20, 40, 160],
            [255, 0, 0],
        ] {
            let divider = chat_divider_ink(fill);
            let delta = divider
                .into_iter()
                .zip(fill)
                .map(|(a, b)| a.abs_diff(b))
                .max()
                .unwrap();
            let ratio = divider_metric.measure(divider, fill);
            assert!((1..=32).contains(&delta), "{fill:?} -> {divider:?}");
            assert!(
                (min_divider..=max_divider).contains(&ratio),
                "{fill:?} -> {divider:?}"
            );
            let fill_spread = fill.into_iter().max().unwrap() - fill.into_iter().min().unwrap();
            let divider_spread =
                divider.into_iter().max().unwrap() - divider.into_iter().min().unwrap();
            if fill_spread <= 4 {
                assert!(divider_spread <= fill_spread + 2, "{fill:?} -> {divider:?}");
            }
        }
    }

    #[test]
    fn inferred_face_audit_stays_within_intent_bounds_across_extremes() {
        fn expected_metric(intent: Intent) -> bkpr_tui_framework::color::Metric {
            use bkpr_tui_framework::color::Metric;
            match intent {
                Intent::SurfaceNeighbour
                | Intent::Divider
                | Intent::ChatFill
                | Intent::ChatComposer
                | Intent::MutedFace
                | Intent::BorderInk
                | Intent::FocusedInk
                | Intent::GuideInk
                | Intent::HoverFace
                | Intent::SelectedFace => Metric::OkLab,
                Intent::MutedInk | Intent::TitleInk | Intent::AccentInk | Intent::ReadableInk => {
                    Metric::Contrast
                }
            }
        }
        fn assert_bounds(label: &str, color: [u8; 3], references: &[[u8; 3]], intent: Intent) {
            let (minimum, maximum) = intent.bounds();
            let metric = intent.metric();
            assert_eq!(metric, expected_metric(intent), "{intent:?}");
            let floor = references
                .iter()
                .map(|&reference| metric.measure(color, reference))
                .fold(f64::INFINITY, f64::min);
            let ceiling = metric.measure(color, references[0]);
            assert!(
                floor >= minimum && ceiling <= maximum,
                "{label}: {color:?} against {references:?} floor {floor} ceiling {ceiling}, intent {intent:?}"
            );
        }

        for accent_present in [true, false] {
            for (foreground, background) in [
                ([255; 3], [0; 3]),
                ([0; 3], [255; 3]),
                ([250; 3], [5; 3]),
                ([5; 3], [250; 3]),
                ([0; 3], [0; 3]),
                ([255; 3], [255; 3]),
                ([255, 0, 0], [255, 0, 0]),
                ([20, 40, 160], [20, 40, 160]),
            ] {
                let mut host = palette_probe(foreground, background);
                if !accent_present {
                    host.palette.remove(&6);
                }
                let mut theme = Theme::default();
                update_theme(&mut theme, &host);
                let surface = theme.style(Role::Base).background;
                assert_bounds(
                    "surface",
                    surface,
                    &[background, foreground],
                    Intent::SurfaceNeighbour,
                );
                for (role, intent) in [
                    (Role::Muted, Intent::MutedInk),
                    (Role::Border, Intent::BorderInk),
                    (Role::Title, Intent::TitleInk),
                    (Role::Accent, Intent::AccentInk),
                    (Role::Success, Intent::AccentInk),
                    (Role::Warning, Intent::AccentInk),
                    (Role::Error, Intent::AccentInk),
                    (Role::Info, Intent::AccentInk),
                    (Role::Secondary, Intent::AccentInk),
                    (Role::BrightAccent, Intent::AccentInk),
                    (Role::BrightInfo, Intent::AccentInk),
                    (Role::FocusedBorder, Intent::FocusedInk),
                    (Role::HoverBorder, Intent::FocusedInk),
                ] {
                    if role == Role::Info && !accent_present {
                        continue;
                    }
                    let style = theme.style(role);
                    assert_bounds(
                        role_label(role),
                        style.foreground,
                        &[style.background],
                        intent,
                    );
                }
                let focused = theme.style(Role::FocusedBorder);
                let hovered = theme.style(Role::HoverBorder);
                let inactive = theme.style(Role::Border);
                assert_bounds(
                    "focused border",
                    focused.foreground,
                    &[focused.background, inactive.foreground],
                    Intent::FocusedInk,
                );
                assert_bounds(
                    "hover border",
                    hovered.foreground,
                    &[hovered.background, inactive.foreground],
                    Intent::FocusedInk,
                );
                assert_ne!(
                    focused.foreground, hovered.foreground,
                    "focus and hover borders need distinct palette accents"
                );
                for role in [Role::Selected, Role::Hover] {
                    let face = theme.style(role).background;
                    let intent = if role == Role::Selected {
                        Intent::SelectedFace
                    } else {
                        Intent::HoverFace
                    };
                    assert_bounds(role_label(role), face, &[surface, foreground], intent);
                }
                let [neutral, _, _] = chat_backgrounds(&host).unwrap();
                let mut chat_theme = Theme::default();
                update_chat_theme(&mut chat_theme, &host, Some(neutral));
                assert_bounds(
                    "chat code against prose",
                    neutral,
                    &[chat_theme.panel_style(Role::Base).background],
                    Intent::ChatFill,
                );
                for role in [Role::Selected, Role::Hover] {
                    let face = chat_theme.style(role).background;
                    let intent = if role == Role::Selected {
                        Intent::SelectedFace
                    } else {
                        Intent::HoverFace
                    };
                    assert_bounds(role_label(role), face, &[neutral, foreground], intent);
                }
                for role in [Role::Muted, Role::Border, Role::Title, Role::Accent] {
                    let style = theme.selected_style(role);
                    let intent = match role {
                        Role::Muted => Intent::MutedInk,
                        Role::Border => Intent::BorderInk,
                        Role::Title => Intent::TitleInk,
                        _ => Intent::AccentInk,
                    };
                    assert_bounds(
                        role_label(role),
                        style.foreground,
                        &[style.background],
                        intent,
                    );
                }
                let size = Size {
                    cols: 40,
                    rows: 10,
                    cell_width: 9,
                    cell_height: 18,
                };
                for (role, intent) in [
                    (Role::Muted, Intent::MutedInk),
                    (Role::Border, Intent::BorderInk),
                    (Role::Title, Intent::TitleInk),
                    (Role::Accent, Intent::AccentInk),
                    (Role::Success, Intent::AccentInk),
                    (Role::Warning, Intent::AccentInk),
                    (Role::Error, Intent::AccentInk),
                    (Role::Info, Intent::AccentInk),
                    (Role::Secondary, Intent::AccentInk),
                    (Role::BrightAccent, Intent::AccentInk),
                    (Role::BrightInfo, Intent::AccentInk),
                    (Role::FocusedBorder, Intent::FocusedInk),
                    (Role::HoverBorder, Intent::FocusedInk),
                ] {
                    if role == Role::Info && !accent_present {
                        continue;
                    }
                    let style = theme.panel_style(role);
                    assert_bounds(
                        role_label(role),
                        style.foreground,
                        &[style.background],
                        intent,
                    );
                    let style = theme.selected_style(role);
                    assert_bounds(
                        role_label(role),
                        style.foreground,
                        &[style.background],
                        intent,
                    );
                }
                let field = field_materials(background, size).styles()[0].background;
                assert_bounds("field", field, &[background], Intent::MutedFace);
                if let Some(styles) = decoration_styles(&host, size) {
                    let pane = styles[0];
                    let fields = recessed_fields(size, pane);
                    let recessed = fields.styles()[1].background;
                    assert_bounds(
                        "recessed",
                        recessed,
                        &[pane.background, pane.surface],
                        Intent::MutedFace,
                    );
                }
                if let Some(finder) = Region::Finder.background(&host) {
                    assert_bounds("finder", finder, &[background], Intent::SurfaceNeighbour);
                    let mut region_theme = Theme::default();
                    update_region_theme(&mut region_theme, &host, Region::Finder);
                    for role in [Role::Selected, Role::Hover] {
                        let intent = if role == Role::Selected {
                            Intent::SelectedFace
                        } else {
                            Intent::HoverFace
                        };
                        let face = region_theme.style(role).background;
                        assert_bounds(role_label(role), face, &[finder, foreground], intent);
                    }
                }
                if let ColorSource::Rgb(guide) = inactive_tree_guide_ink(&theme)
                    && let ColorSource::Rgb(guide_background) = theme.background(Role::Base, false)
                {
                    assert_bounds("guide", guide, &[guide_background], Intent::GuideInk);
                }
                let [neutral, composer, parent] = chat_backgrounds(&host).unwrap();
                assert_bounds("chat fill", neutral, &[parent], Intent::ChatFill);
                assert_bounds(
                    "chat composer",
                    composer,
                    &[neutral, parent],
                    Intent::ChatComposer,
                );
                assert_bounds(
                    "chat divider",
                    chat_divider_ink(neutral),
                    &[neutral],
                    Intent::Divider,
                );
                assert_bounds(
                    "chat composer divider",
                    chat_divider_ink(composer),
                    &[composer],
                    Intent::Divider,
                );
            }
        }
    }

    fn role_label(role: Role) -> &'static str {
        match role {
            Role::Muted => "muted",
            Role::Border => "border",
            Role::Title => "title",
            Role::Accent => "accent",
            Role::Success => "success",
            Role::Warning => "warning",
            Role::Error => "error",
            Role::Info => "info",
            Role::Secondary => "secondary",
            Role::BrightAccent => "bright accent",
            Role::BrightInfo => "bright info",
            Role::FocusedBorder => "focused border",
            Role::HoverBorder => "hover border",
            Role::MarkdownHeading => "Markdown heading",
            Role::MarkdownStrong => "Markdown strong emphasis",
            Role::Selected => "selected",
            Role::Hover => "hover",
            Role::Base | Role::Panel => "base",
        }
    }

    #[test]
    fn markdown_inks_use_different_theme_tints_with_readable_contrast() {
        for (foreground, background, heading, strong, expect_tint) in [
            (
                [205, 214, 244],
                [30, 30, 46],
                [137, 180, 250],
                [245, 194, 231],
                true,
            ),
            (
                [76, 79, 105],
                [239, 241, 245],
                [30, 102, 245],
                [234, 118, 203],
                true,
            ),
            ([85; 3], [230; 3], [225, 225, 240], [240, 225, 240], false),
        ] {
            let mut probe = ColorProbe {
                truecolor: true,
                foreground: Some(foreground),
                background: Some(background),
                palette: [(4, heading), (5, strong)].into(),
                ..Default::default()
            };
            let mut theme = Theme::default();
            let chat_fill = chat_backgrounds(&probe).unwrap()[0];
            update_chat_theme(&mut theme, &probe, Some(chat_fill));
            let inks = [Role::MarkdownHeading, Role::MarkdownStrong].map(|role| {
                let style = theme.style(role);
                assert!(matches!(style.foreground_source, ColorSource::Rgb(_)));
                assert!(Metric::Contrast.measure(style.foreground, chat_fill) >= 4.5);
                style.foreground
            });
            assert_ne!(inks[0], inks[1]);
            if expect_tint {
                assert_ne!(inks[0], foreground);
                assert!(Metric::OkLab.measure(inks[1], foreground) > 0.04);
            }

            // Swapping the theme colors must swap the inks, not their strength.
            probe.palette.extend([(4, strong), (5, heading)]);
            update_chat_theme(&mut theme, &probe, Some(chat_fill));
            assert_eq!(
                theme.ink(Role::MarkdownHeading, false),
                ColorSource::Rgb(inks[1])
            );
            assert_eq!(
                theme.ink(Role::MarkdownStrong, false),
                ColorSource::Rgb(inks[0])
            );

            probe.palette.remove(&4);
            update_chat_theme(&mut theme, &probe, Some(chat_fill));
            assert_eq!(
                theme.ink(Role::MarkdownHeading, false),
                theme.ink(Role::Base, false)
            );
            assert_eq!(
                theme.ink(Role::MarkdownStrong, false),
                ColorSource::Rgb(inks[0])
            );

            probe.truecolor = false;
            update_chat_theme(&mut theme, &probe, None);
            for role in [Role::MarkdownHeading, Role::MarkdownStrong] {
                assert_eq!(theme.ink(role, false), ColorSource::Default);
            }
        }
    }

    #[test]
    fn widgets_get_readable_colors_from_every_bundled_theme_or_none() {
        for &(id, name) in crate::themes::THEMES {
            let Some(preset) = id.supported_preset(true) else {
                continue;
            };
            let mut probe = ColorProbe {
                truecolor: true,
                foreground: Some(preset.foreground),
                background: Some(preset.background),
                palette: preset.ansi.into_iter().enumerate().collect(),
                ..Default::default()
            };
            let mut theme = Theme::default();
            let fill = chat_backgrounds(&probe).unwrap()[0];
            update_chat_theme(&mut theme, &probe, Some(fill));
            let [bg, card, text, secondary, _, hover, press, ..] = widget_colors(&theme).unwrap();
            assert_eq!(bg, fill, "{name}");
            for (ink, face) in [
                (text, bg),
                (text, card),
                (text, hover),
                (text, press),
                (secondary, bg),
                (secondary, card),
            ] {
                let contrast = Metric::Contrast.measure(ink, face);
                assert!(contrast >= 3.0, "{name}: {ink:?} on {face:?} is {contrast}");
            }
            probe.truecolor = false;
            update_chat_theme(&mut theme, &probe, None);
            assert_eq!(widget_colors(&theme), None);
        }
    }

    #[test]
    fn widgets_get_a_theme_from_text_and_background_colors_alone() {
        let mut palette = ChatPalette::default();
        for (foreground, background) in [([216, 222, 233], [16, 20, 24]), ([31, 35, 40], [255; 3])]
        {
            let probe = ColorProbe {
                truecolor: true,
                foreground: Some(foreground),
                background: Some(background),
                ..Default::default()
            };
            palette.update(&probe);
            let [bg, _, text, ..] = widget_colors(&palette.theme).unwrap();
            assert_eq!(Some(bg), chat_backgrounds(&probe).map(|fills| fills[0]));
            assert!(Metric::Contrast.measure(text, bg) >= 4.5);
        }
    }

    #[test]
    fn a_maximized_widget_lies_on_the_new_theme_in_the_first_frame_after_a_switch() {
        use bkpr_tui_framework::{UiSurface, image_viewer::ImageViewer};
        let size = Size {
            cols: 20,
            rows: 6,
            cell_width: 8,
            cell_height: 16,
        };
        let viewer = ImageViewer::live("Widget".into());
        let mut palette = ChatPalette::default();
        for (foreground, background) in [([220; 3], [20; 3]), ([20; 3], [240; 3])] {
            let probe = palette_probe(foreground, background);
            // One update before the viewer, and no chat painted in between.
            palette.update(&probe);
            let mut surface = UiSurface::new(size);
            viewer.paint(&mut surface, &palette.theme, |_, _| false);
            let fill = chat_backgrounds(&probe).unwrap()[0];
            let cell = &surface.frame.rows[2].cells[5];
            assert_eq!(cell.style.background, fill);
        }
    }

    #[test]
    fn bundled_markdown_inks_retain_distinct_hues_on_low_contrast_chat_fills() {
        for &(id, name) in crate::themes::THEMES {
            let Some(preset) = id.supported_preset(true) else {
                continue;
            };
            let probe = ColorProbe {
                truecolor: true,
                foreground: Some(preset.foreground),
                background: Some(preset.background),
                palette: preset.ansi.into_iter().enumerate().collect(),
                ..Default::default()
            };
            let mut theme = Theme::default();
            let fill = chat_backgrounds(&probe).unwrap()[0];
            update_chat_theme(&mut theme, &probe, Some(fill));
            let inks = [Role::MarkdownHeading, Role::MarkdownStrong].map(|role| {
                let ColorSource::Rgb(ink) = theme.ink(role, false) else {
                    panic!("{name}: {role:?} lost its tint");
                };
                assert!(
                    Metric::Contrast.measure(ink, fill) >= 4.5,
                    "{name}: {role:?}"
                );
                ink
            });
            assert!(Metric::OkLab.measure(inks[0], inks[1]) > 0.02, "{name}");
        }
    }

    #[test]
    fn pane_emphasis_marks_follow_theme_roles_and_keep_frame_geometry() {
        use bkpr_tui_framework::decoration::DecorationKind;
        for (foreground, background) in [([220; 3], [20; 3]), ([20; 3], [240; 3])] {
            let host = palette_probe(foreground, background);
            let size = Size {
                cols: 40,
                rows: 12,
                cell_width: 8,
                cell_height: 16,
            };
            let [pane, _] = decoration_styles(&host, size).unwrap();
            let [focus, hover] = pane_emphasis_styles(&host, size, pane);
            let mut theme = Theme::default();
            update_theme(&mut theme, &host);
            assert_eq!(focus.kind, DecorationKind::RecessedRim);
            assert_eq!(
                focus.mark,
                Some(focus_ring_ink(
                    &host,
                    pane.surface,
                    Some(pane.background),
                    theme.style(Role::Border).foreground
                ))
            );
            assert_eq!(hover.kind, DecorationKind::CornerBrackets);
            assert_eq!(hover.mark, Some(theme.style(Role::HoverBorder).foreground));
            assert_ne!(focus.mark, hover.mark);
            for style in [focus, hover] {
                assert!(style.mark_width_milli > 0);
                assert!(style.mark_width_milli <= size.cell_width * 1000);
                assert!(!style.transparent_left_gutter);
                assert_eq!(style.background, pane.background);
                assert_eq!(style.surface, pane.surface);
                assert_eq!(style.foreground, pane.foreground);
                assert_eq!(style.inset_px, pane.inset_px);
                assert_eq!(style.radius_px, pane.radius_px);
                assert_eq!(style.lip_width_milli, pane.lip_width_milli);
                assert_eq!(style.lip_highlight_milli, pane.lip_highlight_milli);
                assert_eq!(style.lip_shade_milli, pane.lip_shade_milli);
                assert_eq!(style.shadow_opacity_milli, pane.shadow_opacity_milli);
                let mark = style.mark.unwrap();
                assert_ne!(mark, style.background);
                assert_ne!(mark, style.surface);
            }
        }
    }

    #[test]
    fn missing_rgb_evidence_keeps_native_fallbacks() {
        let plain = ColorProbe::default();
        assert_eq!(Region::Finder.background(&plain), None);
        assert_eq!(Region::Search.background(&plain), None);
        assert_eq!(guide_background(&plain, Some(4)), None);
        assert_eq!(chat_backgrounds(&plain), None);
        let theme = Theme::default();
        assert_eq!(
            hover_background(&theme, ColorSource::Default),
            ColorSource::Default
        );
        assert_eq!(
            hover_background(&theme, ColorSource::Rgb([20; 3])),
            ColorSource::Default
        );
        assert_eq!(inactive_tree_guide_ink(&theme), ColorSource::Palette(8));

        let mut partial = ColorProbe {
            truecolor: true,
            foreground: Some([240; 3]),
            ..ColorProbe::default()
        };
        assert_eq!(Region::Finder.background(&partial), None);
        assert_eq!(Region::Search.background(&partial), None);
        assert_eq!(guide_background(&partial, Some(4)), None);
        assert_eq!(chat_backgrounds(&partial), None);
        partial.background = Some([16; 3]);
        partial.truecolor = false;
        assert_eq!(Region::Finder.background(&partial), None);
        assert_eq!(Region::Search.background(&partial), None);
        assert_eq!(guide_background(&partial, Some(4)), None);
        assert_eq!(chat_backgrounds(&partial), None);
    }

    #[test]
    fn static_material_requires_observed_defaults_and_truecolor() {
        let size = Size {
            cols: 80,
            rows: 24,
            cell_width: 10,
            cell_height: 20,
        };
        let mut host = ColorProbe::default();
        assert!(decoration_styles(&host, size).is_none());
        host.background = Some([20, 30, 40]);
        host.foreground = Some([230, 220, 210]);
        assert!(decoration_styles(&host, size).is_none());
        host.truecolor = true;
        let styles = decoration_styles(&host, size).unwrap();
        assert_ne!(styles[0], styles[1]);
        host.background = Some([235, 225, 215]);
        assert_ne!(styles, decoration_styles(&host, size).unwrap());
        host.background = None;
        assert!(decoration_styles(&host, size).is_none());
    }
    #[test]
    fn passive_join_uses_main_pixel_margins_and_bridges_either_side() {
        use bkpr_tui_framework::Rect;
        let size = Size {
            cols: 100,
            rows: 30,
            cell_width: 10,
            cell_height: 20,
        };
        let host = ColorProbe {
            foreground: Some([230; 3]),
            background: Some([20; 3]),
            truecolor: true,
            ..ColorProbe::default()
        };
        let style = decoration_styles(&host, size).unwrap()[1];
        let popup = Rect {
            x: 20,
            y: 3,
            width: 30,
            height: 12,
        };
        let item = Rect {
            x: 0,
            y: 7,
            width: 20,
            height: 2,
        };
        let joined = joined_surface(size, popup, item, style).unwrap();
        assert_eq!(joined.rects_px, [[205, 78, 495, 282], [5, 138, 220, 182]]);
        assert_eq!(joined.style.inset_px, [0, 0]);
        assert_eq!(joined.style.outset_px, [0, 0]);
        let right_item = Rect { x: 50, ..item };
        let joined = joined_surface(size, popup, right_item, style).unwrap();
        assert_eq!(joined.rects_px[1], [480, 138, 695, 182]);
        assert!(joined_surface(size, popup, Rect { x: 25, ..item }, style).is_none());
    }
    #[test]
    fn partial_evidence_and_capability_loss_retain_native_sources() {
        let mut probe = ColorProbe::default();
        let mut theme = Theme::default();
        probe.feed(b"10;rgb:eeee/eeee/eeee");
        probe.feed(b"11;rgb:1818/1818/1818");
        update_theme(&mut theme, &probe);
        assert_eq!(
            theme.style(Role::Base).background_source,
            ColorSource::Default
        );
        assert!(theme.style(Role::Selected).inverse);
        probe.feed(b"1+r5463");
        assert!(update_theme(&mut theme, &probe));
        assert!(matches!(
            theme.style(Role::Base).background_source,
            ColorSource::Rgb(_)
        ));
        assert!(!theme.style(Role::Selected).inverse);
        assert!(!update_theme(&mut theme, &probe));
        probe.truecolor = false;
        assert!(update_theme(&mut theme, &probe));
        assert_eq!(
            theme.style(Role::Base).background_source,
            ColorSource::Default
        );
        assert_eq!(
            theme.style(Role::Error).foreground_source,
            ColorSource::Palette(1)
        );
        assert!(theme.style(Role::Selected).inverse);
    }
    #[test]
    fn svg_ink_tracks_native_inverse_and_derived_selection() {
        let mut theme = Theme::default();
        update_theme(&mut theme, &ColorProbe::default());
        assert_eq!(theme.effective_ink(theme.style(Role::Selected)), None);
        let mut host = ColorProbe {
            foreground: Some([230, 220, 210]),
            background: Some([30, 40, 50]),
            ..ColorProbe::default()
        };
        update_theme(&mut theme, &host);
        assert_eq!(
            theme.effective_ink(theme.style(Role::Selected)),
            Some(ColorSource::Rgb([30, 40, 50]))
        );
        host.truecolor = true;
        update_theme(&mut theme, &host);
        let selected = theme.style(Role::Selected);
        assert!(!selected.inverse);
        assert_eq!(
            theme.effective_ink(selected),
            Some(selected.foreground_source)
        );
    }
    #[test]
    fn guide_mode_background_changes_without_terminal_color_change_and_restores() {
        use bkpr_tui_framework::UiSurface;
        let mut host = ColorProbe {
            truecolor: true,
            foreground: Some([230; 3]),
            background: Some([32, 36, 44]),
            ..ColorProbe::default()
        };
        host.palette.insert(4, [45, 100, 210]);
        host.palette.insert(3, [220, 180, 60]);
        let mut theme = Theme::default();
        let mut surface = UiSurface::new(Size {
            cols: 12,
            rows: 2,
            cell_width: 9,
            cell_height: 18,
        });
        let base = host.background.unwrap();
        let mut colors = Vec::new();
        for accent in [Some(4), Some(3), None, Some(4)] {
            update_guide_theme(&mut theme, &host, accent);
            surface.apply_theme(&theme, Role::Panel, &[]);
            let style = &surface.frame.rows[0].cells[0].style;
            assert_eq!(style.background_source, ColorSource::Rgb(style.background));
            // Half an encoded eight-bit step times the maximum sRGB slope.
            assert!((luminance(style.background) - luminance(base)).abs() <= 1.2 / 255.0);
            colors.push(style.background);
        }
        assert!(colors[0][2] > colors[0][0]);
        assert!(colors[1][0] > colors[1][2]);
        assert_eq!(colors[2], base);
        assert_eq!(colors[3], colors[0]);
        host.palette.clear();
        update_guide_theme(&mut theme, &host, Some(4));
        surface.apply_theme(&theme, Role::Panel, &[]);
        assert_eq!(surface.frame.rows[0].cells[0].style.background, base);
        host.truecolor = false;
        update_guide_theme(&mut theme, &host, Some(3));
        surface.apply_theme(&theme, Role::Panel, &[]);
        assert_eq!(
            surface.frame.rows[0].cells[0].style.background_source,
            ColorSource::Default
        );
    }
}
