//! The glass appearance preference: its stored schema and slider bounds.
//!
//! `bkpr_mobile_core::appearance` owns the file; an in-place upgrade reads what the
//! Slint releases up to v0.23.0 wrote.

pub use bkpr_mobile_core::appearance::{FILE, GlassPreference, Range, Ranges};

/// The glass sliders' ranges and defaults.
pub const RANGES: Ranges = Ranges {
    blur: Range {
        minimum: 1.0,
        maximum: 24.0,
        step: 0.5,
        default: 4.0,
    },
    tint_percent: Range {
        minimum: 40.0,
        maximum: 135.0,
        step: 5.0,
        default: 100.0,
    },
};

/// Highest effective glass tint opacity, so tuned glass never silently turns solid.
pub const TINT_CAP: f32 = 0.95;

/// What blurs the page behind glass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GlassBlur {
    /// Rune's own shader.
    #[default]
    Rune,
    /// Android, in regions of the page's surface.
    System,
    /// Android could, but has blur turned off for now, for example to save power.
    Paused,
    /// Nothing: this Android is too old, or its graphics failed to draw the glass. Glass is
    /// solid whatever the preference says.
    Unavailable,
}

impl GlassBlur {
    /// Whether glass can be drawn as glass now.
    pub fn works(self) -> bool {
        matches!(self, Self::Rune | Self::System)
    }
}

/// The preference of a fresh install.
pub fn defaults() -> GlassPreference {
    GlassPreference::defaults(&RANGES)
}
