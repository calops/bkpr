//! The glass appearance preference: production's stored schema with this client's slider bounds.
//!
//! `bkpr_mobile_core::appearance` owns the file; an in-place upgrade reads what the Slint app
//! wrote. The bounds repeat the Slint `Appearance` global (`gui/ui/components/theme.slint`).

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

/// The preference of a fresh install.
pub fn defaults() -> GlassPreference {
    GlassPreference::defaults(&RANGES)
}
