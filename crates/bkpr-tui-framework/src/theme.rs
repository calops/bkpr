//! Cached application-supplied semantic styles and native color evidence.
//! Palette recipes and visual policy belong to the caller, not the framework.
use crate::{ColorProbe, default_style};
use bkpr_protocol::{ColorSource, Style};
use hashlink::LinkedHashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

// A retained surface can switch between independently updated theme instances.
static NEXT_REVISION: AtomicU64 = AtomicU64::new(1);

const ICON_INK_LIMIT: usize = 256;
type IconInks = LinkedHashMap<([u8; 3], [u8; 3]), [u8; 3]>;

/// Semantic style-table index; colors and attributes are supplied by application policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum Role {
    /// Ordinary text and unaccented surface content.
    Base,
    /// Panel surface content.
    Panel,
    /// Structural borders and separators.
    Border,
    /// Deemphasized text.
    Muted,
    /// Headings and titles.
    Title,
    /// Explicitly selected content.
    Selected,
    /// Pointer-hovered content.
    Hover,
    /// Primary accent.
    Accent,
    /// Successful state.
    Success,
    /// Warning state.
    Warning,
    /// Error state.
    Error,
    /// Informational state.
    Info,
    /// Secondary accent.
    Secondary,
    /// Emphasized primary accent.
    BrightAccent,
    /// Emphasized informational accent.
    BrightInfo,
    /// Outline of the surface that owns focus.
    FocusedBorder,
    /// Passive corner cue for the pointer-hovered pane.
    HoverBorder,
    /// Authored Markdown heading ink.
    MarkdownHeading,
    /// Authored Markdown strong emphasis ink.
    MarkdownStrong,
}

impl Role {
    /// Number of semantic styles in each palette table.
    pub const COUNT: usize = Self::MarkdownStrong as usize + 1;
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Evidence {
    truecolor: bool,
    foreground: Option<[u8; 3]>,
    background: Option<[u8; 3]>,
    ansi: [Option<[u8; 3]>; 16],
}

/// Complete resolved style tables, supplied by the application policy.
pub struct ThemeStyles {
    /// Ordinary-surface styles, indexed by `Role as usize`.
    pub base: [Style; Role::COUNT],
    /// Selection styles, indexed by `Role as usize`.
    pub selected: [Style; Role::COUNT],
    /// Panel-surface styles, indexed by `Role as usize`.
    pub panel: [Style; Role::COUNT],
}

/// Retained application-supplied styles keyed by observed color evidence and policy.
/// Defaults to terminal-default styles until updated; graphics and cursor evidence are separate.
pub struct Theme {
    evidence: Evidence,
    policy_key: u64,
    styles: [Style; Role::COUNT],
    selected: [Style; Role::COUNT],
    panels: [Style; Role::COUNT],
    revision: u64,
    icon_inks: Mutex<IconInks>,
}
impl Default for Theme {
    fn default() -> Self {
        Self {
            evidence: Evidence::default(),
            policy_key: 0,
            styles: std::array::from_fn(|_| default_style()),
            selected: std::array::from_fn(|_| default_style()),
            panels: std::array::from_fn(|_| default_style()),
            revision: 0,
            icon_inks: Mutex::default(),
        }
    }
}
impl Theme {
    /// Rebuild styles and return `true` when color evidence or `policy_key` changes.
    /// The key must distinguish policy inputs other than truecolor, default colors
    /// and ANSI entries 0–15; unchanged inputs do not invoke `policy`.
    pub fn update(
        &mut self,
        probe: &ColorProbe,
        policy_key: u64,
        policy: impl FnOnce(&ColorProbe) -> ThemeStyles,
    ) -> bool {
        let evidence = Evidence {
            truecolor: probe.truecolor,
            foreground: probe.foreground,
            background: probe.background,
            ansi: std::array::from_fn(|index| probe.palette.get(&index).copied()),
        };
        if self.revision != 0 && self.evidence == evidence && self.policy_key == policy_key {
            return false;
        }
        self.evidence = evidence;
        self.policy_key = policy_key;
        let styles = policy(probe);
        self.styles = styles.base;
        self.selected = styles.selected;
        self.panels = styles.panel;
        self.icon_inks.get_mut().unwrap().clear();
        self.revision = NEXT_REVISION.fetch_add(1, Ordering::Relaxed);
        true
    }
    /// Process-local styling cache token; zero until the first update.
    pub fn revision(&self) -> u64 {
        self.revision
    }
    /// Ordinary-surface style for `role`.
    pub fn style(&self, role: Role) -> &Style {
        &self.styles[role as usize]
    }
    /// Selection style for `role`.
    pub fn selected_style(&self, role: Role) -> &Style {
        &self.selected[role as usize]
    }
    /// Panel-surface style for `role`.
    pub fn panel_style(&self, role: Role) -> &Style {
        &self.panels[role as usize]
    }
    /// Visible ink from the ordinary or selected style, accounting for inverse.
    /// Inverse terminal-default ink resolves to observed background RGB when known.
    pub fn ink(&self, role: Role, selected: bool) -> ColorSource {
        let style = self.resolved(role, selected);
        if style.inverse {
            if style.background_source == ColorSource::Default {
                self.evidence
                    .background
                    .map_or(ColorSource::Default, ColorSource::Rgb)
            } else {
                style.background_source
            }
        } else {
            style.foreground_source
        }
    }
    /// Displayed background from the ordinary or selected style, accounting for inverse.
    /// Inverse terminal-default background resolves to observed foreground RGB when known.
    pub fn background(&self, role: Role, selected: bool) -> ColorSource {
        let style = self.resolved(role, selected);
        if style.inverse {
            if style.foreground_source == ColorSource::Default {
                self.evidence
                    .foreground
                    .map_or(ColorSource::Default, ColorSource::Rgb)
            } else {
                style.foreground_source
            }
        } else {
            style.background_source
        }
    }
    /// Visible ink for a style; unknown inverse terminal-default ink returns `None`.
    pub fn effective_ink(&self, style: &Style) -> Option<ColorSource> {
        let source = if style.inverse {
            style.background_source
        } else {
            style.foreground_source
        };
        if style.inverse && source == ColorSource::Default {
            self.evidence.background.map(ColorSource::Rgb)
        } else {
            Some(source)
        }
    }
    /// Ordinary or selected style for the requested role.
    pub(crate) fn resolved(&self, role: Role, selected: bool) -> &Style {
        if selected {
            &self.selected[role as usize]
        } else {
            self.style(role)
        }
    }
    /// Select selection styles first, otherwise panel styles only for a panel base.
    pub(crate) fn on_surface(&self, role: Role, selected: bool, base: Role) -> &Style {
        if selected {
            &self.selected[role as usize]
        } else if base == Role::Panel {
            &self.panels[role as usize]
        } else {
            self.style(role)
        }
    }
    /// Blend visible foreground halfway toward its actual face when both colors and truecolor
    /// are known; otherwise retain native hues and request faint text. Apply once after styling.
    pub fn deemphasize(&self, style: &mut Style) {
        let (ink, face) = if style.inverse {
            (
                self.known_color(style.background_source, self.evidence.background),
                self.known_color(style.foreground_source, self.evidence.foreground),
            )
        } else {
            (
                self.known_color(style.foreground_source, self.evidence.foreground),
                self.known_color(style.background_source, self.evidence.background),
            )
        };
        let (Some(ink), Some(face)) = (ink, face) else {
            style.faint = true;
            return;
        };
        if !self.evidence.truecolor {
            style.faint = true;
            return;
        }
        let rgb = palette::Mix::mix(
            palette::Srgb::from(ink).into_format::<f64>(),
            palette::Srgb::from(face).into_format::<f64>(),
            0.5,
        )
        .into_format::<u8>()
        .into();
        if style.inverse {
            style.background = rgb;
            style.background_source = ColorSource::Rgb(rgb);
        } else {
            style.foreground = rgb;
            style.foreground_source = ColorSource::Rgb(rgb);
        }
    }

    /// Gently distinguish a quote from its actual underlay only with confirmed colors.
    pub(crate) fn markdown_quote_background(&self, face: ColorSource) -> Option<[u8; 3]> {
        if !self.evidence.truecolor {
            return None;
        }
        let face = self.known_color(face, self.evidence.background)?;
        let ink = self.known_color(self.ink(Role::Base, false), self.evidence.foreground)?;
        Some(
            palette::Mix::mix(
                palette::Srgb::from(face).into_format::<f64>(),
                palette::Srgb::from(ink).into_format::<f64>(),
                0.055,
            )
            .into_format::<u8>()
            .into(),
        )
    }

    /// Resolve catalog/native palette ink only with positive truecolor and known colors.
    pub(crate) fn icon_ink(&self, source: ColorSource, face: ColorSource) -> Option<[u8; 3]> {
        if !self.evidence.truecolor {
            return None;
        }
        let source = self.known_color(source, self.evidence.foreground)?;
        let background = self.known_color(face, self.evidence.background)?;
        let mut inks = self.icon_inks.lock().unwrap();
        let key = (source, background);
        if let Some(rgb) = inks.to_back(&key) {
            return Some(*rgb);
        }
        let rgb = crate::color::readable_ink(source, background);
        if inks.len() == ICON_INK_LIMIT {
            inks.pop_front();
        }
        inks.insert(key, rgb);
        Some(rgb)
    }

    /// Resolve a foreground source using observed defaults and ANSI entries.
    pub(crate) fn resolve_foreground(&self, source: ColorSource) -> [u8; 3] {
        self.resolve_color(source, self.defaults().0)
    }
    /// Resolve a background source using observed defaults and ANSI entries.
    pub(crate) fn resolve_background(&self, source: ColorSource) -> [u8; 3] {
        self.resolve_color(source, self.defaults().1)
    }
    fn resolve_color(&self, source: ColorSource, default: [u8; 3]) -> [u8; 3] {
        self.known_color(source, Some(default)).unwrap_or(default)
    }
    fn known_color(&self, source: ColorSource, default: Option<[u8; 3]>) -> Option<[u8; 3]> {
        match source {
            ColorSource::Default => default,
            ColorSource::Palette(index) => self
                .evidence
                .ansi
                .get(usize::from(index))
                .copied()
                .flatten(),
            ColorSource::Rgb(color) => Some(color),
        }
    }
    /// Observed default RGB colors, or scene fallback RGB for unresolved channels.
    pub fn defaults(&self) -> ([u8; 3], [u8; 3]) {
        let fallback = default_style();
        (
            self.evidence.foreground.unwrap_or(fallback.foreground),
            self.evidence.background.unwrap_or(fallback.background),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn deemphasis_uses_actual_face_and_keeps_native_fallback_hues() {
        let mut theme = Theme::default();
        let mut probe = ColorProbe {
            truecolor: true,
            background: Some([1, 2, 3]),
            ..Default::default()
        };
        let policy = |_: &ColorProbe| ThemeStyles {
            base: std::array::from_fn(|_| default_style()),
            selected: std::array::from_fn(|_| default_style()),
            panel: std::array::from_fn(|_| default_style()),
        };
        theme.update(&probe, 0, policy);
        let mut original = default_style();
        original.foreground = [200, 100, 40];
        original.foreground_source = ColorSource::Rgb(original.foreground);
        original.background = [20, 40, 60];
        original.background_source = ColorSource::Rgb(original.background);
        for inverse in [false, true] {
            let mut style = original.clone();
            style.inverse = inverse;
            theme.deemphasize(&mut style);
            assert_eq!(style.inverse, inverse);
            let ink = if inverse {
                style.background
            } else {
                style.foreground
            };
            for (actual, expected) in ink.into_iter().zip([110_u8, 70, 50]) {
                assert!(actual.abs_diff(expected) <= 1);
            }
            if inverse {
                assert_eq!(style.foreground_source, original.foreground_source);
            } else {
                assert_eq!(style.background_source, original.background_source);
            }
        }
        for truecolor in [false, true] {
            probe.truecolor = truecolor;
            probe.background = None;
            theme.update(&probe, 0, policy);
            let mut style = original.clone();
            if truecolor {
                style.background_source = ColorSource::Default;
            }
            theme.deemphasize(&mut style);
            assert!(style.faint);
            assert_eq!(style.foreground_source, original.foreground_source);
            assert_eq!(style.foreground, original.foreground);
        }
    }

    #[test]
    fn policy_is_called_once_per_color_evidence_not_graphics_metadata() {
        let mut theme = Theme::default();
        let mut host = ColorProbe::default();
        let calls = std::cell::Cell::new(0);
        let policy = |_: &ColorProbe| {
            calls.set(calls.get() + 1);
            let mut base = std::array::from_fn(|_| default_style());
            base[Role::Title as usize].foreground_source = ColorSource::Palette(6);
            ThemeStyles {
                selected: base.clone(),
                panel: base.clone(),
                base,
            }
        };
        assert!(theme.update(&host, 0, policy));
        assert_eq!(
            theme.style(Role::Title).foreground_source,
            ColorSource::Palette(6)
        );
        host.revision += 1;
        assert!(!theme.update(&host, 0, policy));
        assert_eq!(calls.get(), 1);
        host.background = Some([12, 23, 34]);
        assert!(theme.update(&host, 0, policy));
        assert_eq!(calls.get(), 2);
    }
}
