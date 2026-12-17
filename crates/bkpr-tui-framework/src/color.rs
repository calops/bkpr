//! Allocation-free, perceptually normalized sRGB color families.
//!
//! Resolve colors when the source palette changes and cache the resulting bytes;
//! frame rendering should only read the resolved variants.

use palette::{
    FromColor, LinLuma, Okhsl, Okhsv, Oklab, Oklch, Srgb, color_difference::Wcag21RelativeContrast,
    white_point::D65,
};

type Luminance = LinLuma<D65, f64>;

/// A fixed perceptual tone or the most colorful readable tone at the source hue.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tone {
    target: Target,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Target {
    Fixed {
        lightness: f32,
        saturation: f32,
    },
    Vivid {
        background: Luminance,
        minimum_contrast: f64,
    },
}

impl Tone {
    /// Creates an Okhsl target, with both components in the inclusive unit range.
    ///
    /// # Panics
    ///
    /// Panics if either component is non-finite or outside `0.0..=1.0`.
    pub fn new(lightness: f32, saturation: f32) -> Self {
        assert!(
            lightness.is_finite() && (0.0..=1.0).contains(&lightness),
            "tone lightness must be finite and in 0.0..=1.0"
        );
        assert!(
            saturation.is_finite() && (0.0..=1.0).contains(&saturation),
            "tone saturation must be finite and in 0.0..=1.0"
        );
        Self {
            target: Target::Fixed {
                lightness,
                saturation,
            },
        }
    }

    /// Maximizes in-gamut Oklch chroma at the source hue while meeting a WCAG
    /// contrast ratio against `background`, including final RGB quantization.
    ///
    /// Neutral sources use the highest-contrast neutral. Resolution is bounded
    /// and allocation-free; cache its result rather than resolving per frame.
    ///
    /// # Panics
    ///
    /// Panics if the ratio is non-finite, below one, or unattainable against
    /// `background` even with black or white.
    pub fn vivid(background: [u8; 3], minimum_contrast: f64) -> Self {
        let background = luminance(background);
        let maximum = luminance([0; 3])
            .relative_contrast(background)
            .max(luminance([255; 3]).relative_contrast(background));
        assert!(
            minimum_contrast.is_finite() && (1.0..=maximum).contains(&minimum_contrast),
            "tone contrast must be finite, at least one, and achievable"
        );
        Self {
            target: Target::Vivid {
                background,
                minimum_contrast,
            },
        }
    }

    fn resolve(self, source: Okhsl<f64>, achromatic: bool) -> [u8; 3] {
        match self.target {
            Target::Fixed {
                lightness,
                saturation,
            } => rgb_at(
                source,
                if achromatic {
                    0.0
                } else {
                    f64::from(saturation)
                },
                f64::from(lightness),
            ),
            Target::Vivid {
                background,
                minimum_contrast,
            } => vivid(source, achromatic, background, minimum_contrast),
        }
    }
}

pub(crate) fn luminance(rgb: [u8; 3]) -> Luminance {
    Srgb::from(rgb).into_format::<f64>().relative_luminance()
}

const TEXT_CONTRAST_FLOOR: f64 = 4.5;

/// Keep readable raw ink; otherwise resolve its hue at 4.5:1 against this face.
pub(crate) fn readable_ink(source: [u8; 3], background: [u8; 3]) -> [u8; 3] {
    let background = luminance(background);
    if luminance(source).relative_contrast(background) >= TEXT_CONTRAST_FLOOR {
        return source;
    }
    let hue = Okhsl::from_color(Srgb::from(source).into_format::<f64>());
    vivid(hue, is_achromatic(source), background, TEXT_CONTRAST_FLOOR)
}

/// Preferred lightness direction for an inferred color shift.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ShiftDirection {
    /// Increase Okhsl lightness.
    Lighter,
    /// Decrease Okhsl lightness.
    Darker,
}

impl ShiftDirection {
    /// Returns the opposite lightness direction.
    pub fn opposite(self) -> Self {
        match self {
            Self::Lighter => Self::Darker,
            Self::Darker => Self::Lighter,
        }
    }
}

/// Perceptual source for candidate generation: either the base hue/saturation or
/// an accent-derived tint, without quantizing the source before shifting lightness.
#[derive(Clone, Copy)]
struct FaceSource {
    source: Okhsl<f64>,
    saturation: f64,
    lightness: f64,
}

impl FaceSource {
    fn new(base: [u8; 3], tint: Option<[u8; 3]>) -> Self {
        if let Some(accent) = tint {
            let base = Okhsl::from_color(Srgb::from(base).into_format::<f64>());
            let accent = Okhsl::from_color(Srgb::from(accent).into_format::<f64>());
            return Self {
                source: accent,
                saturation: accent.saturation * 0.75,
                lightness: base.lightness,
            };
        }
        let source = Okhsl::from_color(Srgb::from(base).into_format::<f64>());
        Self {
            source,
            saturation: if is_achromatic(base) {
                0.0
            } else {
                source.saturation
            },
            lightness: source.lightness,
        }
    }

    fn candidate(self, direction: ShiftDirection, amount: f32) -> [u8; 3] {
        let lightness = match direction {
            ShiftDirection::Lighter => (self.lightness + f64::from(amount)).min(1.0),
            ShiftDirection::Darker => (self.lightness - f64::from(amount)).max(0.0),
        };
        rgb_at(self.source, self.saturation, lightness)
    }
}

fn is_achromatic([r, g, b]: [u8; 3]) -> bool {
    r == g && g == b
}

/// Caps an sRGB color's Okhsl saturation before quantizing back to sRGB.
///
/// Okhsl hue and lightness are preserved before quantization; the returned
/// 8-bit channels may round. Use this before deriving a subtle neighbouring face
/// from a near-white or near-black chromatic fill, where preserving relative
/// saturation would amplify its tint instead of keeping the face muted.
///
/// # Panics
///
/// Panics if `maximum_saturation` is non-finite or outside `0.0..=1.0`.
pub(crate) fn muted(rgb: [u8; 3], maximum_saturation: f32) -> [u8; 3] {
    assert!(
        maximum_saturation.is_finite() && (0.0..=1.0).contains(&maximum_saturation),
        "muted saturation must be finite and in 0.0..=1.0"
    );
    if is_achromatic(rgb) {
        return rgb;
    }
    let source = Okhsl::from_color(Srgb::from(rgb).into_format::<f64>());
    rgb_at(
        source,
        source.saturation.min(f64::from(maximum_saturation)),
        source.lightness,
    )
}

/// Named policy for an inferred UI face.
///
/// Intents own the preferred direction, visibility floor, strength ceiling and
/// hue treatment. Callers pass a base colour and the actual adjacent surfaces the
/// face must stay distinct from; caller/pane colours never use an intent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Intent {
    /// A chrome surface or fill neighbouring an existing surface and its ink.
    SurfaceNeighbour,
    /// A subtle separator between two identical or adjacent fills.
    Divider,
    /// The workspace chat list fill next to its parent band.
    ChatFill,
    /// The chat composer fill next to the list and parent band.
    ChatComposer,
    /// A muted non-text chrome face.
    MutedFace,
    /// Deemphasized text ink.
    MutedInk,
    /// Border/separator ink.
    BorderInk,
    /// Heading/title ink.
    TitleInk,
    /// Colored accent ink.
    AccentInk,
    /// Adjust low-contrast text ink toward 4.5:1 without increasing its saturation.
    ReadableInk,
    /// Focus outline ink.
    FocusedInk,
    /// Inactive tree-guide ink.
    GuideInk,
    /// Pointer-hover face.
    HoverFace,
    /// Selection face.
    SelectedFace,
}

#[derive(Clone, Copy)]
enum DirectionPolicy {
    TowardLast,
    AwayFromLast,
    ContrastIncreasing,
}

/// Metric used by an intent's visibility floor and strength ceiling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Metric {
    /// WCAG relative contrast, for text ink legibility.
    Contrast,
    /// Euclidean OkLab distance (ΔE), for inferred surface/border separation.
    OkLab,
}

impl Metric {
    /// Measures this metric between two sRGB colours.
    pub fn measure(self, left: [u8; 3], right: [u8; 3]) -> f64 {
        match self {
            Self::Contrast => luminance(left).relative_contrast(luminance(right)),
            Self::OkLab => {
                let left = Oklab::from_color(Srgb::from(left).into_format::<f64>());
                let right = Oklab::from_color(Srgb::from(right).into_format::<f64>());
                ((left.l - right.l).powi(2)
                    + (left.a - right.a).powi(2)
                    + (left.b - right.b).powi(2))
                .sqrt()
            }
        }
    }
}

struct Policy {
    direction: DirectionPolicy,
    metric: Metric,
    minimum: f64,
    maximum: f64,
    mute: bool,
    max_delta: Option<u8>,
}

impl Intent {
    fn policy(self) -> Policy {
        let (direction, metric, minimum, maximum, mute, max_delta) = match self {
            Self::SurfaceNeighbour => (
                DirectionPolicy::AwayFromLast,
                Metric::OkLab,
                0.030,
                0.100,
                false,
                None,
            ),
            Self::Divider => (
                DirectionPolicy::ContrastIncreasing,
                Metric::OkLab,
                0.040,
                0.120,
                true,
                Some(32),
            ),
            Self::ChatFill => (
                DirectionPolicy::ContrastIncreasing,
                Metric::OkLab,
                0.040,
                0.100,
                true,
                None,
            ),
            Self::ChatComposer => (
                DirectionPolicy::ContrastIncreasing,
                Metric::OkLab,
                0.030,
                0.080,
                true,
                None,
            ),
            Self::MutedFace => (
                DirectionPolicy::TowardLast,
                Metric::OkLab,
                0.035,
                0.130,
                true,
                None,
            ),
            Self::MutedInk => (
                DirectionPolicy::TowardLast,
                Metric::Contrast,
                2.0,
                10.0,
                false,
                None,
            ),
            Self::BorderInk => (
                DirectionPolicy::TowardLast,
                Metric::OkLab,
                0.050,
                0.180,
                false,
                None,
            ),
            Self::TitleInk => (
                DirectionPolicy::TowardLast,
                Metric::Contrast,
                3.5,
                18.0,
                false,
                None,
            ),
            Self::AccentInk => (
                DirectionPolicy::TowardLast,
                Metric::Contrast,
                1.6,
                8.0,
                false,
                None,
            ),
            Self::ReadableInk => (
                DirectionPolicy::AwayFromLast,
                Metric::Contrast,
                TEXT_CONTRAST_FLOOR,
                21.0,
                false,
                None,
            ),
            Self::FocusedInk => (
                DirectionPolicy::TowardLast,
                Metric::OkLab,
                0.040,
                0.400,
                false,
                None,
            ),
            Self::GuideInk => (
                DirectionPolicy::TowardLast,
                Metric::OkLab,
                0.040,
                0.140,
                false,
                None,
            ),
            Self::HoverFace => (
                DirectionPolicy::TowardLast,
                Metric::OkLab,
                0.040,
                0.120,
                true,
                None,
            ),
            Self::SelectedFace => (
                DirectionPolicy::TowardLast,
                Metric::OkLab,
                0.060,
                0.180,
                true,
                None,
            ),
        };
        Policy {
            direction,
            metric,
            minimum,
            maximum,
            mute,
            max_delta,
        }
    }

    /// Inclusive visibility floor and strength ceiling in [`Intent::metric`] units.
    ///
    /// The floor must be reached against every supplied reference. The ceiling
    /// applies to `references[0]`, the actual face/surface being separated. The
    /// units are WCAG contrast for text-ink intents and OkLab ΔE for inferred
    /// surface/border intents. Reference order also determines direction for
    /// intents that move toward or away from the last reference.
    pub fn bounds(self) -> (f64, f64) {
        let policy = self.policy();
        (policy.minimum, policy.maximum)
    }

    /// Metric in which [`Intent::bounds`] are expressed.
    pub fn metric(self) -> Metric {
        self.policy().metric
    }

    /// Resolves this intent from a base and the actual adjacent surfaces it must
    /// remain distinct from. The first reference is the face being separated; every
    /// reference contributes to the visibility floor. Resolution returns the closest
    /// candidate when no quantized result reaches both bounds, and `None` when RGB
    /// evidence is missing. Explicit caller/pane colours must not use intents.
    pub fn resolve(self, base: Option<[u8; 3]>, references: Option<&[[u8; 3]]>) -> Option<[u8; 3]> {
        self.resolve_with_tint(base, references, None)
    }

    /// Resolves a tint-carrying face with an optional accent hue source.
    ///
    /// `ChatComposer` uses `resolve_tinted` to keep the accent hue and a fraction of
    /// its saturation while still meeting the same perceptual floor and ceiling. The
    /// tint is an initial target subject to quantization and the closest-candidate
    /// fallback, so extreme bases or references may still return an untinted result.
    /// Other intents ignore the tint source.
    pub fn resolve_tinted(
        self,
        base: Option<[u8; 3]>,
        references: Option<&[[u8; 3]]>,
        tint: Option<[u8; 3]>,
    ) -> Option<[u8; 3]> {
        self.resolve_with_tint(base, references, tint)
    }

    fn resolve_with_tint(
        self,
        base: Option<[u8; 3]>,
        references: Option<&[[u8; 3]]>,
        tint: Option<[u8; 3]>,
    ) -> Option<[u8; 3]> {
        let (base, references) = (base?, references?);
        if references.is_empty() {
            return None;
        }
        let policy = self.policy();
        let tint = tint.filter(|_| self == Self::ChatComposer);
        let source = FaceSource::new(
            if tint.is_none() && policy.mute {
                let muted = muted(base, 0.15);
                if muted.into_iter().zip(base).all(|(a, b)| a.abs_diff(b) <= 4) {
                    muted
                } else {
                    base
                }
            } else {
                base
            },
            tint,
        );
        let preferred = match policy.direction {
            DirectionPolicy::TowardLast => direction_toward(base, *references.last().unwrap()),
            DirectionPolicy::AwayFromLast => {
                direction_toward(base, *references.last().unwrap()).opposite()
            }
            DirectionPolicy::ContrastIncreasing => {
                let base_luminance = luminance(base);
                if base_luminance.relative_contrast(luminance([0; 3]))
                    >= base_luminance.relative_contrast(luminance([255; 3]))
                {
                    ShiftDirection::Darker
                } else {
                    ShiftDirection::Lighter
                }
            }
        };
        let start = source.candidate(ShiftDirection::Darker, 0.0);
        let mut best = start;
        let mut best_distance = f64::INFINITY;
        let consider = |candidate: [u8; 3], best: &mut [u8; 3], best_distance: &mut f64| {
            if let Some(max_delta) = policy.max_delta {
                let delta = candidate
                    .into_iter()
                    .zip(base)
                    .map(|(a, b)| a.abs_diff(b))
                    .max()
                    .unwrap();
                if delta > max_delta {
                    return false;
                }
            }
            let floor = references
                .iter()
                .map(|&reference| policy.metric.measure(candidate, reference))
                .fold(f64::INFINITY, f64::min);
            let ceiling = policy.metric.measure(candidate, references[0]);
            let distance = (policy.minimum - floor)
                .max(ceiling - policy.maximum)
                .max(0.0);
            if distance < *best_distance {
                *best = candidate;
                *best_distance = distance;
            }
            distance == 0.0
        };
        let search = |steps: u32, best: &mut [u8; 3], best_distance: &mut f64| {
            for direction in [preferred, preferred.opposite()] {
                let mut previous = None;
                for step in 1..=steps {
                    let candidate = source.candidate(direction, step as f32 / steps as f32);
                    if previous == Some(candidate) {
                        break;
                    }
                    previous = Some(candidate);
                    if consider(candidate, best, best_distance) {
                        return;
                    }
                }
            }
        };
        search(100, &mut best, &mut best_distance);
        if best_distance > 0.0 {
            search(400, &mut best, &mut best_distance);
        }
        if best_distance > 0.0 {
            for step in 1..=100 {
                let weight = f64::from(step) / 100.0;
                let candidate = mix(start, references[0], weight);
                if consider(candidate, &mut best, &mut best_distance) {
                    break;
                }
            }
        }
        Some(best)
    }
}

fn mix(left: [u8; 3], right: [u8; 3], weight: f64) -> [u8; 3] {
    std::array::from_fn(|index| {
        (f64::from(left[index]) * (1.0 - weight) + f64::from(right[index]) * weight)
            .round()
            .clamp(0.0, 255.0) as u8
    })
}

fn direction_toward(base: [u8; 3], anchor: [u8; 3]) -> ShiftDirection {
    let black = luminance([0; 3]);
    if luminance(anchor).relative_contrast(black) > luminance(base).relative_contrast(black) {
        ShiftDirection::Lighter
    } else {
        ShiftDirection::Darker
    }
}

fn rgb_at(source: Okhsl<f64>, saturation: f64, lightness: f64) -> [u8; 3] {
    Srgb::from_color(Okhsl::new(source.hue, saturation, lightness))
        .into_format::<u8>()
        .into()
}

fn chroma(rgb: [u8; 3]) -> f64 {
    Oklch::from_color(Srgb::from(rgb).into_format::<f64>()).chroma
}

fn vivid(
    source: Okhsl<f64>,
    achromatic: bool,
    background: Luminance,
    minimum_contrast: f64,
) -> [u8; 3] {
    let endpoints = [[0; 3], [255; 3]];
    let mut best = if luminance(endpoints[0]).relative_contrast(background)
        >= luminance(endpoints[1]).relative_contrast(background)
    {
        endpoints[0]
    } else {
        endpoints[1]
    };
    if achromatic {
        return best;
    }
    let cusp = Okhsl::from_color(Okhsv::new(source.hue, 1.0_f64, 1.0));
    let peak = rgb_at(source, 1.0, cusp.lightness);
    if luminance(peak).relative_contrast(background) >= minimum_contrast {
        return peak;
    }
    let mut best_chroma = chroma(best);
    for (endpoint, lightness) in endpoints.into_iter().zip([0.0, 1.0]) {
        if luminance(endpoint).relative_contrast(background) < minimum_contrast {
            continue;
        }
        let mut feasible = lightness;
        let mut infeasible = cusp.lightness;
        let mut candidate = endpoint;
        for _ in 0..20 {
            let middle = (feasible + infeasible) * 0.5;
            let rgb = rgb_at(source, 1.0, middle);
            if luminance(rgb).relative_contrast(background) >= minimum_contrast {
                feasible = middle;
                candidate = rgb;
            } else {
                infeasible = middle;
            }
        }
        let candidate_chroma = chroma(candidate);
        if candidate_chroma > best_chroma {
            best = candidate;
            best_chroma = candidate_chroma;
        }
    }
    best
}

/// Application-selected targets for the two perceptually normalized variants.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ColorTones {
    /// Target used for the bright variant; no ordering of targets is enforced.
    pub bright: Tone,
    /// Target used for the muted variant; no ordering of targets is enforced.
    pub muted: Tone,
}

impl ColorTones {
    /// Resolves bounded sRGB variants using gamut-aware perceptual Okhsl.
    ///
    /// Both variants retain the source hue and apply the selected tone policy.
    /// Achromatic sources (equal RGB channels, including black and white) remain
    /// neutral. The base bytes are preserved exactly.
    ///
    /// This allocates nothing, but performs color conversions: cache the result
    /// when the source palette changes rather than resolving on every frame.
    pub fn resolve(self, rgb: [u8; 3]) -> ColorVariants {
        let source = Okhsl::from_color(Srgb::from(rgb).into_format::<f64>());
        let achromatic = is_achromatic(rgb);
        ColorVariants {
            base: rgb,
            bright: self.bright.resolve(source, achromatic),
            muted: self.muted.resolve(source, achromatic),
        }
    }
}

/// Cached sRGB bytes for a source color and its normalized perceptual variants.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ColorVariants {
    base: [u8; 3],
    bright: [u8; 3],
    muted: [u8; 3],
}

impl ColorVariants {
    /// Returns the unchanged source sRGB bytes.
    pub fn base(&self) -> [u8; 3] {
        self.base
    }

    /// Returns sRGB bytes normalized to the caller's bright Okhsl target.
    pub fn bright(&self) -> [u8; 3] {
        self.bright
    }

    /// Returns sRGB bytes normalized to the caller's muted Okhsl target.
    pub fn muted(&self) -> [u8; 3] {
        self.muted
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn perceptual(rgb: [u8; 3]) -> Okhsl<f64> {
        Okhsl::from_color(Srgb::from(rgb).into_format::<f64>())
    }

    fn rgb(hue: f64, saturation: f64, lightness: f64) -> [u8; 3] {
        Srgb::from_color(Okhsl::new(hue, saturation, lightness))
            .into_format::<u8>()
            .into()
    }

    fn assert_target(rgb: [u8; 3], lightness: f64, saturation: f64) {
        let actual = perceptual(rgb);
        assert!(
            (actual.lightness - lightness).abs() < 0.015,
            "unexpected lightness for {rgb:?}: {actual:?}"
        );
        assert!(
            (actual.saturation - saturation).abs() < 0.025,
            "unexpected saturation for {rgb:?}: {actual:?}"
        );
    }

    #[test]
    fn dark_and_pale_sources_normalize_to_the_same_family() {
        let tones = ColorTones {
            bright: Tone::new(0.72, 0.9),
            muted: Tone::new(0.45, 0.5),
        };
        for hue in [30.0, 145.0, 265.0] {
            let dark = tones.resolve(rgb(hue, 1.0, 0.2));
            let pale = tones.resolve(rgb(hue, 0.4, 0.85));
            for (dark_rgb, pale_rgb, lightness, saturation) in [
                (dark.bright(), pale.bright(), 0.72, 0.9),
                (dark.muted(), pale.muted(), 0.45, 0.5),
            ] {
                assert_target(dark_rgb, lightness, saturation);
                assert_target(pale_rgb, lightness, saturation);
                for (dark_channel, pale_channel) in dark_rgb.into_iter().zip(pale_rgb) {
                    assert!(dark_channel.abs_diff(pale_channel) <= 5);
                }
            }
        }
    }

    #[test]
    fn saturated_gamut_edges_keep_their_perceptual_hues() {
        let tones = ColorTones {
            bright: Tone::new(0.7, 0.98),
            muted: Tone::new(0.45, 0.8),
        };
        for source in [
            [255, 0, 0],
            [0, 255, 0],
            [0, 0, 255],
            [255, 255, 0],
            [0, 255, 255],
            [255, 0, 255],
        ] {
            let variants = tones.resolve(source);
            assert_eq!(variants.base(), source);
            for (result, lightness, saturation) in [
                (variants.bright(), 0.7, 0.98),
                (variants.muted(), 0.45, 0.8),
            ] {
                assert_target(result, lightness, saturation);
                let delta = (perceptual(result).hue - perceptual(source).hue)
                    .into_degrees()
                    .abs();
                assert!(delta < 2.0, "hue changed for {source:?}: {result:?}");
            }
        }
    }

    #[test]
    fn achromatic_sources_remain_neutral_including_black_and_white() {
        let tones = ColorTones {
            bright: Tone::new(0.8, 1.0),
            muted: Tone::new(0.35, 0.9),
        };
        let expected = tones.resolve([128; 3]);
        for channel in 0..=255 {
            let variants = tones.resolve([channel; 3]);
            assert_eq!(variants.base(), [channel; 3]);
            assert_eq!(variants.bright(), expected.bright());
            assert_eq!(variants.muted(), expected.muted());
            for result in [variants.bright(), variants.muted()] {
                assert_eq!(result[0], result[1]);
                assert_eq!(result[1], result[2]);
            }
        }
        assert!(expected.bright()[0] > expected.muted()[0]);
        assert!(expected.muted()[0] > 0);
        assert!(expected.bright()[0] < 255);
    }

    #[test]
    fn unit_endpoints_produce_black_white_and_neutral_targets() {
        let endpoints = ColorTones {
            bright: Tone::new(1.0, 1.0),
            muted: Tone::new(0.0, 1.0),
        };
        let neutral = ColorTones {
            bright: Tone::new(0.65, 0.0),
            muted: Tone::new(0.3, 0.0),
        };
        for source in [[255, 0, 0], [0, 255, 0], [0, 0, 255], [17, 128, 243]] {
            let variants = endpoints.resolve(source);
            assert_eq!(variants.bright(), [255; 3]);
            assert_eq!(variants.muted(), [0; 3]);
            let variants = neutral.resolve(source);
            for result in [variants.bright(), variants.muted()] {
                assert_eq!(result[0], result[1]);
                assert_eq!(result[1], result[2]);
                assert!(result[0] > 0 && result[0] < 255);
            }
        }
    }

    #[test]
    fn vivid_hues_remain_readable_across_the_gamut_and_backgrounds() {
        for background in [[18, 18, 32], [253, 246, 227], [118; 3]] {
            let tone = Tone::vivid(background, 4.5);
            for hue in (0..360).step_by(5) {
                let source = perceptual(rgb(f64::from(hue), 0.8, 0.6));
                let result = tone.resolve(source, false);
                assert!(
                    luminance(result).relative_contrast(luminance(background)) >= 4.5,
                    "{background:?}, hue {hue}: {result:?}"
                );
                let delta = (perceptual(result).hue - source.hue).into_radians();
                let hue_error = 2.0 * chroma(result) * (delta * 0.5).sin().abs();
                assert!(
                    hue_error < 0.005,
                    "hue {hue}: {result:?}, Oklab hue displacement {hue_error}"
                );
            }
        }
    }

    #[test]
    fn vivid_chroma_matches_a_full_lightness_search_without_hue_exceptions() {
        for background in [[18, 18, 32], [253, 246, 227], [118; 3], [0; 3]] {
            let tone = Tone::vivid(background, 4.5);
            for hue in (0..360).step_by(15) {
                let source = perceptual(rgb(f64::from(hue), 0.8, 0.6));
                let result = tone.resolve(source, false);
                let actual_chroma = chroma(result);
                for step in 0..=400 {
                    let alternative = rgb_at(source, 1.0, f64::from(step) / 400.0);
                    if luminance(alternative).relative_contrast(luminance(background)) >= 4.5 {
                        assert!(
                            actual_chroma + 0.005 >= chroma(alternative),
                            "{background:?}, hue {hue}: {result:?} less vivid than {alternative:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn vivid_neutrals_stay_neutral_and_readable_for_every_source_gray() {
        for background in [[18, 18, 32], [253, 246, 227], [118; 3]] {
            let tones = ColorTones {
                bright: Tone::vivid(background, 4.5),
                muted: Tone::new(0.5, 0.2),
            };
            let expected = tones.resolve([128; 3]).bright();
            for gray in 0..=255 {
                let result = tones.resolve([gray; 3]);
                assert_eq!(result.base(), [gray; 3]);
                assert_eq!(result.bright(), expected);
                assert_eq!(expected[0], expected[1]);
                assert_eq!(expected[1], expected[2]);
                assert!(luminance(expected).relative_contrast(luminance(background)) >= 4.5);
            }
        }
    }

    #[test]
    fn vivid_rejects_impossible_or_invalid_contrast() {
        for invalid in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 0.99, 22.0] {
            assert!(std::panic::catch_unwind(|| Tone::vivid([0; 3], invalid)).is_err());
        }
        assert!(std::panic::catch_unwind(|| Tone::vivid([118; 3], 7.0)).is_err());
        assert_eq!(
            Tone::vivid([0; 3], 21.0).resolve(perceptual([137, 180, 250]), false),
            [255; 3]
        );
    }

    #[test]
    fn rejects_non_finite_and_out_of_range_targets() {
        for invalid in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -0.01, 1.01] {
            assert!(std::panic::catch_unwind(|| Tone::new(invalid, 0.5)).is_err());
            assert!(std::panic::catch_unwind(|| Tone::new(0.5, invalid)).is_err());
        }
    }

    #[test]
    fn inferred_derivation_uses_opposite_direction_when_preferred_collapses() {
        let (minimum, maximum) = Intent::SurfaceNeighbour.bounds();
        for base in [[0, 0, 0], [255, 255, 255], [2, 2, 2], [253, 253, 253]] {
            let result = Intent::SurfaceNeighbour
                .resolve(Some(base), Some(&[base]))
                .unwrap();
            assert_ne!(result, base);
            let distance = Intent::SurfaceNeighbour.metric().measure(result, base);
            assert!(
                (minimum..=maximum).contains(&distance),
                "{base:?} -> {result:?}: {distance}"
            );
            assert_eq!(result[0], result[1]);
            assert_eq!(result[1], result[2]);
        }
    }

    #[test]
    fn metrics_measure_known_black_white_distances() {
        assert!((Metric::OkLab.measure([0; 3], [255; 3]) - 1.0).abs() < 0.001);
        assert!((Metric::Contrast.measure([0; 3], [255; 3]) - 21.0).abs() < 0.001);
        assert_eq!(Metric::OkLab.measure([123, 45, 67], [123, 45, 67]), 0.0);
    }

    #[test]
    fn intents_declare_ordered_bounds_and_require_evidence() {
        for intent in [
            Intent::SurfaceNeighbour,
            Intent::Divider,
            Intent::ChatFill,
            Intent::ChatComposer,
            Intent::MutedFace,
            Intent::MutedInk,
            Intent::BorderInk,
            Intent::TitleInk,
            Intent::AccentInk,
            Intent::ReadableInk,
            Intent::FocusedInk,
            Intent::GuideInk,
            Intent::HoverFace,
            Intent::SelectedFace,
        ] {
            let (minimum, maximum) = intent.bounds();
            assert!(minimum < maximum, "{intent:?}");
            assert_eq!(intent.resolve(None, Some(&[[20; 3]])), None);
            assert_eq!(intent.resolve(Some([20; 3]), None), None);
            assert_eq!(intent.resolve(Some([20; 3]), Some(&[])), None);
        }
    }

    #[test]
    fn muted_caps_saturation_without_moving_hue_or_lightness() {
        for source in [[200, 80, 40], [40, 170, 90], [70, 110, 220]] {
            let before = perceptual(source);
            let result = muted(source, 0.1);
            let after = perceptual(result);
            let hue = (after.hue - before.hue).into_degrees().abs();
            let hue = hue.min(360.0 - hue);
            assert!(hue < 4.0, "{source:?} -> {result:?}");
            assert!((after.lightness - before.lightness).abs() < 0.02);
            assert!(after.saturation <= 0.1 + 0.02);
        }
        for source in [[247, 243, 232], [255, 255, 254]] {
            let before = perceptual(source);
            let result = muted(source, 0.1);
            let after = perceptual(result);
            assert!((after.lightness - before.lightness).abs() < 0.02);
            let spread = result.into_iter().max().unwrap() - result.into_iter().min().unwrap();
            assert!(spread <= 4, "{source:?} -> {result:?}");
        }
        assert_eq!(muted([128; 3], 0.1), [128; 3]);
        assert!(std::panic::catch_unwind(|| muted([200, 80, 40], f32::NAN)).is_err());
        assert!(std::panic::catch_unwind(|| muted([200, 80, 40], 1.01)).is_err());
    }

    #[test]
    fn inferred_derivation_stays_distinct_across_light_and_dark_boundaries() {
        let backgrounds = [
            [0, 0, 0],
            [3, 3, 3],
            [20, 30, 40],
            [250, 250, 250],
            [255, 255, 255],
        ];
        let (minimum, maximum) = Intent::SurfaceNeighbour.bounds();
        for background in backgrounds {
            let result = Intent::SurfaceNeighbour
                .resolve(Some(background), Some(&[background]))
                .unwrap();
            assert_ne!(result, background, "{background:?}");
            let distance = Intent::SurfaceNeighbour
                .metric()
                .measure(result, background);
            assert!(
                (minimum..=maximum).contains(&distance),
                "{background:?} -> {result:?}: {distance}"
            );
        }
        for (foreground, background) in [
            ([0, 0, 0], [0, 0, 0]),
            ([255, 255, 255], [255, 255, 255]),
            ([12, 14, 18], [20, 30, 40]),
        ] {
            let result = Intent::SurfaceNeighbour
                .resolve(Some(foreground), Some(&[background]))
                .unwrap();
            assert_ne!(result, background);
            let distance = Intent::SurfaceNeighbour
                .metric()
                .measure(result, background);
            assert!((minimum..=maximum).contains(&distance));
        }
    }

    #[test]
    fn inferred_derivation_preserves_hue() {
        for source in [
            [200, 80, 40],
            [40, 170, 90],
            [70, 110, 220],
            [210, 120, 190],
        ] {
            let hue = perceptual(source).hue;
            let result = Intent::BorderInk
                .resolve(Some(source), Some(&[source]))
                .unwrap();
            assert_ne!(result, source);
            let delta = (perceptual(result).hue - hue).into_degrees().abs();
            let delta = delta.min(360.0 - delta);
            assert!(delta < 4.0, "{source:?}: {result:?} delta {delta}");
        }
    }

    #[test]
    fn inferred_derivation_requires_both_rgb_evidence_inputs() {
        assert_eq!(
            Intent::SurfaceNeighbour.resolve(None, Some(&[[20; 3]])),
            None
        );
        assert_eq!(Intent::SurfaceNeighbour.resolve(Some([20; 3]), None), None);
        assert_eq!(
            Intent::SurfaceNeighbour.resolve(Some([20; 3]), Some(&[])),
            None
        );
    }

    #[test]
    fn inferred_derivation_flips_against_a_distinct_adjacent_reference() {
        let base = [128; 3];
        let lighter = Intent::SurfaceNeighbour
            .resolve(Some(base), Some(&[[0; 3]]))
            .unwrap();
        assert!(luminance(lighter).relative_contrast(luminance(base)) > 1.0);
        let darker = Intent::SurfaceNeighbour
            .resolve(Some(base), Some(&[base, lighter]))
            .unwrap();
        assert!(luminance(darker).relative_contrast(luminance(lighter)) > 1.0);
        assert_ne!(darker, lighter);
    }

    #[test]
    fn chat_composer_preserves_accent_hue_and_chroma() {
        let accent = [65, 190, 195];
        let accent_lab = Oklab::from_color(Srgb::from(accent).into_format::<f64>());
        for (neutral, parent) in [
            ([241, 234, 216], [247, 243, 232]),
            ([37, 37, 55], [30, 30, 46]),
        ] {
            let composer = Intent::ChatComposer
                .resolve_tinted(Some(neutral), Some(&[neutral, parent]), Some(accent))
                .unwrap();
            let source = FaceSource::new(neutral, Some(accent));
            let tinted = source.candidate(ShiftDirection::Darker, 0.0);
            let composer_lab = Oklab::from_color(Srgb::from(composer).into_format::<f64>());
            let tinted_lab = Oklab::from_color(Srgb::from(tinted).into_format::<f64>());
            let angle = ((composer_lab.b.atan2(composer_lab.a) - accent_lab.b.atan2(accent_lab.a))
                .to_degrees()
                + 180.0)
                .rem_euclid(360.0)
                - 180.0;
            let chroma = composer_lab.a.hypot(composer_lab.b);
            let tinted_chroma = tinted_lab.a.hypot(tinted_lab.b);
            assert!(
                angle.abs() <= 25.0,
                "{composer:?} vs accent {accent:?}: hue {angle} deg"
            );
            assert!(
                chroma >= tinted_chroma * 0.75 && chroma > 0.01,
                "{composer:?} vs {tinted:?}: chroma {chroma} < 0.75 * {tinted_chroma}"
            );
            let (minimum, maximum) = Intent::ChatComposer.bounds();
            for reference in [neutral, parent] {
                let distance = Intent::ChatComposer.metric().measure(composer, reference);
                assert!((minimum..=maximum).contains(&distance), "{distance}");
            }
        }
    }

    #[test]
    fn chat_composer_keeps_accent_hue_at_black_and_white_bases() {
        let accent = [200, 40, 40];
        let accent_lab = Oklab::from_color(Srgb::from(accent).into_format::<f64>());
        for base in [[0; 3], [255; 3]] {
            let composer = Intent::ChatComposer
                .resolve_tinted(Some(base), Some(&[base]), Some(accent))
                .unwrap();
            assert!(composer.iter().max() != composer.iter().min());
            let lab = Oklab::from_color(Srgb::from(composer).into_format::<f64>());
            let angle = ((lab.b.atan2(lab.a) - accent_lab.b.atan2(accent_lab.a)).to_degrees()
                + 180.0)
                .rem_euclid(360.0)
                - 180.0;
            assert!(angle.abs() <= 30.0, "{base:?} -> {composer:?}: hue {angle}");
            let (minimum, maximum) = Intent::ChatComposer.bounds();
            let distance = Intent::ChatComposer.metric().measure(composer, base);
            assert!(
                (minimum..=maximum).contains(&distance),
                "{base:?} -> {composer:?}: {distance}"
            );
        }
    }
}
