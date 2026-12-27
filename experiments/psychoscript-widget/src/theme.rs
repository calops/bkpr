//! The colors a widget starts from, which the client takes from its own theme.
//!
//! Scripts use them by name. What a script leaves out, such as the color of a text, comes
//! from here too, and its own colors stay as they are.
use rune::{Color, Env};
use rune_kit_core::{Kit, PaletteSeed};
use rune_psychoscript::{NodeArgs, Palette};
use std::rc::Rc;

/// What the client sends, in this order.
pub const NAMES: [&str; 13] = [
    "bg",
    "card",
    "text",
    "text-secondary",
    "separator",
    "hover",
    "press",
    "accent",
    "success",
    "warning",
    "error",
    "accent-2",
    "info",
];
/// For a client that doesn't know its colors.
const DARK: &str = "18181b1f1f23fafafaa1a1aa3f3f4627272a3f3f4660a5fa34d399fbbf24f87171a78bfa22d3ee";
const SERIES: [&str; 6] = ["accent", "success", "warning", "error", "accent-2", "info"];
/// Stand in for theme colors that look alike, on dark and on light backgrounds.
const SPARE: [[&str; 6]; 2] = [
    [
        "#60a5fa", "#34d399", "#fbbf24", "#f87171", "#a78bfa", "#22d3ee",
    ],
    [
        "#2563eb", "#16a34a", "#d97706", "#dc2626", "#7c3aed", "#0891b2",
    ],
];
/// Colors closer than this in OKLab can't be told apart in a legend.
const ALIKE: f32 = 0.08;

/// One color for each of [`NAMES`].
#[derive(Clone, Copy)]
pub struct Theme([Color; NAMES.len()]);

impl Default for Theme {
    fn default() -> Self {
        Self::parse(DARK).expect("one color for each name")
    }
}

impl Theme {
    /// Read `RRGGBB` for each of [`NAMES`], without anything in between.
    pub fn parse(text: &str) -> Option<Self> {
        if text.len() != NAMES.len() * 6 || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        let mut colors = [Color::TRANSPARENT; NAMES.len()];
        for (index, color) in colors.iter_mut().enumerate() {
            *color = rune::hex(&format!("#{}", &text[index * 6..][..6]))?;
        }
        Some(Self(colors))
    }

    fn get(&self, name: &str) -> Option<Color> {
        let name = match name {
            // Rune's own names for parts that the client doesn't tell apart.
            "card-border" => "separator",
            "control-off" | "control-track" => "hover",
            "indicator" | "selected" => "press",
            name => name,
        };
        let index = NAMES.iter().position(|known| *known == name)?;
        Some(self.0[index])
    }

    pub(crate) fn env(&self) -> Env {
        let light = |name| self.get(name).expect("a known name").luminance();
        Env::new(light("text") > light("bg"), 1.0)
    }

    pub(crate) fn palette(self) -> Palette {
        Rc::new(move |name, _| self.get(name))
    }
}

/// A theme color that every theme has.
pub(crate) fn named(args: &NodeArgs, name: &str) -> Color {
    args.palette(name).expect("a known name")
}

/// A color as scripts write it: `"#22c55e"` or a theme color's name.
pub(crate) fn color(args: &NodeArgs, text: &str) -> Result<Color, String> {
    args.palette(text)
        .or_else(|| rune::hex(text))
        .ok_or_else(|| format!("{text:?} isn't a color like \"#22c55e\" or \"accent\""))
}

fn apart(a: Color, b: Color) -> bool {
    let (a, b) = (a.to_oklab(), b.to_oklab());
    (0..3).map(|part| (a[part] - b[part]).powi(2)).sum::<f32>() >= ALIKE * ALIKE
}

/// The colors of series without their own: the theme's, except those that look like the
/// background or an earlier one. A terminal that reports only its text and background
/// colors leaves all of them equal to the text.
fn distinct(args: &NodeArgs) -> Vec<Color> {
    let bg = named(args, "bg");
    let spare =
        SPARE[usize::from(!args.dark())].map(|color| rune::hex(color).expect("a valid color"));
    let mut chosen: Vec<Color> = Vec::with_capacity(SERIES.len());
    for color in SERIES
        .map(|name| named(args, name))
        .into_iter()
        .chain(spare)
    {
        if chosen.len() < SERIES.len()
            && apart(color, bg)
            && chosen.iter().all(|earlier| apart(color, *earlier))
        {
            chosen.push(color);
        }
    }
    chosen
}

/// The color of a series without its own. Past the distinct ones, they are mixed with the
/// text's, or the background's where that changes nothing.
pub(crate) fn series(args: &NodeArgs, index: usize) -> Color {
    let colors = distinct(args);
    let Some(&base) = colors.get(index % colors.len().max(1)) else {
        return named(args, "text");
    };
    if (index / colors.len()).is_multiple_of(2) {
        return base;
    }
    let text = named(args, "text");
    let other = if apart(base, text) {
        text
    } else {
        named(args, "bg")
    };
    let (base, other) = (base.to_oklab(), other.to_oklab());
    Color::from_oklab(std::array::from_fn(|part| (base[part] + other[part]) / 2.0))
}

pub(crate) fn kit(args: &NodeArgs) -> Kit {
    Kit::from_palette(PaletteSeed {
        bg: named(args, "bg"),
        fg: named(args, "text"),
        accent: named(args, "accent"),
    })
}

pub(crate) fn diagram(args: &NodeArgs) -> rune_mermaid::DiagramStyle {
    let text = named(args, "text");
    let note = named(args, "warning");
    let mut style = rune_mermaid::DiagramStyle::neutral(args.dark());
    style.text = text;
    style.muted = named(args, "text-secondary");
    style.surface = named(args, "bg");
    style.surface_border = named(args, "separator");
    style.node_fill = named(args, "card");
    style.node_border = named(args, "separator");
    style.line = text.alpha(0.5);
    style.cluster_fill = text.alpha(0.035);
    style.note_fill = note.alpha(0.15);
    style.note_border = note.alpha(0.5);
    style
}
