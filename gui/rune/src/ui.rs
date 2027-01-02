//! Shared controls.
//!
//! Each builder takes the content, semantic intent and action once and owns layout, colours and
//! interaction feedback, so screens compose the same glass surfaces, pills and
//! cards. Accessibility keys and labels stay stable for the smoke drivers.

use crate::app::AppState;
use crate::appearance::GlassBlur;
use crate::fonts::block_line;
use crate::glass_plan::Layer;
use crate::icons;
use crate::motion;
use crate::theme::{self, Palette};
use crate::views::{Bars, Insets};
use crate::worker::BarPaper;
use rune::color::{extended_srgb_decode, extended_srgb_encode};
use rune::{
    Autocapitalize, Color, Cycle, El, ElementInfo, Icon, IntoPressHandler, Live, LiveRegion,
    Pixels, ScrollPos, ScrollSpec, Shadow, SurfaceFit, TextEdit, Transition, Tx, col, icon, row,
    text, text_input,
};

pub use crate::fonts::{mono, sans};

/// A label in bold small monospace with tracking, muted, for compact metadata.
pub fn caps(label: impl Into<String>, p: &Palette) -> El {
    let font = mono(11.0, 700.0).tracking(0.8);
    text(label.into())
        .min_h(block_line(&font))
        .font(font)
        .color(p.muted)
        .truncate()
}

/// A section heading.
pub fn section_title(label: impl Into<String>, p: &Palette) -> El {
    let font = sans(16.0, 700.0);
    text(label.into())
        .min_h(block_line(&font))
        .font(font)
        .color(p.ink)
        .wrap()
}

/// Mean room, in points, that rounding a text block up to whole points leaves below it.
pub const BLOCK_ROUNDING: f32 = 0.5;

/// Wrapping body copy in `color`, breaking a word longer than its line. The number of lines is not
/// known before layout, so the block takes the mean rounding: within half a point,
/// without drifting down a page.
pub fn body(label: impl Into<String>, size: f32, color: Color) -> El {
    text(label.into())
        .font(sans(size, 400.0))
        .color(color)
        .pb(BLOCK_ROUNDING)
        .wrap_anywhere()
}

/// Where a glass surface's backdrop blur comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Blur {
    /// The surface blurs its own backdrop.
    Own,
    /// A [`GlassLayer`] plate drawn earlier in the same place blurs it; the face only tints.
    Plate,
}

/// The glass material: a backdrop blur under a translucent canvas tint, a hairline rim and a
/// floating drop shadow. Callers give it a size; the radius is a pill.
pub fn glass(height: f32, p: &Palette, blur: Blur) -> El {
    glass_tinted(height, p.canvas, p, blur)
}

/// [`glass`] tinted with `tint` instead of the canvas.
pub fn glass_tinted(height: f32, tint: Color, p: &Palette, blur: Blur) -> El {
    glass_washed(height, tint, Color::TRANSPARENT, p, blur)
}

/// [`glass_tinted`] under a translucent `wash`, as one layer.
pub fn glass_washed(height: f32, tint: Color, wash: Color, p: &Palette, blur: Blur) -> El {
    let element = row().h(height);
    material(element, height / 2.0, tint, wash, p, blur, Taps::Stop)
}

/// `face` under `wash`, as one colour that looks the same over anything.
pub(crate) fn washed(face: Color, wash: Color) -> Color {
    let alpha = 1.0 - (1.0 - face.a) * (1.0 - wash.a);
    if wash.a <= 0.0 {
        return face;
    }
    blended(face, wash, wash.a / alpha).alpha(alpha)
}

/// What to draw over a [`washed`] face for the look of `rim` between that face and `wash`.
fn washed_rim(rim: Color, wash: Color) -> Color {
    if wash.a <= 0.0 {
        return rim;
    }
    blended(rim, wash, wash.a).alpha(rim.a)
}

/// `part` of `over` in `under`, mixed gamma-encoded as Rune blends layers.
pub(crate) fn blended(under: Color, over: Color, part: f32) -> Color {
    let channel = |under: f32, over: f32| {
        let [under, over] = [under, over].map(extended_srgb_encode);
        extended_srgb_decode(under * (1.0 - part) + over * part)
    };
    Color {
        r: channel(under.r, over.r),
        g: channel(under.g, over.g),
        b: channel(under.b, over.b),
        a: under.a,
    }
}

/// [`glass`] for a surface that is itself a control. The caller gives it the press handler, which
/// takes every tap on it.
pub fn glass_control(height: f32, p: &Palette, blur: Blur) -> El {
    material(
        row().h(height),
        height / 2.0,
        p.canvas,
        Color::TRANSPARENT,
        p,
        blur,
        Taps::Control,
    )
}

/// A glass surface as tall as its content.
pub fn glass_capsule(p: &Palette) -> El {
    material(
        row(),
        theme::CAPSULE_RADIUS,
        p.canvas,
        Color::TRANSPARENT,
        p,
        Blur::Own,
        Taps::Stop,
    )
}

/// What a tap on the bare face of a glass surface does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Taps {
    /// Nothing, and what the surface covers never gets it.
    Stop,
    /// It presses the surface, which is a control.
    Control,
}

/// The glass material on `element`, rounded to `radius`: a backdrop blur (its own, or a plate's)
/// under a drop shadow, then a face with a translucent `tint` and a hairline rim, both under
/// `wash`. When the user turned glass off, the face is opaque and keeps its shadow, with no blur pass. Every glass
/// surface goes through here so the preference reaches all of them. Content goes in as further
/// children, over the face, and gets its own taps whatever `taps` says.
fn material(
    element: El,
    radius: f32,
    tint: Color,
    wash: Color,
    p: &Palette,
    blur: Blur,
    taps: Taps,
) -> El {
    let face = |tint: Color| washed(p.glass_face(tint), wash);
    let mut element = element.radius(radius);
    if let (Blur::Own, Some(backdrop)) = (blur, p.backdrop()) {
        element = element.backdrop_blur(backdrop);
    }
    let cover = |key: &str| {
        rune::el()
            .key(key.to_owned())
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .radius(radius)
            .a11y_hidden()
    };
    // On an unfilled box of its own the shadow also shades the inside, over the blur.
    let mut shadow = cover("glass-shadow").box_shadow(p.glass_shadow());
    if taps == Taps::Stop {
        // On a child hidden from accessibility, so no screen reader finds a button there. A drag
        // still scrolls what is behind, and a field keeps the focus and its keyboard.
        shadow = shadow
            .on_background_press(|_: &mut AppState| {})
            .preserve_focus_on_press(true)
            .wheel_passes_below();
    }
    element.child(shadow).child(
        cover("glass-face")
            .fill(face(tint))
            .border(1.0, washed_rim(p.glass_rim(), wash))
            .group_fill(face(p.hover))
            .group_press()
            .press_fill(face(p.pressed))
            .press_motion(theme::FEEDBACK, theme::FEEDBACK),
    )
}

/// Marks where `layer` begins, or `None` where Android doesn't draw the glass. As a child of that
/// layer it paints before the others and shows nothing.
pub fn begins(layer: Layer, p: &Palette) -> Option<El> {
    (p.glass_on() && p.blur == GlassBlur::System).then(|| {
        rune::el()
            .key("layer-start")
            .paint_order(-1)
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .inert()
            .a11y_hidden()
            .backdrop_blur(layer.marker())
    })
}

/// Neighbouring glass surfaces drawn so Rune blurs them together.
///
/// Rune shares one backdrop copy, blur pyramid and render-pass split among consecutive blurs
/// unless something drawn between them touches the later one's sampled region. A surface's own
/// rim, shadow and glyphs do whenever surfaces sit close, so each would pay that fixed cost
/// again. The layer instead draws every surface's plate (a bare blur of the same shape) first and
/// the [`Blur::Plate`] faces after, in their original order. With glass off it holds only faces.
pub struct GlassLayer<'p> {
    palette: &'p Palette,
    plates: Vec<El>,
    faces: Vec<El>,
}

impl<'p> GlassLayer<'p> {
    /// An empty layer in palette `p`.
    pub fn new(p: &'p Palette) -> Self {
        Self {
            palette: p,
            plates: Vec::new(),
            faces: Vec::new(),
        }
    }

    /// Adds the [`Blur::Plate`] `face` keyed `key`, with corner `radius`. `place` sizes and
    /// positions it, and its plate (keyed `{key}-plate`) identically, so the blur stays under the
    /// face through layout, scrolling and presence transitions.
    pub fn surface(&mut self, key: &str, radius: f32, place: impl Fn(El) -> El, face: El) {
        if let Some(backdrop) = self.palette.backdrop() {
            self.plates.push(place(
                rune::el()
                    .key(format!("{key}-plate"))
                    .a11y_hidden()
                    .radius(radius)
                    .backdrop_blur(backdrop),
            ));
        }
        self.faces.push(place(face.key(key.to_owned())));
    }

    /// Adds `element`, which is not glass, among the faces in order.
    pub fn plain(&mut self, element: El) {
        self.faces.push(element);
    }

    /// The plates and the faces, for a caller that draws something between them.
    pub fn into_parts(self) -> (Vec<El>, Vec<El>) {
        (self.plates, self.faces)
    }

    /// Every plate, then every face.
    pub fn into_children(self) -> impl Iterator<Item = El> {
        self.plates.into_iter().chain(self.faces)
    }
}

/// Hover and press feedback of a plain control: the opaque hover and
/// pressed faces fade in under its content, and keyboard focus draws an accent rim.
fn interactive(element: El, p: &Palette) -> El {
    paced(element.hover(p.hover).press(p.pressed)).focus_ring(1.0, 0.0, p.accent)
}

/// Hover and press feedback of a glass control: its face moves to the hover and pressed tints.
fn interactive_glass(element: El, p: &Palette) -> El {
    paced(element.hover_group_pointer().press_group()).focus_ring(1.0, 0.0, p.glass_focus_rim(1.0))
}

fn paced(element: El) -> El {
    element
        .hover_motion(theme::FEEDBACK, theme::FEEDBACK)
        .press_motion(theme::FEEDBACK, theme::FEEDBACK)
}

/// A whole-surface button around `content`: role, label, focus and
/// feedback. The caller sizes it and sets its radius.
pub fn action_surface<M>(
    content: El,
    key: &str,
    label: &str,
    enabled: bool,
    p: &Palette,
    action: impl IntoPressHandler<M>,
) -> El {
    let surface = content
        .key(key.to_owned())
        .role("button")
        .label(label.to_owned())
        .focusable(enabled)
        .disabled(!enabled);
    if enabled {
        interactive(surface.on_press(action), p)
    } else {
        surface
    }
}

/// Disable a button without interactive descendants. Keep its hit area from activating an
/// enclosing or covered control, while announcing that the button is unavailable.
pub(crate) fn disabled_button(surface: El) -> El {
    surface
        .disabled(false)
        .aria_disabled(true)
        .aria_disabled_pressable(true)
        .on_background_press(rune::TxHandler::any(rune::Tx::live_only))
        .preserve_focus_on_press(true)
        .wheel_passes_below()
}

/// A pressable glass pill with an icon and optional caption. Icon-only
/// buttons are circles of `GLASS_HEIGHT`.
pub fn glass_button<M>(
    key: &str,
    glyph: &'static Icon,
    caption: Option<&str>,
    label: &str,
    p: &Palette,
    action: impl IntoPressHandler<M>,
) -> El {
    let mut button = glass_control(theme::GLASS_HEIGHT, p, Blur::Own)
        .key(key.to_owned())
        .role("button")
        .label(label.to_owned())
        .focusable(true)
        .center_y()
        .gap(8.0)
        .on_press(action)
        .child(icon(glyph, 18.0).color(p.ink));
    button = match caption {
        Some(caption) => button.px(16.0).child(
            text(caption.to_owned())
                .font(sans(14.0, 600.0))
                .color(p.ink)
                .truncate(),
        ),
        None => button.w(theme::GLASS_HEIGHT).justify_center(),
    };
    interactive_glass(button, p)
}

/// The pinned circular back button.
pub fn back_button<M>(
    label: &str,
    p: &Palette,
    blur: Blur,
    action: impl IntoPressHandler<M>,
) -> El {
    glass_circle(&icons::ARROW_LEFT, label, false, p, blur, action).key("back")
}

/// A round glass button of the floating header, `lit` while what it opens is open.
pub fn glass_circle<M>(
    glyph: &'static Icon,
    label: &str,
    lit: bool,
    p: &Palette,
    blur: Blur,
    action: impl IntoPressHandler<M>,
) -> El {
    let (wash, ink) = if lit {
        lit_glass(p)
    } else {
        (Color::TRANSPARENT, p.ink)
    };
    let size = theme::BACK_SIZE;
    let button = material(
        row().size(size, size),
        size / 2.0,
        p.canvas,
        wash,
        p,
        blur,
        Taps::Control,
    )
    .role("button")
    .label(label.to_owned())
    .focusable(true)
    .center()
    .on_press(action)
    .child(icon(glyph, 18.0).color(ink));
    interactive_glass(button, p)
}

/// The wash and ink of glass that stands for the current choice.
pub fn lit_glass(p: &Palette) -> (Color, Color) {
    (
        p.accent.alpha(if p.dark { 0.24 } else { 0.14 }),
        p.chat_user().0,
    )
}

/// A floating list pill with a full-height touch target.
pub(crate) struct ListItem<'a> {
    /// Key of the control.
    pub key: &'a str,
    /// Accessibility label.
    pub label: &'a str,
    /// Width and height of the control, and height of the pill.
    pub size: [f32; 3],
    /// Whether it is the current choice.
    pub lit: bool,
    /// Whether a press does something.
    pub enabled: bool,
}

impl ListItem<'_> {
    /// The control around `content`, pressed with `action`.
    pub fn build<M>(self, content: El, p: &Palette, action: impl IntoPressHandler<M>) -> El {
        let [width, slot, height] = self.size;
        let wash = if self.lit {
            lit_glass(p).0
        } else {
            Color::TRANSPARENT
        };
        let pill = material(
            row().size(width, height),
            height / 2.0,
            p.canvas,
            wash,
            p,
            Blur::Own,
            Taps::Control,
        )
        .child(content.size(width, height));
        let control = col()
            .key(self.key.to_owned())
            .role("button")
            .label(self.label.to_owned())
            .size(width, slot)
            .radius(slot / 2.0)
            .center()
            .child(pill);
        if self.enabled {
            interactive_glass(control.focusable(true).on_press(action), p)
        } else {
            disabled_button(control)
        }
    }
}

/// A tinted pill: a 38-point face in a 44-point target. Enabled primary pills use
/// accent ink; disabled pills use muted ink and a neutral face.
pub fn pill<M>(
    key: &str,
    glyph: Option<&'static Icon>,
    caption: &str,
    primary: bool,
    enabled: bool,
    p: &Palette,
    action: impl IntoPressHandler<M>,
) -> El {
    let look = PillLook::flat(primary, enabled, p);
    let leading = glyph.map(|glyph| icon(glyph, 15.0).color(look.ink));
    pill_with(key, leading, caption, look, enabled, p, action)
}

/// A secondary [`pill`] sized to the system text scale.
pub(crate) fn scaled_pill<M>(
    key: &str,
    glyph: Option<&'static Icon>,
    caption: &str,
    enabled: bool,
    type_scale: f32,
    p: &Palette,
    action: impl IntoPressHandler<M>,
) -> El {
    let look = PillLook {
        type_scale,
        ..PillLook::flat(false, enabled, p)
    };
    let leading = glyph.map(|glyph| icon(glyph, 15.0 * type_scale).color(look.ink));
    pill_with(key, leading, caption, look, enabled, p, action)
}

/// An outlined [`pill`], or with `primary` a filled one, sized to the system text scale.
pub(crate) fn form_pill<M>(
    key: &str,
    caption: &str,
    primary: bool,
    enabled: bool,
    type_scale: f32,
    p: &Palette,
    action: impl IntoPressHandler<M>,
) -> El {
    let flat = PillLook::flat(primary, enabled, p);
    let look = PillLook {
        type_scale,
        rim: Some(if primary && enabled {
            p.primary().alpha(if p.dark { 0.34 } else { 0.24 })
        } else {
            p.rule
        }),
        fill: if primary {
            flat.fill
        } else {
            Color::TRANSPARENT
        },
        ..flat
    };
    pill_with(key, None, caption, look, enabled, p, action)
}

/// A primary [`pill`] with a rim, to stay distinct on a tinted card. It grows with `type_scale`,
/// the system's text size, and never gets a smaller target.
pub fn raised_pill<M>(
    key: &str,
    glyph: &'static Icon,
    caption: &str,
    enabled: bool,
    type_scale: f32,
    p: &Palette,
    action: impl IntoPressHandler<M>,
) -> El {
    let look = PillLook {
        type_scale,
        rim: enabled.then(|| p.primary().alpha(if p.dark { 0.34 } else { 0.24 })),
        ..PillLook::flat(true, enabled, p)
    };
    let leading = icon(glyph, 15.0 * type_scale).color(look.ink);
    pill_with(key, Some(leading), caption, look, enabled, p, action)
}

/// A button that is only a glyph, beside or in place of a [`raised_pill`] on a tinted card: a
/// disc as high as a pill's face in a target as high as a pill's. `label` names it.
pub fn raised_disc<M>(
    key: &str,
    glyph: &'static Icon,
    label: &str,
    p: &Palette,
    action: impl IntoPressHandler<M>,
) -> El {
    let face = row()
        .size(PILL_FACE, PILL_FACE)
        .radius(PILL_FACE / 2.0)
        .center()
        .fill(p.ink.alpha(0.14))
        .child(icon(glyph, 18.0).color(p.ink));
    action_surface(
        row()
            .size(PILL_HEIGHT, PILL_HEIGHT)
            .shrink_by(0.0)
            .radius(PILL_HEIGHT / 2.0)
            .center()
            .child(face),
        key,
        label,
        true,
        p,
        action,
    )
}

/// A [`pill`] led by a full-colour picture, such as another app's icon.
pub fn picture_pill<M>(
    key: &str,
    picture: Option<&Pixels>,
    caption: &str,
    enabled: bool,
    p: &Palette,
    action: impl IntoPressHandler<M>,
) -> El {
    let leading = picture.map(|picture| {
        rune::el()
            .size(22.0, 22.0)
            .pixels_fit(picture, SurfaceFit::Fit)
            .opacity(if enabled { 1.0 } else { 0.6 })
    });
    pill_with(
        key,
        leading,
        caption,
        PillLook::flat(false, enabled, p),
        enabled,
        p,
        action,
    )
}

/// How a pill's face looks.
struct PillLook {
    ink: Color,
    fill: Color,
    rim: Option<Color>,
    /// Size of its text, over the usual.
    type_scale: f32,
}

impl PillLook {
    fn flat(primary: bool, enabled: bool, p: &Palette) -> Self {
        let primary = primary && enabled;
        Self {
            ink: if !enabled {
                p.muted
            } else if primary {
                p.primary()
            } else {
                p.secondary
            },
            fill: pill_tint(primary, p),
            rim: None,
            type_scale: 1.0,
        }
    }
}

fn pill_with<M>(
    key: &str,
    leading: Option<El>,
    caption: &str,
    look: PillLook,
    enabled: bool,
    p: &Palette,
    action: impl IntoPressHandler<M>,
) -> El {
    let target = pill_height(look.type_scale);
    let height = target - (PILL_HEIGHT - PILL_FACE);
    let mut face = row()
        .h(height)
        .px(10.0)
        .gap(6.0)
        .center()
        .grow(1.0)
        .radius(height / 2.0)
        .fill(look.fill)
        .children(leading)
        .child(
            text(caption.to_owned())
                .font(sans(14.0 * look.type_scale, 600.0))
                .color(look.ink)
                .truncate(),
        );
    if let Some(rim) = look.rim {
        face = face.border(1.0, rim);
    }
    let button = action_surface(
        row().h(target).radius(target / 2.0).center_y().child(face),
        key,
        caption,
        enabled,
        p,
        action,
    );
    if enabled {
        button
    } else {
        disabled_button(button)
    }
}

/// Height of a [`pill`]'s target.
pub const PILL_HEIGHT: f32 = 44.0;
/// Height of its visible face.
const PILL_FACE: f32 = 38.0;

/// Height of the target of a [`raised_pill`] whose text is `type_scale` times the usual size.
pub fn pill_height(type_scale: f32) -> f32 {
    PILL_FACE * type_scale.max(1.0) + PILL_HEIGHT - PILL_FACE
}

/// An icon-only pill: a 28-point disc in a 36-point target.
pub fn icon_pill<M>(
    key: &str,
    glyph: &'static Icon,
    label: &str,
    enabled: bool,
    p: &Palette,
    action: impl IntoPressHandler<M>,
) -> El {
    let face = row()
        .size(28.0, 28.0)
        .radius(14.0)
        .center()
        .fill(pill_tint(false, p))
        .child(icon(glyph, 15.0).color(p.secondary));
    action_surface(
        row().size(36.0, 36.0).radius(18.0).center().child(face),
        key,
        label,
        enabled,
        p,
        action,
    )
}

fn pill_tint(primary: bool, p: &Palette) -> Color {
    if primary {
        p.primary().alpha(if p.dark { 0.14 } else { 0.08 })
    } else {
        p.pill_tint
    }
}

/// A 40-point tile holding the mark of what a card is about: in the accent ink, or muted and
/// without a face while there is nothing to do with it.
pub fn glyph_tile(glyph: &'static Icon, lit: bool, p: &Palette) -> El {
    let (ink, fill) = if lit {
        (p.primary(), pill_tint(true, p))
    } else {
        (p.muted, Color::TRANSPARENT)
    };
    row()
        .size(40.0, 40.0)
        .shrink_by(0.0)
        .radius(6.0)
        .center()
        .fill(fill)
        .child(icon(glyph, 22.0).color(ink))
}

/// A raised card.
pub fn panel(p: &Palette) -> El {
    col()
        .w_full()
        .radius(theme::CARD_RADIUS)
        .fill(p.card_face)
        .border(1.0, p.card_border())
        .box_shadow(Shadow {
            x: 1.0,
            y: 3.0,
            blur: 6.0,
            spread: 0.0,
            color: p.card_shadow(),
            inset: false,
        })
}

/// A one-point rule inside a card, inset from its sides.
pub fn divider(p: &Palette) -> El {
    row()
        .w_full()
        .h(1.0)
        .px(12.0)
        .child(rune::el().grow(1.0).h(1.0).fill(p.rule))
}

/// Content that opens and closes by height. It stays mounted while closed,
/// hidden from input and assistive technology.
pub fn card_reveal(key: &str, open: bool, content: El) -> El {
    let content = if open {
        content
    } else {
        content.a11y_hidden().disabled(true)
    };
    col()
        .key(key.to_owned())
        .w_full()
        .animated_height_auto(open, theme::NAVIGATION)
        .child(content)
}

/// A named session or standalone host preceded by its server glyph.
pub(crate) fn server_name(label: El, offline: bool, p: &Palette) -> El {
    let (glyph, ink) = if offline {
        (&icons::TABLER_SERVER_OFF, p.error)
    } else {
        (&icons::TABLER_SERVER, p.muted)
    };
    row()
        .key("server-identity")
        .gap(5.0)
        .center_y()
        .min_w(0.0)
        .child(
            icon(glyph, 14.0)
                .key("server-icon")
                .color(ink)
                .a11y_hidden(),
        )
        .child(label.min_w(0.0))
}

/// The host address, tinted red when offline.
pub fn host_label(address: impl Into<String>, offline: bool, p: &Palette) -> El {
    caps(address, p)
        .color(if offline { p.error } else { p.secondary })
        .min_w(0.0)
}

/// A page title that leaves room for the pinned back button when `back` is set.
pub fn page_header(title: &str, back: bool, p: &Palette) -> El {
    let mut header = row()
        .key("page-header")
        .w_full()
        .h(if back { theme::BACK_SIZE } else { 53.0 })
        .gap(10.0)
        .center_y();
    if back {
        header = header.child(rune::el().w(theme::BACK_SIZE));
    }
    header.child(
        text(title.to_owned())
            .key("title")
            .font(if back {
                sans(24.0, 650.0).tracking(-0.5)
            } else {
                sans(32.0, 650.0).tracking(-0.5)
            })
            .color(p.ink)
            .truncate()
            .grow(1.0)
            .min_w(0.0),
    )
}

/// The title of a form page, `gap` points after the room it leaves for the pinned back button.
pub fn form_heading(title: &str, size: f32, gap: f32, p: &Palette) -> El {
    row()
        .w_full()
        .h(theme::BACK_SIZE)
        .pl(theme::BACK_SIZE + gap)
        .center_y()
        .child(
            text(title.to_owned())
                .key("title")
                .font(sans(size, 650.0))
                .color(p.ink)
                .truncate()
                .min_w(0.0),
        )
}

/// A labelled text field; Return runs `entered`.
pub fn form_field<S: 'static>(
    edit: &TextEdit,
    key: &str,
    label: &str,
    enabled: bool,
    p: &Palette,
    lens: impl for<'a> Fn(&'a mut S) -> &'a mut TextEdit + 'static,
    entered: impl Fn(&mut S, &mut Tx) + 'static,
) -> El {
    let input = text_input(edit, mono(FIELD_TEXT, 400.0))
        .key(key.to_owned())
        .label(label.to_owned())
        .single_line()
        .autocapitalize(Autocapitalize::None)
        .autocorrect(false)
        .color(p.ink)
        .w_full()
        .h(FIELD_HEIGHT)
        .align_y(rune::Align::Center)
        .px(10.0)
        .radius(theme::TILE_RADIUS)
        .fill(p.canvas)
        .border(1.0, p.rule)
        .focus_border(p.accent)
        .disabled(!enabled)
        .on_edit(lens)
        .on_submit(entered);
    col()
        .w_full()
        .gap(5.0)
        .child(caps(label, p).a11y_hidden())
        .child(input)
}

/// Moves keyboard focus to the control `key`: what Return does in most fields of a form.
pub fn focus_next<S>(key: &'static str) -> impl Fn(&mut S, &mut Tx) {
    move |_, tx| tx.focus(key, true)
}

/// A switch with an "On"/"Off" caption.
pub fn switch<M>(
    key: &str,
    label: &str,
    checked: bool,
    enabled: bool,
    p: &Palette,
    action: impl IntoPressHandler<M>,
) -> El {
    let caption = text(if checked { "On" } else { "Off" })
        .font(sans(13.0, 400.0))
        .color(if enabled { p.ink } else { p.muted })
        .align(rune::Align::End)
        .w(30.0);
    toggle(key, label, caption, checked, enabled, p, action).h_full()
}

/// A whole-row switch: `leading` content, then the track.
pub fn toggle<M>(
    key: &str,
    label: &str,
    leading: El,
    checked: bool,
    enabled: bool,
    p: &Palette,
    action: impl IntoPressHandler<M>,
) -> El {
    let track = row()
        .w(42.0)
        .h(24.0)
        .radius(12.0)
        .px(3.0)
        .center_y()
        .fill(if checked { p.accent } else { p.ink.alpha(0.18) })
        .opacity(if enabled { 1.0 } else { 0.62 })
        .motion(theme::FEEDBACK_SPRING)
        .child(
            rune::el()
                .w(if checked { 18.0 } else { 0.0 })
                .frame_motion(theme::FEEDBACK),
        )
        .child(rune::el().size(18.0, 18.0).radius(9.0).fill(p.canvas));
    let mut control = row()
        .key(key.to_owned())
        .role("switch")
        .label(label.to_owned())
        .checked(checked)
        .focusable(enabled)
        .disabled(!enabled)
        .gap(8.0)
        .pr(8.0)
        .center_y()
        .radius(theme::TILE_RADIUS)
        .child(leading)
        .child(track);
    if enabled {
        control = interactive(control.on_press(action), p);
    }
    control
}

/// Diameter of the slider knob; the value maps onto the travel between its two rests.
const KNOB: f32 = 22.0;

/// What a slider gesture reports.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SliderEdit {
    /// The value moved; more edits may follow.
    Moved(f32),
    /// The gesture or keyboard step ended on this value.
    Committed(f32),
}

/// A labelled slider over a bounded [`Range`](crate::appearance::Range), showing its value as
/// `shown` text. Its touch drag is horizontal only, so a vertical pan
/// over it still scrolls the page.
#[allow(clippy::too_many_arguments)]
pub fn slider<S: 'static>(
    key: &str,
    label: &str,
    value: f32,
    range: crate::appearance::Range,
    shown: String,
    enabled: bool,
    p: &Palette,
    edit: impl Fn(&mut S, SliderEdit) + 'static,
) -> El {
    let fraction = range.fraction(value);
    let edit = std::rc::Rc::new(edit);
    let rail = |fill: Color| rune::el().h(4.0).radius(2.0).fill(fill).min_w(0.0);
    let track = row()
        .w_full()
        .h(40.0)
        .px(KNOB / 2.0)
        .center_y()
        .opacity(if enabled { 1.0 } else { 0.62 })
        .child(
            rail(p.ink.alpha(0.18))
                .grow(1.0)
                .child(rail(if enabled { p.accent } else { p.muted }).w_frac(fraction)),
        )
        .child(
            row()
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .center_y()
                .child(rune::el().grow(fraction).min_w(0.0))
                .child(
                    rune::el()
                        .size(KNOB, KNOB)
                        .radius(KNOB / 2.0)
                        .fill(p.canvas)
                        .border(1.0, if enabled { p.accent } else { p.rule })
                        .shadow(
                            1.0,
                            3.0,
                            Color::BLACK.alpha(if p.dark { 0.48 } else { 0.18 }),
                        ),
                )
                .child(rune::el().grow(1.0 - fraction).min_w(0.0)),
        );
    let caption = row()
        .w_full()
        .h(20.0)
        .gap(8.0)
        .center_y()
        .child(
            text(label.to_owned())
                .font(sans(15.0, 600.0))
                .color(if enabled { p.ink } else { p.muted })
                .grow(1.0)
                .min_w(0.0)
                .truncate(),
        )
        .child(
            text(shown)
                .key(format!("{key}-value"))
                .font(mono(13.0, 400.0))
                .color(if enabled { p.secondary } else { p.muted }),
        );
    let mut control = track
        .key(key.to_owned())
        .role("slider")
        .label(label.to_owned())
        .range_value(
            f64::from(value),
            f64::from(range.minimum),
            f64::from(range.maximum),
        )
        .range_step(f64::from(range.step))
        .focusable(enabled)
        .disabled(!enabled)
        .focus_ring(1.0, 0.0, p.accent);
    if enabled {
        let (drag, step, limit) = (edit.clone(), edit.clone(), edit);
        control = control
            .touch_drag_axis(true)
            .on_drag(move |s: &mut S, d: &mut rune::Drag, _: &mut rune::Tx| {
                let value = range.at((d.x - KNOB / 2.0) / (d.w - KNOB).max(1.0));
                drag(
                    s,
                    if d.phase == rune::Phase::Up {
                        SliderEdit::Committed(value)
                    } else {
                        SliderEdit::Moved(value)
                    },
                );
            })
            .on_step(move |s: &mut S, n: i32, _: &mut rune::Tx| {
                let value = range.clamp(value + n as f32 * range.step);
                step(s, SliderEdit::Committed(value));
            })
            .on_step_limit(move |s: &mut S, end: bool, _: &mut rune::Tx| {
                let value = if end { range.maximum } else { range.minimum };
                limit(s, SliderEdit::Committed(value));
            });
    }
    col()
        .w_full()
        .h(68.0)
        .px(12.0)
        .pt(6.0)
        .child(caption)
        .child(control)
}

/// A checkbox row (the password modal's "Install this device’s public key").
pub fn checkbox<M>(
    key: &str,
    label: &str,
    checked: bool,
    p: &Palette,
    action: impl IntoPressHandler<M>,
) -> El {
    row()
        .key(key.to_owned())
        .role(ChoiceMark::Check.role())
        .label(label.to_owned())
        .checked(checked)
        .focusable(true)
        .radius(theme::TILE_RADIUS)
        .min_h(44.0)
        .padding(4.0)
        .gap(8.0)
        .center_y()
        .on_press(action)
        .child(choice_mark(ChoiceMark::Check, checked, true, 1.0, p))
        .child(body(label, 13.0, p.ink).grow(1.0).min_w(0.0))
}

/// How a choice shows whether it is selected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChoiceMark {
    /// One of several that go together.
    Check,
    /// The only one of its group.
    Radio,
}

impl ChoiceMark {
    /// The accessibility role of its control.
    pub fn role(self) -> &'static str {
        match self {
            Self::Check => "checkbox",
            Self::Radio => "radio",
        }
    }
}

/// The box or circle beside a choice, sized to the text at `type_scale`.
pub fn choice_mark(
    kind: ChoiceMark,
    checked: bool,
    enabled: bool,
    type_scale: f32,
    p: &Palette,
) -> El {
    let size = 18.0 * type_scale.max(1.0);
    let tint = if enabled { p.accent } else { p.muted };
    let mark = row()
        .size(size, size)
        .shrink_by(0.0)
        .border(1.0, tint)
        .fill(if checked {
            tint.alpha(0.18)
        } else {
            rune::Color::TRANSPARENT
        })
        .center();
    match kind {
        ChoiceMark::Check => mark.radius(3.0).child(
            text(if checked { "✓" } else { "" })
                .font(sans(13.0 * type_scale.max(1.0), 400.0))
                .color(p.ink)
                .a11y_hidden(),
        ),
        ChoiceMark::Radio => mark.radius(size / 2.0).children(checked.then(|| {
            rune::el()
                .size(size / 2.0, size / 2.0)
                .radius(size / 4.0)
                .fill(tint)
        })),
    }
}

/// A full-width outlined choice around `content`, announced as `label`.
#[allow(clippy::too_many_arguments)]
pub fn choice_row<M>(
    key: &str,
    label: &str,
    kind: ChoiceMark,
    checked: bool,
    enabled: bool,
    content: El,
    type_scale: f32,
    p: &Palette,
    action: impl IntoPressHandler<M>,
) -> El {
    let choice = action_surface(
        row()
            .w_full()
            .min_h(44.0)
            .px(13.0)
            .py(9.0)
            .gap(11.0)
            .center_y()
            .radius(theme::TILE_RADIUS)
            .border(1.0, if checked { p.accent } else { p.rule })
            .fill(if checked {
                p.accent.alpha(0.14)
            } else {
                rune::Color::TRANSPARENT
            })
            .child(choice_mark(kind, checked, enabled, type_scale, p))
            .child(content),
        key,
        label,
        enabled,
        p,
        action,
    )
    .role(kind.role())
    .checked(checked);
    if enabled {
        choice
    } else {
        disabled_button(choice)
    }
}

/// A busy indicator: a ring breathing on the shared wall clock.
pub fn spinner(size: f32, p: &Palette) -> El {
    spinner_ink(size, p.secondary)
}

/// A [`spinner`] drawn in `ink`.
pub fn spinner_ink(size: f32, ink: Color) -> El {
    static STOPS: [(f32, f32); 3] = [(0.0, 0.25), (0.5, 1.0), (1.0, 0.25)];
    rune::el()
        .size(size, size)
        .radius(size / 2.0)
        .border(2.0, ink)
        .cycle(Cycle {
            period: 1.0,
            phase: 0.0,
            stops: &STOPS,
            still: 0.7,
            fps: Cycle::DISPLAY_RATE,
        })
}

/// The "Advanced options" disclosure row.
pub fn advanced_disclosure<M>(
    key: &str,
    open: bool,
    enabled: bool,
    p: &Palette,
    action: impl IntoPressHandler<M>,
) -> El {
    let content = row()
        .w_full()
        .h(40.0)
        .radius(theme::TILE_RADIUS)
        .pl(4.0)
        .gap(6.0)
        .center_y()
        .child(
            text("›")
                .font(sans(19.0, 400.0))
                .color(p.secondary)
                .a11y_hidden()
                .rotate(if open {
                    std::f32::consts::FRAC_PI_2
                } else {
                    0.0
                })
                .rotate_motion(theme::FEEDBACK),
        )
        .child(section_title("Advanced options", p));
    let label = if open {
        "Collapse advanced options"
    } else {
        "Expand advanced options"
    };
    action_surface(content, key, label, enabled, p, action).expanded(open)
}

/// Thickness of a scroll thumb.
const THUMB: f32 = 3.0;
/// Shortest scroll thumb.
const THUMB_MIN: f32 = 24.0;

/// Top and height of the thumb of a viewport scrolled to `at`, on a track `start` and `end` short
/// of its two ends. A viewport that shows all its content has none.
fn thumb_span(at: ScrollPos, [start, end]: [f32; 2]) -> (f32, f32) {
    let (visible, hidden) = (at.viewport[1], at.max[1]);
    let track = (visible - start - end).max(0.0);
    if hidden <= 0.0 {
        return (start, 0.0);
    }
    let height = (track * visible / (visible + hidden))
        .max(THUMB_MIN)
        .min(track);
    let progress = (at.offset[1] / hidden).clamp(0.0, 1.0);
    (start + (track - height) * progress, height)
}

/// A vertical scroll viewport over `content`, a centred column at most `column` points wide with
/// the thumb at its right edge. It is as tall as its content where its
/// parent allows, and scrolls beside the column too. The thumb follows the scroll without
/// rebuilding the view.
pub fn scroll_view(key: &str, column: f32, content: El, p: &Palette) -> El {
    scroller(key, column, content, Bars::default(), p, |viewport| {
        viewport
    })
}

/// A [`scroll_view`] that fills the rest of its page and passes [`under_bars`]. Scrolled to
/// either end, `content` rests clear of them. The viewport passes through `finish`, such as to
/// follow its position.
pub fn page_scroll(
    key: &str,
    column: f32,
    content: El,
    bars: Bars,
    p: &Palette,
    finish: impl FnOnce(El) -> El,
) -> El {
    let content = col().pt(bars.top).pb(bars.bottom).child(content.w_full());
    under_bars(
        scroller(key, column, content, bars, p, finish),
        bars,
        p.backdrop,
    )
}

/// Height of a [`form_field`], in points.
const FIELD_HEIGHT: f32 = 44.0;
/// Size of its text.
const FIELD_TEXT: f32 = 15.0;
/// The most of a field there is above or below its caret, which is centred in it and at least as
/// tall as the text's size.
const FIELD_REST: f32 = (FIELD_HEIGHT - FIELD_TEXT) / 2.0;

/// The [`page_scroll`] of a page of [`form_field`]s. As the keyboard opens, Rune keeps only the
/// caret above it, so this leaves room for the rest of the field too.
pub fn form_scroll(key: &str, column: f32, content: El, bars: Bars, p: &Palette) -> El {
    page_scroll(key, column, content, bars, p, |viewport| {
        viewport.scroll_margin(covered(bars).max(FIELD_REST))
    })
}

/// Fixed controls leave this much space beyond either bar for the shade, in points.
pub(crate) const BAR_FADE_REACH: f32 = 12.0;

/// What a device lays over a system bar `bar` points tall, at `scale` screen pixels a point, to
/// cover what [`under_bars`] does.
pub(crate) fn bar_paper(bar: f32, paper: Option<Color>, scale: f32) -> BarPaper {
    let pixels = |points: f32| (points * scale).round() as u32;
    let bar_pixels = pixels(bar);
    let level = |part: f32| (part * 255.0).round() as u8;
    let Some(paper) = paper.filter(|paper| bar_pixels > 0 && level(paper.a) > 0) else {
        return BarPaper::default();
    };
    let [r, g, b, _] = paper.alpha(1.0).premul_srgb(1.0).map(level);
    BarPaper {
        bar: bar_pixels,
        height: pixels(bar + BAR_FADE_REACH),
        color: u32::from_be_bytes([level(paper.a), r, g, b]),
    }
}

/// Keys of the paper over what scrolls under the status bar and the navigation bar.
pub const BAR_FADES: [&str; 2] = ["status-bar-fade", "navigation-bar-fade"];

/// The scroll viewport `view`, filling the rest of its page and reaching `bars` beyond it. What
/// passes under a bar fades into the page's `paper`, so that the system's icons stay readable.
/// `view` must keep its content clear of the bars at both ends.
///
/// On Android `BarPaper.java` draws the paper, over the whole app, and the elements here only say
/// where it lies. Keep the two curves in sync.
pub fn under_bars(view: El, bars: Bars, paper: Color) -> El {
    let fade = |key: &'static str, bar: f32, angle: f32| {
        let height = bar + BAR_FADE_REACH;
        let fade = rune::el()
            .key(key)
            .h(height)
            .inert()
            .a11y_hidden()
            .occludes(false);
        if cfg!(target_os = "android") {
            return fade;
        }
        let start = bar * 0.5 / height;
        let stops: [_; 16] = std::array::from_fn(|i| {
            let t = 1.0 - i as f32 / 15.0;
            let alpha = 0.78 * t * t * t * (t * (6.0 * t - 15.0) + 10.0);
            (1.0 - (1.0 - start) * t, paper.alpha(alpha))
        });
        fade.linear_gradient(angle, stops)
    };
    let [status, navigation] = BAR_FADES;
    col()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(view.pin(Some(0.0), Some(-bars.top), Some(0.0), Some(-bars.bottom)))
        .children((bars.top > 0.0).then(|| {
            fade(status, bars.top, std::f32::consts::PI).pin(
                Some(0.0),
                Some(-bars.top),
                Some(0.0),
                None,
            )
        }))
        .children((bars.bottom > 0.0).then(|| {
            fade(navigation, bars.bottom, 0.0).pin(Some(0.0), None, Some(0.0), Some(-bars.bottom))
        }))
}

/// How far in from its ends `bars` and their paper cover a viewport, at most.
fn covered(bars: Bars) -> f32 {
    match bars.top.max(bars.bottom) {
        bar if bar > 0.0 => bar + BAR_FADE_REACH,
        _ => 0.0,
    }
}

fn scroller(
    key: &str,
    column: f32,
    content: El,
    bars: Bars,
    p: &Palette,
    finish: impl FnOnce(El) -> El,
) -> El {
    let thumb = Live::new([0.0; 4]);
    let moved = thumb.clone();
    // A row, so the viewport stretches to the height this gets, or gives it its own.
    row()
        .w_full()
        .min_h(0.0)
        .shrink()
        .child(finish(
            col()
                .key(key.to_owned())
                .grow(1.0)
                .min_w(0.0)
                .items_center()
                .scroll(ScrollSpec::default())
                // What takes the focus comes to rest clear of the bars and their paper.
                .scroll_margin(covered(bars))
                .on_scroll_offset(move |at| {
                    let (top, height) = thumb_span(at, [bars.top + THUMB, bars.bottom + THUMB]);
                    let width = at.viewport[0];
                    let right = (width + width.min(column)) / 2.0;
                    moved.snap([right - 2.0 * THUMB, top, THUMB, height]);
                })
                .child(content.w_full().max_w(column)),
        ))
        .child(
            rune::el()
                .key(format!("{key}-thumb"))
                .absolute(0.0, 0.0)
                .live_rect(&thumb)
                .radius(2.0)
                .fill(p.muted.alpha(0.52))
                .a11y_hidden(),
        )
}

/// Where a dialog card rests over its scrim.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DialogPlace {
    /// Centred in the window.
    Center,
    /// Resting on the window's bottom margin.
    Bottom,
}

/// How a dialog sits on the page below it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DialogLook {
    /// Where the card rests.
    pub place: DialogPlace,
    /// Card and scrim fade as one, as the SSH dialogs do. Otherwise the card fades over the
    /// page its scrim has already dimmed.
    pub fades_with_scrim: bool,
    /// A press beside the card dismisses the dialog.
    pub closes_beside: bool,
}

/// A dialog's layers, bottom first.
pub struct Dialog {
    /// The scrim, unless it is part of `surface`.
    pub scrim: Option<El>,
    /// The modal surface holding the card.
    pub surface: El,
}

/// A modal card over a scrim. Presses beside the
/// card never reach the page. The scrim fades in while the card rises 24 points; the card is no
/// taller than the room between `insets`, so `content` holds what may need to scroll in a
/// [`scroll_view`]. The dialog holds focus while open, and Back or Escape runs `dismiss`. A Back
/// gesture sinks the card and lifts the scrim.
pub fn modal<S: 'static>(
    key: &str,
    look: DialogLook,
    content: El,
    p: &Palette,
    insets: Insets,
    travel: motion::Travel,
    dismiss: impl Fn(&mut S) + Clone + 'static,
) -> Dialog {
    let layer = |key: String| {
        col()
            .key(key)
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
    };
    let mut card = panel(p)
        .key(format!("{key}-panel"))
        .w_full()
        .max_w(420.0)
        .max_h_full()
        .min_h(0.0)
        .child(content.w_full().min_h(0.0).shrink());
    let mut surface = layer(key.to_owned());
    if look.closes_beside {
        card = card.on_background_press(|_: &mut S| {});
        surface = surface.on_background_press(dismiss.clone());
    }
    let scrim = if look.fades_with_scrim {
        surface = surface.fill(p.scrim());
        None
    } else {
        let scrim = layer(format!("{key}-scrim")).fill(p.scrim());
        Some(motion::carried(scrim, motion::fade(), travel))
    };
    let surface = surface
        .items_center()
        .pt(insets.top + theme::DIALOG_MARGIN)
        .pr(insets.right + theme::DIALOG_MARGIN)
        .pb(insets.bottom + theme::DIALOG_MARGIN)
        .pl(insets.left + theme::DIALOG_MARGIN)
        .modal(false, dismiss)
        .children(begins(Layer::Dialog, p))
        .child(motion::carried(
            card,
            // The surface already fades it.
            Transition::offset(0.0, 24.0),
            travel,
        ));
    let surface = match look.place {
        DialogPlace::Center => surface.justify_center(),
        DialogPlace::Bottom => surface.justify_end(),
    };
    Dialog {
        scrim,
        surface: motion::carried(surface, motion::fade(), travel),
    }
}

/// Whether a drawn element is at rest with about a line's height of it in view.
pub(crate) fn in_view(e: &ElementInfo) -> bool {
    in_view_between(e, [f32::MIN, f32::MAX])
}

/// [`in_view`], counting only what lies between the heights `top` and `bottom` of the window.
pub(crate) fn in_view_between(e: &ElementInfo, [top, bottom]: [f32; 2]) -> bool {
    const LINE: f32 = 13.0;
    let ([_, _, _, height], [_, y, wide, tall]) = (e.rect, e.visible);
    let tall = (y + tall).min(bottom) - y.max(top);
    !(e.exiting || e.moving || e.scrolling) && wide > 0.0 && tall > 0.0 && tall >= height.min(LINE)
}

/// Status text assistive technology announces when it changes.
pub fn announced(element: El) -> El {
    element.live_region(LiveRegion::Polite)
}

/// A row of trailing actions.
pub fn actions(children: impl IntoIterator<Item = El>) -> El {
    row().w_full().gap(8.0).justify_end().children(children)
}

/// A composer action disc: a 44-point target around a 38-point
/// disc. The primary disc is ink with a canvas arrow; the secondary one a faint tint.
pub fn composer_action<M>(
    key: &str,
    glyph: &'static Icon,
    label: &str,
    primary: bool,
    enabled: bool,
    p: &Palette,
    action: impl IntoPressHandler<M>,
) -> El {
    let face = match (primary, enabled) {
        (true, true) => p.ink,
        (true, false) => p.ink.alpha(0.08),
        (false, true) => p.ink.alpha(if p.dark { 0.10 } else { 0.07 }),
        (false, false) => Color::TRANSPARENT,
    };
    let ink = match (primary, enabled) {
        (_, false) => p.muted,
        (true, true) => p.canvas,
        (false, true) => p.secondary,
    };
    let mut disc = row()
        .size(38.0, 38.0)
        .radius(19.0)
        .fill(face)
        .center()
        // The glyph fits with its 2-point stroke inside an 18-point box.
        .child(icon(glyph, 16.0).color(ink));
    if enabled {
        disc = disc
            .hover(if primary {
                p.ink_over_canvas(0.82)
            } else {
                p.ink.alpha(if p.dark { 0.18 } else { 0.14 })
            })
            .press(if primary {
                p.ink_over_canvas(0.68)
            } else {
                p.ink.alpha(if p.dark { 0.26 } else { 0.22 })
            });
    }
    let mut target = row()
        .key(key.to_owned())
        .role("button")
        .label(label.to_owned())
        .focusable(enabled)
        .disabled(!enabled)
        .size(COMPOSER_ACTION, COMPOSER_ACTION)
        .center()
        .child(disc);
    if enabled {
        target = target.on_press(action);
    }
    target
}

/// The glass composer bubble: optional draft chips above, then the editor
/// with its trailing actions on one blurred surface. `room` is the height left for the editor.
pub fn composer_bubble(editor: El, room: f32, actions: Vec<El>, chips: Vec<El>, p: &Palette) -> El {
    // Keyed so a status line inserted above it never remounts the editor and drops its focus
    // (and the soft keyboard) mid-conversation.
    col()
        .key("composer")
        .w_full()
        .gap(CHIPS_GAP)
        .children(composer_chips(chips, f32::INFINITY).map(|(chips, _)| chips))
        .child(composer_face(editor, room, actions, p, Blur::Own))
}

/// The composer's draft chips and their height, right-aligned in one column, or nothing without
/// chips. It scrolls past three rows, or past the fewer that leave a composer in `room` points.
pub fn composer_chips(chips: Vec<El>, room: f32) -> Option<(El, f32)> {
    const STRIDE: f32 = CHIP_HEIGHT + 2.0;
    (!chips.is_empty()).then(|| {
        let most = chips.len().min(3) as f32;
        let rows = ((room - COMPOSER_HEIGHT - CHIPS_GAP) / STRIDE).floor();
        let height = rows.clamp(1.0, most) * STRIDE;
        let chips = col()
            .role("region")
            .label("Draft attachments")
            .w_full()
            .max_h(height)
            .scroll(ScrollSpec::default())
            .child(
                col()
                    .w_full()
                    .py(1.0)
                    .gap(STRIDE - CHIP_HEIGHT)
                    .items_end()
                    .children(chips),
            );
        (chips, height)
    })
}

/// Height of a draft chip.
const CHIP_HEIGHT: f32 = 26.0;
/// Distance from the draft chips to the composer.
pub const CHIPS_GAP: f32 = 6.0;
/// Height of a composer holding one line.
pub const COMPOSER_HEIGHT: f32 = 56.0;
/// What a composer adds to the height of its editor.
pub const COMPOSER_RIM: f32 = COMPOSER_HEIGHT - COMPOSER_ACTION;

/// Height of a composer action, and of its editor holding one line.
const COMPOSER_ACTION: f32 = 44.0;
/// Tallest composer editor before its text scrolls.
const COMPOSER_TEXT_MAX: f32 = 156.0;

/// Corner radius of [`composer_face`].
pub const COMPOSER_RADIUS: f32 = 28.0;

/// The composer's glass surface: the editor, which scrolls past `room` points or
/// [`COMPOSER_TEXT_MAX`], with its trailing actions.
pub fn composer_face(editor: El, room: f32, actions: Vec<El>, p: &Palette, blur: Blur) -> El {
    material(
        row().w_full().min_h(COMPOSER_HEIGHT),
        COMPOSER_RADIUS,
        p.canvas,
        Color::TRANSPARENT,
        p,
        blur,
        Taps::Stop,
    )
    .focus_within_ring(1.0, 0.0, p.glass_focus_rim(0.65))
    .pl(20.0)
    .pr(6.0)
    .py(COMPOSER_RIM / 2.0)
    .gap(4.0)
    .items_end()
    .child(composer_text(editor, room, p).grow(1.0).min_w(0.0))
    .children(actions)
}

/// What a composer editor accepts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ComposerText {
    /// Prose, with the keyboard's capitalization and corrections, over several lines.
    Message,
    /// One literal line for a terminal, wrapped over several rows and never holding a break.
    Literal,
}

/// The editor of a [`composer_face`]: one line centred in the bubble, growing with its text.
pub fn composer_editor<S: 'static>(
    edit: &TextEdit,
    key: &str,
    label: &str,
    kind: ComposerText,
    enabled: bool,
    p: &Palette,
    lens: impl for<'a> Fn(&'a mut S) -> &'a mut TextEdit + 'static,
) -> El {
    let style = sans(15.0, 400.0);
    let editor = text_input(edit, style)
        .key(key.to_owned())
        .label(label.to_owned())
        .placeholder(label.to_owned(), p.muted)
        .color(p.ink)
        .w_full()
        .min_h(COMPOSER_ACTION)
        .py((COMPOSER_ACTION - crate::fonts::sans_line(15.0)) / 2.0)
        .disabled(!enabled)
        .on_edit(lens);
    match kind {
        ComposerText::Message => editor
            .wrap_anywhere()
            .autocapitalize(Autocapitalize::Sentences)
            .autocorrect(true),
        ComposerText::Literal => editor
            .single_line()
            // A single line shrinks to its viewport, which then has nothing to scroll.
            .shrink_by(0.0)
            .wrap()
            .wrap_anywhere()
            .autocapitalize(Autocapitalize::None)
            .autocorrect(false),
    }
}

/// `editor` in a viewport of at most `room` points with its scroll thumb in the gutter beside it.
fn composer_text(editor: El, room: f32, p: &Palette) -> El {
    /// Inset of the track from the ends of the viewport.
    const INSET: f32 = 2.0;
    let track = Live::new([0.0; 4]);
    let thumb = Live::new([0.0; 4]);
    let bar = |at: &Live<[f32; 4]>, fill| {
        rune::el()
            .absolute(0.0, 0.0)
            .live_rect(at)
            .radius(2.0)
            .fill(fill)
            .a11y_hidden()
    };
    let bars = [
        bar(&track, p.ink.alpha(0.06)).key("composer-track"),
        bar(&thumb, p.muted.alpha(0.68)).key("composer-thumb"),
    ];
    let viewport = col()
        .key("composer-text")
        .grow(1.0)
        .min_w(0.0)
        .max_h(room.clamp(COMPOSER_ACTION, COMPOSER_TEXT_MAX))
        .scroll(ScrollSpec::default())
        .on_scroll_offset(move |at| {
            let left = at.viewport[0] + 1.0;
            let (top, height) = thumb_span(at, [INSET, INSET]);
            let length = if height > 0.0 {
                at.viewport[1] - 2.0 * INSET
            } else {
                0.0
            };
            track.snap([left, INSET, THUMB, length]);
            thumb.snap([left, top, THUMB, height]);
        })
        .child(editor);
    // The gutter the thumb is drawn in, and the gap before the first action.
    row().pr(6.0).child(viewport).children(bars)
}

/// A draft attachment chip with its remove cross.
pub fn draft_chip<M>(
    key: &str,
    glyph: &str,
    name: &str,
    enabled: bool,
    p: &Palette,
    remove: impl IntoPressHandler<M>,
) -> El {
    let mut cross = row()
        .key(format!("remove-{key}"))
        .role("button")
        .label(format!("Remove attachment {name}"))
        .focusable(enabled)
        .disabled(!enabled)
        .size(32.0, CHIP_HEIGHT)
        .center()
        .child(text("×").font(sans(17.0, 400.0)).color(if enabled {
            p.secondary
        } else {
            p.muted
        }));
    if enabled {
        cross = cross.on_press(remove);
    }
    let mut chip = row()
        .key(format!("chip-{key}"))
        .h(CHIP_HEIGHT)
        .max_w_full()
        .radius(CHIP_HEIGHT / 2.0)
        .fill(p.pill_tint)
        .pl(10.0)
        .gap(5.0)
        .center_y();
    if !glyph.is_empty() {
        chip = chip.child(
            text(glyph.to_owned())
                .font(mono(13.0, 400.0))
                .color(p.secondary),
        );
    }
    motion::feedback(
        chip.child(
            text(name.to_owned())
                .font(sans(13.0, 400.0))
                .color(p.secondary)
                .truncate()
                .min_w(0.0),
        )
        .child(cross),
        motion::rise(6.0),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One layer looks like the two it stands for, over anything, and with glass off.
    #[test]
    fn a_washed_face_looks_like_the_wash_over_it() {
        let over = |top: Color, under: [f32; 3]| -> [f32; 3] {
            let top = top.premul_srgb(1.0);
            std::array::from_fn(|at| top[at] + under[at] * (1.0 - top[3]))
        };
        for dark in [false, true] {
            let p = Palette::new(dark);
            let (rim, wash) = (p.glass_rim(), p.pill_tint);
            let faces = [p.card_face, p.hover, p.pressed];
            let faces = faces.into_iter().flat_map(|c| [c, p.glass_face(c)]);
            for (face, under) in faces.flat_map(|c| [(c, [0.0; 3]), (c, [0.2, 0.6, 1.0])]) {
                let one = over(washed(face, wash), under);
                let pairs = [
                    (one, over(wash, over(face, under))),
                    (
                        over(washed_rim(rim, wash), one),
                        over(wash, over(rim, over(face, under))),
                    ),
                ];
                for (one, two) in pairs {
                    let mut apart = one.iter().zip(two).map(|(one, two)| (one - two).abs());
                    assert!(apart.all(|apart| apart < 0.001), "{one:?} for {two:?}");
                }
            }
        }
    }

    #[test]
    fn bar_paper_is_measured_in_screen_pixels() {
        let paper = Some(Color::srgb(0x00fa_fbfc));
        let expected = BarPaper {
            bar: 63,
            height: 95,
            color: 0xfffa_fbfc,
        };
        assert_eq!(bar_paper(24.0, paper, 2.625), expected);
        for (bar, paper) in [(0.0, paper), (0.1, paper), (24.0, None)] {
            assert_eq!(bar_paper(bar, paper, 2.625), BarPaper::default());
        }
    }

    /// One row at least, and never more than leave room for a one-line composer.
    #[test]
    fn draft_chips_take_only_the_rows_there_is_room_for() {
        let height = |files: usize, room: f32| {
            let chips = (0..files).map(|_| row()).collect();
            composer_chips(chips, room).map(|(_, height)| height)
        };
        assert_eq!(height(0, 500.0), None);
        assert_eq!(height(1, 500.0), Some(28.0));
        assert_eq!(height(7, 500.0), Some(84.0));
        assert_eq!(height(7, 56.0 + 6.0 + 56.0), Some(56.0));
        assert_eq!(height(7, 100.0), Some(28.0));
        assert_eq!(height(7, 0.0), Some(28.0));
    }
}
