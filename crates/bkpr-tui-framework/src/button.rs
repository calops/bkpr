//! Single-row controls with stable cell geometry across text and graphics modes.
use crate::caption_prefix;
use crate::decoration::{DecorationGeometry, DecorationKind, DecorationStyle};
use crate::graphics::SvgGraphics;
use crate::{Rect, clear, text, text_width};
use bkpr_protocol::Frame;
use bkpr_protocol::{ColorSource, Style};
use palette::color_difference::Wcag21RelativeContrast;

/// Visual state of a button; the owning surface decides whether to activate it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum State {
    /// No pointer inside the control.
    #[default]
    Idle,
    /// Pointer inside, without a matching captured press.
    Hover,
    /// Pointer inside after a press captured by this control.
    Pressed,
    /// Unavailable action, using an optional muted face or a dim text fallback.
    Disabled,
}

impl State {
    /// Resolve visual feedback using the current hitbox and the owner's capture.
    pub fn at(rect: Rect, pointer: Option<(u16, u16)>, armed: bool) -> Self {
        if !pointer.is_some_and(|(x, y)| rect.contains(x, y)) {
            Self::Idle
        } else if armed {
            Self::Pressed
        } else {
            Self::Hover
        }
    }
}

/// A borrowed, single-line button label. It doesn't own input or the cursor.
pub struct Button<'a>(Content<'a>);

enum Content<'a> {
    Caption(&'a str),
    SelectableCaption {
        caption: &'a str,
        selected: bool,
    },
    WideIcon(&'a str),
    IconCaption {
        icon: &'a str,
        caption: &'a str,
        graphical_only: bool,
    },
}

const ICON_CAPTION_INSET: u16 = 2;

impl<'a> Button<'a> {
    /// Create a button from a sanitized single-line text label or icon.
    pub fn new(label: &'a str) -> Self {
        Self(Content::Caption(label))
    }

    /// Create a choice button whose mark stays visible in both skins, even at one cell.
    /// Selection does not affect the preferred width or depend on the face's style.
    pub fn selectable(caption: &'a str, selected: bool) -> Self {
        Self(Content::SelectableCaption { caption, selected })
    }

    /// Create a button with a single icon that needs two cells even if its Unicode width is one.
    pub fn wide_icon(label: &'a str) -> Self {
        Self(Content::WideIcon(label))
    }

    /// Create a button with a sanitized icon (at most two cells) and text caption.
    /// Reserve two cells for the icon in the preferred width. If both cannot fit,
    /// prioritize as much of the caption as fits without the icon.
    pub fn icon_caption(icon: &'a str, caption: &'a str) -> Self {
        Self(Content::IconCaption {
            icon,
            caption,
            graphical_only: false,
        })
    }

    /// Use the two bracket cells for a graphical icon and keep the full plain caption.
    /// The sanitized icon must fit in two cells. Preferred width matches `Button::new`.
    pub fn graphical_icon_caption(icon: &'a str, caption: &'a str) -> Self {
        Self(Content::IconCaption {
            icon,
            caption,
            graphical_only: true,
        })
    }

    fn label_width(&self) -> usize {
        match self.0 {
            Content::Caption(caption)
            | Content::IconCaption {
                caption,
                graphical_only: true,
                ..
            } => text_width(caption),
            Content::WideIcon(icon) => text_width(icon).max(2),
            Content::SelectableCaption { caption, .. } | Content::IconCaption { caption, .. } => {
                text_width(caption).saturating_add(usize::from(ICON_CAPTION_INSET))
            }
        }
    }

    fn fitted(&self, budget: u16, graphical: bool) -> (Option<(&str, u16)>, &str, u16) {
        match self.0 {
            Content::SelectableCaption { caption, selected } => {
                let mark = if selected { "●" } else { "○" };
                let (label, used) = caption_prefix(caption, budget - 1);
                let inset = 1 + u16::from(used > 0 && used < budget - 1);
                (Some((mark, inset)), label, used + inset)
            }
            Content::WideIcon(icon) => {
                let width = text_width(icon).max(2);
                if width <= usize::from(budget) {
                    (None, icon, width as u16)
                } else {
                    (None, "", 0)
                }
            }
            Content::IconCaption {
                icon,
                caption,
                graphical_only,
            } if (graphical || !graphical_only)
                && budget >= ICON_CAPTION_INSET
                && !caption.is_empty() =>
            {
                let (label, used) = caption_prefix(caption, budget);
                if label.len() == caption.len() && used <= budget - ICON_CAPTION_INSET {
                    (
                        Some((icon, ICON_CAPTION_INSET)),
                        label,
                        used + ICON_CAPTION_INSET,
                    )
                } else {
                    (None, label, used)
                }
            }
            Content::Caption(caption) | Content::IconCaption { caption, .. } => {
                let (label, used) = caption_prefix(caption, budget);
                (None, label, used)
            }
        }
    }

    /// Preferred cell width including the two side cells shared by both modes.
    pub fn width(&self) -> u16 {
        u16::try_from(self.label_width().saturating_add(2)).unwrap_or(u16::MAX)
    }

    /// Paint one reserved row. Use a graphical face only when it was placed.
    /// Bounds below three cells omit the brackets (below four for selectable buttons).
    /// A wide icon is omitted if its full slot doesn't fit.
    /// The cursor stays unchanged.
    pub fn paint(&self, frame: &mut Frame, rect: Rect, ink: &Style, state: State, graphical: bool) {
        self.paint_inner(frame, rect, ink, state, graphical, true);
    }

    /// Paint the shared button geometry with caller-supplied ink in both modes.
    /// Use this when the graphical face is independent of the text color.
    pub fn paint_with_ink(
        &self,
        frame: &mut Frame,
        rect: Rect,
        ink: &Style,
        state: State,
        graphical: bool,
    ) {
        self.paint_inner(frame, rect, ink, state, graphical, false);
    }

    fn paint_inner(
        &self,
        frame: &mut Frame,
        mut rect: Rect,
        ink: &Style,
        state: State,
        graphical: bool,
        contrast: bool,
    ) {
        rect.width = rect.width.min(frame.size.cols.saturating_sub(rect.x));
        if rect.width == 0 || rect.height != 1 {
            return;
        }
        let Some(cell) = frame
            .rows
            .get(usize::from(rect.y))
            .and_then(|row| row.cells.get(usize::from(rect.x)))
        else {
            return;
        };
        let background = cell.style.background;
        let background_source = cell.style.background_source;
        clear(frame, rect);
        let selectable = matches!(self.0, Content::SelectableCaption { .. });
        let framed = rect.width >= if selectable { 4 } else { 3 };
        let inline_icon = graphical
            && matches!(
                self.0,
                Content::IconCaption {
                    graphical_only: true,
                    ..
                }
            )
            && rect.width >= self.width();
        let budget = rect.width - if framed && !inline_icon { 2 } else { 0 };
        let (icon, label, used) = self.fitted(budget, inline_icon);
        let start = rect.x + (rect.width - used) / 2;
        if framed && !graphical {
            let (left, right) = if matches!(
                self.0,
                Content::IconCaption {
                    graphical_only: true,
                    ..
                }
            ) && used > 0
            {
                (start - 1, start + used)
            } else {
                (rect.x, rect.x + rect.width - 1)
            };
            text(frame, left, rect.y, "[", false);
            text(frame, right, rect.y, "]", false);
        }
        let caption_start = if let Some((icon, inset)) = icon {
            text(frame, start, rect.y, icon, false);
            start + inset
        } else {
            start
        };
        text(frame, caption_start, rect.y, label, false);
        let mut style = ink.clone();
        if graphical && contrast && state != State::Disabled {
            let face = crate::color::luminance(state.face(ink.foreground));
            let black = crate::color::luminance([0; 3]);
            let white = crate::color::luminance([255; 3]);
            style.foreground = if face.relative_contrast(black) >= face.relative_contrast(white) {
                [0; 3]
            } else {
                [255; 3]
            };
            style.foreground_source = ColorSource::Rgb(style.foreground);
        }
        style.background = background;
        style.background_source = background_source;
        style.inverse = !graphical && matches!(state, State::Hover | State::Pressed);
        style.faint |= !graphical && state == State::Disabled;
        if !graphical && state == State::Pressed {
            style.bold = true;
            style.underline = 1;
        }
        for cell in &mut frame.rows[usize::from(rect.y)].cells
            [usize::from(rect.x)..usize::from(rect.x + rect.width)]
        {
            cell.style.clone_from(&style);
        }
    }
}

impl State {
    fn face(self, ink: [u8; 3]) -> [u8; 3] {
        match self {
            Self::Idle | Self::Disabled => ink,
            Self::Hover => {
                let lighter = ink.map(|c| c + (255 - c) / 8);
                if crate::color::luminance(lighter).relative_contrast(crate::color::luminance(ink))
                    < 1.1
                {
                    ink.map(|c| c - c / 8)
                } else {
                    lighter
                }
            }
            Self::Pressed => ink.map(|c| c - c / 10),
        }
    }
}

/// An affirmative or non-affirmative action in a two-button dialog.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Choice {
    /// Dismiss the dialog or explicitly deny what it offers.
    #[default]
    Cancel,
    /// Perform the operation explicitly offered by the dialog.
    Affirm,
}

/// Semantic captions for a dialog's action and dismissal buttons.
#[derive(Clone, Copy)]
pub struct ChoiceLabels {
    /// Caption of the dismissal button.
    pub cancel: &'static str,
    /// Caption of the affirmative button.
    pub affirm: &'static str,
}

impl ChoiceLabels {
    fn captions(self) -> [&'static str; 2] {
        [self.cancel, self.affirm]
    }

    /// Return whether both full labels and a row of content fit.
    pub fn fits(self, body: Rect) -> bool {
        let [cancel, affirm] = self.captions().map(|label| Button::new(label).width());
        body.height >= 2 && body.width >= cancel.saturating_add(affirm).saturating_add(1)
    }
}

/// Shared dialog footer. Cancel has keyboard focus by default; pointer
/// activation requires a release on the same painted, enabled button.
#[derive(Clone, Debug)]
pub struct ChoiceRow {
    selected: Option<Choice>,
    pressed: Option<Choice>,
    pointer: Option<(u16, u16)>,
    layout: Option<(Rect, [Rect; 2])>,
}

impl Default for ChoiceRow {
    fn default() -> Self {
        Self {
            selected: Some(Choice::Cancel),
            ..Self::unselected()
        }
    }
}

impl ChoiceRow {
    /// Start with keyboard focus in another control, such as a path field.
    pub const fn unselected() -> Self {
        Self {
            selected: None,
            pressed: None,
            pointer: None,
            layout: None,
        }
    }

    /// Retire the captured mouse gesture without changing keyboard focus.
    pub fn cancel_press(&mut self) {
        self.pressed = None;
        self.pointer = None;
    }

    /// Retire the painted hit geometry and any captured pointer gesture.
    pub fn clear_layout(&mut self) {
        self.cancel_press();
        self.layout = None;
    }

    /// Erase previously painted button glyphs from a content-local frame.
    /// Retained hit geometry and pointer capture stay live until the next paint
    /// confirms whether the button layout still matches.
    pub fn clear_painted(&mut self, frame: &mut Frame) {
        if let Some((body, bounds)) = self.layout {
            for rect in bounds {
                let local = Rect {
                    x: rect.x.saturating_sub(body.x),
                    y: rect.y.saturating_sub(body.y),
                    width: rect.width.min(body.width),
                    height: rect.height.min(body.height),
                };
                if local.width > 0 && local.height > 0 {
                    clear(frame, local);
                }
            }
        }
    }

    /// Select another painted choice. Disabled buttons can be selected but not activated.
    pub fn cycle(&mut self) {
        if self.layout.is_some() {
            self.selected = Some(if self.selected == Some(Choice::Cancel) {
                Choice::Affirm
            } else {
                Choice::Cancel
            });
        }
    }

    /// Return the selected choice, with dismissal as the safe fallback.
    pub fn selected(&self) -> Choice {
        self.selected.unwrap_or_default()
    }

    /// Route an event from the dialog owner. An absent point retires a release outside the dialog.
    pub fn pointer(
        &mut self,
        point: Option<(u16, u16)>,
        button: bkpr_protocol::MouseButton,
        action: bkpr_protocol::MouseAction,
        enabled: [bool; 2],
    ) -> Option<Choice> {
        use bkpr_protocol::{MouseAction, MouseButton};
        self.pointer = point;
        let hit = self.layout.and_then(|(_, bounds)| {
            let (x, y) = point?;
            [Choice::Cancel, Choice::Affirm]
                .into_iter()
                .zip(bounds)
                .zip(enabled)
                .find_map(|((choice, rect), ready)| {
                    (ready && rect.contains(x, y)).then_some(choice)
                })
        });
        match (button, action) {
            (MouseButton::Left, MouseAction::Press) => self.pressed = hit,
            (MouseButton::Left, MouseAction::Release) => {
                return self.pressed.take().filter(|choice| Some(*choice) == hit);
            }
            _ => {}
        }
        None
    }

    /// Lay out and paint both choices on the final content row. `body` locates
    /// the frame in the caller's pointer space. A layout change retires capture.
    pub fn paint(
        &mut self,
        frame: &mut Frame,
        body: Rect,
        labels: ChoiceLabels,
        ink: &Style,
        enabled: [bool; 2],
        mut place: impl FnMut(&mut Frame, Rect, State, Choice) -> bool,
    ) {
        let buttons = labels.captions().map(Button::new);
        let [cancel, affirm] = buttons.each_ref().map(Button::width);
        let width = cancel.saturating_add(affirm).saturating_add(1);
        let layout = (body.width >= width && body.height >= 2).then(|| {
            let x = body.x + (body.width - width) / 2;
            let y = body.y + body.height - 1;
            (
                body,
                [
                    Rect {
                        x,
                        y,
                        width: cancel,
                        height: 1,
                    },
                    Rect {
                        x: x + cancel + 1,
                        y,
                        width: affirm,
                        height: 1,
                    },
                ],
            )
        });
        if self.layout != layout {
            self.cancel_press();
            self.layout = layout;
        }
        let Some((_, bounds)) = layout else { return };
        for (((choice, button), rect), ready) in [Choice::Cancel, Choice::Affirm]
            .into_iter()
            .zip(buttons)
            .zip(bounds)
            .zip(enabled)
        {
            let focused = ready && self.selected == Some(choice);
            let mut state = State::at(rect, self.pointer, self.pressed == Some(choice));
            if !ready {
                state = State::Disabled;
            } else if state == State::Idle && focused {
                state = State::Hover;
            }
            let local = Rect {
                x: rect.x - body.x,
                y: rect.y - body.y,
                ..rect
            };
            let graphical = place(frame, local, state, choice);
            let focused_ink;
            let ink = if focused {
                focused_ink = Style {
                    underline: 1,
                    ..ink.clone()
                };
                &focused_ink
            } else {
                ink
            };
            button.paint(frame, local, ink, state, graphical);
        }
    }
}

/// Reusable, shadowless face materials for one host cell size and palette.
#[derive(Clone, Copy)]
pub struct Materials {
    enabled: [DecorationStyle; 3],
    disabled: Option<DecorationStyle>,
}

impl Materials {
    /// Use the same RGB accent supplied as text ink in plain mode. The framework
    /// derives the three faces. Radius and bevel thickness use physical pixels.
    pub fn new(ink: [u8; 3], radius_px: u32, bevel_milli: u32, highlight: u16, shade: u16) -> Self {
        let enabled = [State::Idle, State::Hover, State::Pressed].map(|state| {
            let face = state.face(ink);
            DecorationStyle {
                kind: if state == State::Pressed {
                    DecorationKind::ButtonPressed
                } else {
                    DecorationKind::ButtonRaised
                },
                background: face,
                surface: face,
                foreground: [255; 3],
                mark: None,
                mark_width_milli: 0,
                mark_frame_px: None,
                transparent_left_gutter: false,
                inset_px: [0; 2],
                outset_px: [0; 2],
                radius_px,
                sigma_milli: 1,
                offset_milli: [0; 2],
                shadow_opacity_milli: 0,
                lip_width_milli: bevel_milli,
                lip_highlight_milli: highlight.min(1000),
                lip_shade_milli: shade.min(1000),
            }
        });
        Self {
            enabled,
            disabled: None,
        }
    }

    /// Add a muted, non-interactive face using the same radius and bounds as
    /// the enabled faces. Supply its fill color independently of the text ink.
    pub fn with_disabled(mut self, ink: [u8; 3]) -> Self {
        let idle = self.enabled[State::Idle as usize];
        self.disabled = Some(DecorationStyle {
            background: ink,
            surface: ink,
            lip_highlight_milli: idle.lip_highlight_milli / 2,
            lip_shade_milli: idle.lip_shade_milli / 2,
            ..idle
        });
        self
    }

    /// Optional disabled face to request through the same graphics worker.
    pub fn disabled_style(&self) -> Option<DecorationStyle> {
        self.disabled
    }

    /// Enabled materials to request together through the existing graphics worker.
    pub fn styles(&self) -> &[DecorationStyle; 3] {
        &self.enabled
    }

    /// Append a prepared, below-text button face entirely inside its hitbox.
    /// Reserves 64 placement IDs from `base`. Returns false when unavailable.
    pub fn place(
        &self,
        graphics: &SvgGraphics,
        frame: &mut Frame,
        rect: Rect,
        state: State,
        base: u32,
    ) -> bool {
        let style = if state == State::Disabled {
            let Some(style) = self.disabled else {
                return false;
            };
            style
        } else {
            self.enabled[state as usize]
        };
        rect.height == 1 && place_control_face(graphics, frame, rect, style, base)
    }
}

pub(crate) fn place_control_face(
    graphics: &SvgGraphics,
    frame: &mut Frame,
    rect: Rect,
    style: DecorationStyle,
    base: u32,
) -> bool {
    let [cw, ch] = [frame.size.cell_width, frame.size.cell_height].map(i64::from);
    if !graphics.is_enabled()
        || rect.width == 0
        || rect.height == 0
        || !(4..=512).contains(&cw)
        || !(6..=512).contains(&ch)
    {
        return false;
    }
    let [left, top, right, bottom] = [
        i64::from(rect.x) * cw,
        i64::from(rect.y) * ch,
        (i64::from(rect.x) + i64::from(rect.width)) * cw,
        (i64::from(rect.y) + i64::from(rect.height)) * ch,
    ];
    let clip_px = [left, top, right, bottom].map(|edge| edge as u32);
    // A one-cell face may need the full width to preserve the shared radius.
    let minimum_width = 2 * (i64::from(style.inset_px[0]) + i64::from(style.radius_px));
    let inset_x = (cw / 4).min((right - left - minimum_width).max(0) / 2);
    graphics.decorate_window_with_geometry(
        frame,
        rect,
        style,
        base,
        &[],
        DecorationGeometry {
            bounds_px: [left + inset_x, top + 1, right - inset_x, bottom - 1],
            clip_px,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_caption_geometry_matches_across_modes_and_clips_at_graphemes() {
        let icon = "\u{f01da}";
        let button = Button::icon_caption(icon, "A界B");
        let rect = Rect {
            x: 2,
            y: 0,
            width: button.width(),
            height: 1,
        };
        let size = bkpr_protocol::Size {
            cols: rect.x + rect.width + 1,
            rows: 1,
            cell_width: 8,
            cell_height: 16,
        };
        let ink = crate::default_style();
        for graphical in [false, true] {
            let mut frame = crate::blank(size);
            button.paint(&mut frame, rect, &ink, State::Idle, graphical);
            let cells = &frame.rows[0].cells[usize::from(rect.x)..];
            assert_eq!(cells[1].text, icon);
            assert_eq!(cells[2].text, " ");
            assert_eq!(cells[3].text, "A");
            assert_eq!(cells[4].text, "界");
            assert_eq!(cells[5].width, 0);
            assert_eq!(cells[6].text, "B");

            let mut narrow = crate::blank(size);
            let bounds = Rect { width: 4, ..rect };
            button.paint(&mut narrow, bounds, &ink, State::Idle, graphical);
            let cells = &narrow.rows[0].cells[usize::from(rect.x)..];
            assert_eq!(cells[1].text, "A");
            assert_eq!(cells[2].text, " ");
            assert_eq!(cells[4].text, " ");
        }
    }

    #[test]
    fn compact_graphical_icon_uses_only_the_bracket_budget() {
        let icon = "\u{f021f}";
        let button = Button::graphical_icon_caption(icon, "Image 1");
        let rect = Rect {
            x: 1,
            y: 0,
            width: button.width(),
            height: 1,
        };
        let size = bkpr_protocol::Size {
            cols: rect.width + 2,
            rows: 1,
            cell_width: 8,
            cell_height: 16,
        };
        let mut frame = crate::blank(size);
        text(&mut frame, 0, 0, "A", false);
        text(&mut frame, rect.x + rect.width, 0, "B", false);
        let ink = crate::default_style();
        for (graphical, expected) in [(true, "\u{f021f} Image 1"), (false, "[Image 1]")] {
            button.paint(&mut frame, rect, &ink, State::Idle, graphical);
            let line: String = frame.rows[0]
                .cells
                .iter()
                .map(|cell| cell.text.as_str())
                .collect();
            assert_eq!(line, format!("A{expected}B"));
        }
    }

    #[test]
    fn disabled_face_keeps_the_caller_ink_and_label_column() {
        let size = bkpr_protocol::Size {
            cols: 9,
            rows: 1,
            cell_width: 8,
            cell_height: 16,
        };
        let rect = Rect {
            x: 2,
            y: 0,
            width: 5,
            height: 1,
        };
        let foreground = [110, 120, 130];
        let ink = Style {
            foreground,
            foreground_source: ColorSource::Rgb(foreground),
            ..crate::default_style()
        };
        let button = Button::new("OK");
        let mut frame = crate::blank(size);
        button.paint(&mut frame, rect, &ink, State::Disabled, false);
        assert_eq!(frame.rows[0].cells[2].text, "[");
        assert_eq!(frame.rows[0].cells[3].text, "O");
        assert!(frame.rows[0].cells[3].style.faint);

        button.paint(&mut frame, rect, &ink, State::Disabled, true);
        let cells = &frame.rows[0].cells;
        assert_eq!(cells[2].text, " ");
        assert_eq!(cells[3].text, "O");
        assert_eq!(
            cells[3].style.foreground_source,
            ColorSource::Rgb(foreground)
        );
        assert!(!cells[3].style.faint);
        assert!(!cells[3].style.inverse);
    }
}
