//! The mobile palette, metrics and pace.
//!
//! Derived tokens are mixed in gamma-encoded sRGB (`f·a + (1 − f)·b`), not with Rune's
//! linear-light `Color::mix`.

use crate::appearance::{self, GlassBlur, GlassPreference, RANGES, TINT_CAP};
use bkpr_protocol::channels::{Participant, ParticipantKind};
use rune::{BackdropBlur, Color, Curve, Easing, Shadow, Spring};

/// Every colour token of one appearance.
#[derive(Clone, Copy, Debug)]
pub struct Palette {
    /// Whether this is the dark appearance.
    pub dark: bool,
    /// Primary text and strokes.
    pub ink: Color,
    /// Recessed surfaces such as the terminal well and code blocks.
    pub inset: Color,
    /// Field and glass tint base.
    pub canvas: Color,
    /// Page background.
    pub backdrop: Color,
    /// Raised card face.
    pub card_face: Color,
    /// Secondary text.
    pub secondary: Color,
    /// Muted captions.
    pub muted: Color,
    /// Hairline rules and field borders.
    pub rule: Color,
    /// Neutral pill tint.
    pub pill_tint: Color,
    /// Hovered control overlay.
    pub hover: Color,
    /// Pressed control overlay.
    pub pressed: Color,
    /// Links, focus rims and the primary accent.
    pub accent: Color,
    /// Secondary accent (primary buttons in light mode).
    pub info: Color,
    /// Success and running states.
    pub green: Color,
    /// Waiting and question states.
    pub amber: Color,
    /// Failures and destructive confirmations.
    pub error: Color,
    /// The user's glass preference: blurred translucent glass, or solid opaque surfaces.
    pub appearance: GlassPreference,
    /// What blurs the page behind glass.
    pub blur: GlassBlur,
    /// Ink, accent and canvas, for rims mixed in gamma-encoded sRGB.
    rims: (Rgb, Rgb, Rgb),
    /// Opaque modal scrim when glass is off.
    solid_scrim: Color,
    table_heading: Color,
    widget: [Rgb; 13],
}

type Rgb = [u8; 3];

const fn rgb(hex: u32) -> Rgb {
    [(hex >> 16) as u8, (hex >> 8) as u8, hex as u8]
}

/// `f` of `a` and `1 − f` of `b`, per gamma-encoded channel.
fn mix(a: Rgb, b: Rgb, f: f32) -> Rgb {
    let channel = |x: u8, y: u8| (f32::from(x) * f + f32::from(y) * (1.0 - f)).round() as u8;
    [
        channel(a[0], b[0]),
        channel(a[1], b[1]),
        channel(a[2], b[2]),
    ]
}

fn color([r, g, b]: Rgb) -> Color {
    Color::srgb_u8(r, g, b)
}

impl Palette {
    /// The palette for the system appearance and the default glass.
    pub fn new(dark: bool) -> Self {
        Self::with(dark, appearance::defaults())
    }

    /// The palette for the system appearance and the user's glass preference.
    pub fn with(dark: bool, appearance: GlassPreference) -> Self {
        Self::drawn(dark, appearance, GlassBlur::Rune)
    }

    /// The same, with what this device blurs glass with.
    pub fn drawn(dark: bool, appearance: GlassPreference, blur: GlassBlur) -> Self {
        let pick = |dark_hex, light_hex| rgb(if dark { dark_hex } else { light_hex });
        let ink = pick(0xd0d0d0, 0x444444);
        let inset = pick(0x1c1c1c, 0xeeeeee);
        let canvas = pick(0x131313, 0xfafafa);
        let card_face = if dark { mix(ink, inset, 0.045) } else { canvas };
        let accent = pick(0x5fafd7, 0x0087af);
        let backdrop = if dark { canvas } else { inset };
        let info = pick(0xd7875f, 0x005f87);
        let green = pick(0x5faf00, 0x008700);
        let amber = pick(0xd7af5f, 0x5f8700);
        let error = pick(0xff8787, 0xaf0000);
        Self {
            dark,
            ink: color(ink),
            inset: color(inset),
            canvas: color(canvas),
            backdrop: color(backdrop),
            card_face: color(card_face),
            secondary: color(mix(ink, canvas, 0.88)),
            muted: color(mix(ink, canvas, 0.74)),
            rule: color(mix(ink, canvas, 0.16)),
            pill_tint: color(ink).alpha(if dark { 0.075 } else { 0.06 }),
            hover: color(mix(ink, inset, if dark { 0.18 } else { 0.06 })),
            pressed: color(mix(ink, inset, if dark { 0.25 } else { 0.12 })),
            accent: color(accent),
            info: color(info),
            green: color(green),
            amber: color(amber),
            error: color(error),
            appearance: appearance.clamped(&RANGES),
            blur,
            rims: (ink, accent, canvas),
            table_heading: color(mix(ink, card_face, if dark { 0.12 } else { 0.06 })),
            widget: [
                card_face,
                // The pill tint of attachment cards, over the page.
                mix(ink, card_face, if dark { 0.075 } else { 0.06 }),
                ink,
                mix(ink, canvas, 0.88),
                mix(ink, canvas, 0.16),
                mix(ink, inset, if dark { 0.18 } else { 0.06 }),
                mix(ink, inset, if dark { 0.25 } else { 0.12 }),
                accent,
                green,
                amber,
                error,
                info,
                if dark { accent } else { info },
            ],
            solid_scrim: color(mix([0, 0, 0], backdrop, if dark { 0.62 } else { 0.36 })),
        }
    }

    /// The opaque colours a chat widget starts from, in the order of
    /// `bkpr_widget_client::encode_colors`.
    pub fn widget_colors(&self) -> [[u8; 3]; 13] {
        self.widget
    }

    /// Chat username ink, stable across nicknames and independent of role and harness.
    pub(crate) fn chat_agent(&self, id: &str) -> Color {
        const LIGHT: [u32; 6] = [0x93482e, 0x24634d, 0x694491, 0x805718, 0x34579a, 0x8c3d66];
        const DARK: [u32; 6] = [0xffae8b, 0x9adabf, 0xdcbafb, 0xeec47d, 0xaac6ff, 0xf3a9d2];
        let hash = id.bytes().fold(2_166_136_261_u32, |hash, byte| {
            (hash ^ u32::from(byte)).wrapping_mul(16_777_619)
        });
        let colors = if self.dark { DARK } else { LIGHT };
        Color::srgb(colors[hash as usize % colors.len()])
    }

    /// The ink of `participant`'s name wherever the chat shows it.
    pub(crate) fn chat_name(&self, participant: &Participant) -> Color {
        match participant.kind {
            ParticipantKind::User => self.chat_user().0,
            ParticipantKind::Agent => self.chat_agent(participant.id.as_ref()),
            ParticipantKind::System => self.ink,
        }
    }

    /// The human post's name, backing and outline.
    pub(crate) fn chat_user(&self) -> (Color, Color, Color) {
        let [ink, face, rim] = if self.dark {
            [0xa2d9f7, 0x273a47, 0x537287]
        } else {
            [0x155b82, 0xe9f3f9, 0xa5c1d3]
        };
        (Color::srgb(ink), Color::srgb(face), Color::srgb(rim))
    }

    /// Whether floating surfaces are blurred translucent glass rather than solid.
    pub fn glass_on(&self) -> bool {
        self.appearance.glass && self.blur.works()
    }

    /// The backdrop filter glass draws, or `None` when glass is solid (no blur pass at all).
    pub fn backdrop(&self) -> Option<BackdropBlur> {
        if !self.glass_on() {
            return None;
        }
        Some(BackdropBlur::new(self.appearance.blur))
    }

    /// Glass tint opacity over the blur (68 % dark, 73 % light), scaled by the user's
    /// tint percentage.
    pub fn glass_tint(&self) -> f32 {
        self.tint_at(self.appearance.tint_percent)
    }

    fn tint_at(&self, percent: f32) -> f32 {
        (if self.dark { 0.68 } else { 0.73 } * percent / 100.0).min(TINT_CAP)
    }

    /// The ink of primary buttons: accent in dark mode, info in light mode.
    pub fn primary(&self) -> Color {
        if self.dark { self.accent } else { self.info }
    }

    /// `tint` over a blurred backdrop: translucent, or the opaque tint
    /// itself when glass is off.
    pub fn glass_face(&self, tint: Color) -> Color {
        if self.glass_on() {
            tint.alpha(self.glass_tint())
        } else {
            tint
        }
    }

    /// Face of the default canvas-tinted glass.
    pub fn glass(&self) -> Color {
        self.glass_face(self.canvas)
    }

    /// Glass hairline rim, opaque when glass is off.
    pub fn glass_rim(&self) -> Color {
        self.rim(self.rims.0, RIM_OPACITY)
    }

    /// The accent rim of focused glass at `strength`, opaque when glass is off.
    pub fn glass_focus_rim(&self, strength: f32) -> Color {
        self.rim(self.rims.1, strength)
    }

    fn rim(&self, rim: Rgb, opacity: f32) -> Color {
        if self.glass_on() {
            color(rim).alpha(opacity)
        } else {
            color(mix(rim, self.rims.2, opacity))
        }
    }

    /// Drop shadow around a floating surface. The translucent face casts it, so it is
    /// as much weaker as the face is transparent. A solid face casts that of the default tint.
    pub fn glass_shadow(&self) -> Shadow {
        let tint = if self.glass_on() {
            self.glass_tint()
        } else {
            self.tint_at(RANGES.tint_percent.default)
        };
        Shadow {
            y: 3.0,
            blur: 9.0,
            color: Color::BLACK.alpha(if self.dark { 0.44 } else { 0.15 } * tint),
            ..Shadow::default()
        }
    }

    /// Terminal background as packed sRGB: the inset colour.
    pub fn terminal_paper(&self) -> u32 {
        ansi16(self.dark)[0]
    }

    /// The ink as packed sRGB: the caret of an application that does not colour its own.
    pub fn terminal_ink(&self) -> u32 {
        let [r, g, b] = self.rims.0;
        u32::from_be_bytes([0, r, g, b])
    }

    /// Ink mixed over the canvas at `strength`, opaque.
    pub fn ink_over_canvas(&self, strength: f32) -> Color {
        color(mix(self.rims.0, self.rims.2, strength))
    }

    /// Face and rim of inline code.
    pub fn code_chip(&self) -> (Color, Color) {
        let gray = |level: u32| Color::srgb(level * 0x01_01_01);
        let rim = if self.dark {
            gray(0xAA).alpha(0.345)
        } else {
            gray(0x80).alpha(0.22)
        };
        (gray(0x80).alpha(0.11), rim)
    }

    /// Heading cells of a Markdown table.
    pub fn table_heading(&self) -> Color {
        self.table_heading
    }

    /// The toast capsule face: near-opaque ink, fully opaque when glass is off.
    pub fn toast_face(&self) -> Color {
        self.ink.alpha(if self.glass_on() { 0.94 } else { 1.0 })
    }

    /// Card drop shadow.
    pub fn card_shadow(&self) -> Color {
        Color::BLACK.alpha(if self.dark { 0.72 } else { 0.23 })
    }

    /// Card hairline border.
    pub fn card_border(&self) -> Color {
        self.ink.alpha(if self.dark { 0.13 } else { 0.07 })
    }

    /// Modal scrim: translucent black with glass, an opaque dimmed backdrop without.
    pub fn scrim(&self) -> Color {
        if self.glass_on() {
            Color::BLACK.alpha(if self.dark { 0.62 } else { 0.36 })
        } else {
            self.solid_scrim
        }
    }
}

/// Size of message text.
pub const BODY_SIZE: f32 = 15.0;
/// Card corner radius.
pub const CARD_RADIUS: f32 = 9.0;
/// Field and code tile radius.
pub const TILE_RADIUS: f32 = 4.0;
/// Inset of the pinned back button from the safe area.
pub const BACK_INSET: f32 = 14.0;
/// Back button diameter.
pub const BACK_SIZE: f32 = 44.0;
/// Glass icon button height.
pub const GLASS_HEIGHT: f32 = 48.0;
/// Radius of a one-line status capsule (half its height).
pub const CAPSULE_RADIUS: f32 = 16.0;
/// Opacity of a resting glass rim.
const RIM_OPACITY: f32 = 0.20;
/// Side margin of dialogs and other surfaces floating over a page.
pub const DIALOG_MARGIN: f32 = 14.0;

/// Page gutter for a content area `width` points wide.
pub fn gutter(width: f32) -> f32 {
    if width < 345.0 { 14.0 } else { 18.0 }
}

/// The easing of every animation.
pub const CURVE: Easing = Easing::cubic(
    CURVE_POINTS[0][0],
    CURVE_POINTS[0][1],
    CURVE_POINTS[1][0],
    CURVE_POINTS[1][1],
);
/// The inner control points of [`CURVE`].
pub const CURVE_POINTS: [[f32; 2]; 2] = [[0.22, 0.80], [0.18, 1.0]];
/// 240 ms: controls, presence and reveals inside a page.
pub const FEEDBACK: Curve = Curve::tween(0.24, CURVE);
/// 300 ms: pages, dialogs, menus and card reveals. `BarPaper.java` changes with them, so keep its
/// duration and curve the same.
pub const NAVIGATION: Curve = Curve::tween(NAVIGATION_SECONDS, CURVE);
/// Length of [`NAVIGATION`].
pub const NAVIGATION_SECONDS: f32 = 0.30;
/// The spring colour changes ride (Rune animates colours on springs): settles in about
/// `Theme.feedback`, without overshoot.
pub const FEEDBACK_SPRING: Spring = Spring::new(0.24, 0.0);

/// Terminal ANSI-16 palette as packed sRGB.
pub fn ansi16(dark: bool) -> [u32; 16] {
    if dark {
        [
            0x1c1c1c, 0xaf005f, 0x5faf00, 0xd7af5f, 0x5fafd7, 0x808080, 0xd7875f, 0xd0d0d0,
            0x585858, 0x5faf5f, 0xafd700, 0xaf87d7, 0xffaf00, 0xff5faf, 0x00afaf, 0x5f8787,
        ]
    } else {
        [
            0xeeeeee, 0xaf0000, 0x008700, 0x5f8700, 0x0087af, 0x878787, 0x005f87, 0x444444,
            0xbcbcbc, 0xd70000, 0xd70087, 0x8700af, 0xd75f00, 0xd75f00, 0x005faf, 0x005f87,
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixes_are_gamma_encoded() {
        assert_eq!(mix(rgb(0xffffff), rgb(0x000000), 0.25), [64, 64, 64]);
        assert_eq!(mix(rgb(0x444444), rgb(0xfafafa), 1.0), rgb(0x444444));
    }
}
