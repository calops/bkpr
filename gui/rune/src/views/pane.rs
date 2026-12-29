//! One live pane: terminal header, terminal well, input status and composer.

use crate::app::AppState;
use crate::appearance::GlassBlur;
use crate::back::BackLayer;
use crate::fonts::CellMetrics;
use crate::icons;
use crate::model::{InputState, Occurrence, PaneIdentity, PaneView, SubmitFate};
use crate::terminal::Theme;
use crate::theme::{self, Palette, ansi16};
use crate::ui::{
    BLOCK_ROUNDING, Blur, COMPOSER_RIM, ComposerText, PILL_HEIGHT, back_button, body,
    composer_action, composer_bubble, composer_editor, mono, pill, sans, server_name,
};
use crate::views::Insets;
use bkpr_foreground_transport::{PaneInput, Size};
use rune::{El, Key, KeyEvent, TextEdit, Tx, col, row, text};

/// Height of the page's header.
const HEADER: f32 = 60.0;
/// Distances from the well to the header and to what is below it.
const WELL_MARGINS: (f32, f32) = (3.0, 7.0);
/// The hairline under the terminal, which stays when there is no room for a row of it.
const WELL_EDGE: f32 = 1.0;
/// Height of a warning about input.
const INPUT_STATUS: f32 = 40.0;
/// Padding around the composer, and its distance from a kept line.
const COMPOSER_PADDING: f32 = 12.0;
const KEPT_GAP: f32 = 6.0;

/// Rim and padding between the well's edge and the terminal grid.
const WELL_PADDING: f32 = 5.0;
/// Width of the breadcrumb's "›" on Android, rounded up to whole points.
const SEPARATOR_WIDTH: f32 = 5.0;

/// Key of the terminal, which takes focus while a hardware keyboard types into it.
pub const WELL: &str = "terminal-well";

/// Most panes whose unsent text is held. Another pane gets an editor once there is room again.
pub(crate) const HELD_PANES: usize = 16;

/// What is known of a line that is no longer in the editor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Kept {
    /// Submitted; its receipt is still to come.
    Submitted,
    /// The receipt did not confirm that all of it was sent.
    Settled(SubmitFate),
    /// Never submitted: the user took the kept line back in its place.
    Aside,
}

struct KeptLine {
    id: Occurrence,
    text: String,
    state: Kept,
}

/// The line being typed for one pane, and the one kept beside it. While what became of the kept
/// one is open, no other line is submitted that would need its place.
struct PaneLine {
    id: Occurrence,
    owner: PaneIdentity,
    edit: TextEdit,
    kept: Option<KeptLine>,
}

impl PaneLine {
    /// Keep an unfinished word, and end what must not outlive the page: the input method's mark
    /// and the focus, which would open the soft keyboard when the line is drawn again.
    fn rest(&mut self) {
        self.edit.finish_composition();
        self.edit.clear_composing_region();
        self.edit.focused = false;
    }

    fn vacant(&self) -> bool {
        self.edit.text.is_empty() && !self.edit.is_composing()
    }

    /// Whether submitting what is typed has to wait until the kept line is taken back, discarded
    /// or settled. Return alone never does, as it leaves nothing to keep, and for a `pending`
    /// submission the model says so itself.
    fn waits(&self, pending: Option<Occurrence>) -> bool {
        !self.vacant()
            && (self.kept.as_ref())
                .is_some_and(|kept| kept.state != Kept::Aside && Some(kept.id) != pending)
    }
}

/// The terminal lines typed for each pane. A line stays with the exact pane it was typed for and
/// leaves only by a confirmed submission or the user's own action; nothing here sends anything.
/// With [`HELD_PANES`] of them, a pane without one gets no editor until the user makes room.
#[derive(Default)]
pub struct PaneLines {
    /// The longest unvisited first; the shown pane's line is the last one.
    lines: Vec<PaneLine>,
    shown: bool,
    /// Takes what a page that is gone still types.
    spare: TextEdit,
}

impl PaneLines {
    /// Show the line of `pane`, putting the one shown before to rest.
    pub fn follow(&mut self, pane: Option<&PaneView>) {
        let same = match (self.shown(), pane) {
            (Some(line), Some(pane)) => line.owner.is(pane),
            (shown, pane) => shown.is_none() && pane.is_none(),
        };
        if same {
            return;
        }
        if let Some(line) = self.lines.last_mut().filter(|_| self.shown) {
            line.rest();
        }
        self.lines
            .retain(|line| !line.vacant() || line.kept.is_some());
        self.shown = false;
        let Some(pane) = pane else {
            return;
        };
        let mut line = match self.lines.iter().position(|line| line.owner.is(pane)) {
            Some(at) => self.lines.remove(at),
            None if self.lines.len() >= HELD_PANES => return,
            None => PaneLine {
                id: Occurrence::fresh(),
                owner: PaneIdentity::of(pane),
                edit: TextEdit::new(""),
                kept: None,
            },
        };
        line.rest();
        self.lines.push(line);
        self.shown = true;
    }

    /// The line to give up for the pane shown without one.
    fn oldest(&self) -> Option<&PaneLine> {
        self.lines.first().filter(|_| !self.shown)
    }

    /// Forget all the text of the line `id`, as the user asked.
    fn give_up(&mut self, id: Occurrence) {
        if self.oldest().is_some_and(|line| line.id == id) {
            self.lines.remove(0);
        }
    }

    fn shown(&self) -> Option<&PaneLine> {
        self.lines.last().filter(|_| self.shown)
    }

    fn shown_as(&mut self, id: Occurrence) -> Option<&mut PaneLine> {
        let shown = self.shown;
        (self.lines.last_mut()).filter(|line| shown && line.id == id)
    }

    /// The editor of the shown pane.
    pub fn editor(&self) -> Option<&TextEdit> {
        self.shown().map(|line| &line.edit)
    }

    /// Replace the shown pane's line with `text`, as typing it would.
    pub fn type_text(&mut self, text: &str) {
        if let Some(line) = self.lines.last_mut().filter(|_| self.shown) {
            line.edit = TextEdit::new(text);
        }
    }

    /// The editor `id`, even after its page went, and never another pane's.
    fn editor_mut(&mut self, id: Occurrence) -> &mut TextEdit {
        match self.lines.iter_mut().find(|line| line.id == id) {
            Some(line) => &mut line.edit,
            None => {
                self.spare = TextEdit::new("");
                &mut self.spare
            }
        }
    }

    /// Take what became of the line submitted as `id`. One that was not sent returns to its own
    /// editor if nothing else was typed there; otherwise it is kept beside it.
    pub fn settle(&mut self, id: Occurrence, fate: SubmitFate) {
        let submitted = |line: &&mut PaneLine| line.kept.as_ref().is_some_and(|kept| kept.id == id);
        let Some(line) = self.lines.iter_mut().find(submitted) else {
            return;
        };
        let returns = fate == SubmitFate::NotSent && line.vacant();
        if returns || fate == SubmitFate::Accepted {
            if let Some(kept) = line.kept.take().filter(|_| returns) {
                line.edit.replace_text(kept.text);
            }
        } else if let Some(kept) = &mut line.kept {
            kept.state = Kept::Settled(fate);
        }
    }

    /// Take the line `id` kept beside the editor `line` back into it, and keep what is typed there
    /// in its place.
    fn restore(&mut self, line: Occurrence, id: Occurrence) {
        let Some(line) = self.shown_as(line) else {
            return;
        };
        let Some(kept) = line.kept.take_if(|kept| kept.id == id) else {
            return;
        };
        line.edit.finish_composition();
        if !line.edit.text.is_empty() {
            line.kept = Some(KeptLine {
                id: Occurrence::fresh(),
                text: line.edit.text.clone(),
                state: Kept::Aside,
            });
        }
        line.edit.replace_text(kept.text);
    }

    /// Forget the line `id` kept beside the editor `line`.
    fn discard(&mut self, line: Occurrence, id: Occurrence) {
        if let Some(line) = self.shown_as(line) {
            line.kept.take_if(|kept| kept.id == id);
        }
    }
}

/// How a kept line is introduced, or `None` while its receipt may still come.
fn kept_label(kept: &KeptLine, pending: Option<Occurrence>) -> Option<String> {
    let known = match kept.state {
        Kept::Submitted if pending == Some(kept.id) => return None,
        Kept::Submitted | Kept::Settled(SubmitFate::Unknown) => "Delivery unknown",
        Kept::Settled(SubmitFate::TextOnly) => "Enter not sent",
        Kept::Settled(SubmitFate::EnterUnknown) => "Enter unconfirmed",
        Kept::Settled(SubmitFate::NotSent | SubmitFate::Accepted) => "Not sent",
        Kept::Aside => "Set aside",
    };
    Some(format!("{known}: {}", kept.text))
}

/// The breadcrumb of a pane or chat: a server glyph and session › workspace, then the pane title.
pub fn breadcrumb(
    session: &str,
    workspace: &str,
    pane: Option<&str>,
    offline: bool,
    p: &Palette,
) -> El {
    let has_pane = pane.is_some();
    let crumbs = row()
        .w_full()
        .gap(6.0)
        .center_y()
        .child(server_name(
            text(session.to_owned())
                .font(sans(if has_pane { 12.0 } else { 13.0 }, 400.0))
                .color(p.muted)
                .truncate()
                .max_w(160.0)
                .pr(BLOCK_ROUNDING),
            offline,
            p,
        ))
        .child(
            text("›")
                .font(sans(14.0, 400.0))
                .color(p.muted)
                .min_w(SEPARATOR_WIDTH)
                .a11y_hidden(),
        )
        .child(
            text(workspace.to_owned())
                .font(mono(
                    if has_pane { 12.0 } else { 14.0 },
                    if has_pane { 400.0 } else { 700.0 },
                ))
                .color(if has_pane { p.muted } else { p.ink })
                .truncate()
                .grow(1.0)
                .min_w(0.0),
        );
    let column = col().grow(1.0).min_w(0.0);
    let Some(pane) = pane else {
        return column.justify_center().child(crumbs);
    };
    let half = theme::BACK_SIZE / 2.0;
    column
        .h(theme::BACK_SIZE)
        .pt(3.0)
        .pl(13.0)
        .child(crumbs.h(half - 3.0))
        .child(
            row().w_full().h(half - 3.0).center_y().child(
                text(pane.to_owned())
                    .key("pane-title")
                    .font(mono(14.0, 700.0))
                    .color(p.ink)
                    .min_w(0.0)
                    .truncate(),
            ),
        )
}

/// Map a hardware key, or the `repeat` of a held one, to pane input.
pub fn key_input(event: &KeyEvent, repeat: bool) -> Option<PaneInput> {
    let mods = event.mods;
    let ctrl = mods.ctrl || (mods.cmd && !cfg!(target_os = "macos"));
    let modified = ctrl || mods.alt || mods.logo;
    let modifiers = u16::from(mods.shift)
        | (u16::from(ctrl) << 1)
        | (u16::from(mods.alt) << 2)
        | (u16::from(mods.logo) << 3);
    let named = |key: &str| PaneInput::Key {
        key: key.into(),
        modifiers,
        repeat,
    };
    match &event.key {
        Key::Text(text) if !modified => Some(PaneInput::Text(text.clone())),
        Key::Text(text) => shortcut(text).map(named),
        Key::Command(c) => shortcut(&c.to_string()).map(|key| PaneInput::Key {
            key: key.into(),
            modifiers: modifiers | 2,
            repeat,
        }),
        Key::Enter => Some(named("Enter")),
        Key::Tab => Some(named("Tab")),
        Key::Escape => Some(named("Escape")),
        Key::Backspace => Some(named("Backspace")),
        Key::Delete => Some(named("Delete")),
        Key::Insert => Some(named("Insert")),
        Key::Home => Some(named("Home")),
        Key::End => Some(named("End")),
        Key::PageUp => Some(named("PageUp")),
        Key::PageDown => Some(named("PageDown")),
        Key::Up => Some(named("ArrowUp")),
        Key::Down => Some(named("ArrowDown")),
        Key::Left => Some(named("ArrowLeft")),
        Key::Right => Some(named("ArrowRight")),
        Key::Function(n @ 1..=24) => Some(named(&format!("F{n}"))),
        _ => None,
    }
}

fn shortcut(text: &str) -> Option<&'static str> {
    const LETTERS: [&str; 26] = [
        "KeyA", "KeyB", "KeyC", "KeyD", "KeyE", "KeyF", "KeyG", "KeyH", "KeyI", "KeyJ", "KeyK",
        "KeyL", "KeyM", "KeyN", "KeyO", "KeyP", "KeyQ", "KeyR", "KeyS", "KeyT", "KeyU", "KeyV",
        "KeyW", "KeyX", "KeyY", "KeyZ",
    ];
    const DIGITS: [&str; 10] = [
        "Digit0", "Digit1", "Digit2", "Digit3", "Digit4", "Digit5", "Digit6", "Digit7", "Digit8",
        "Digit9",
    ];
    let mut chars = text.chars();
    let (Some(c), None) = (chars.next(), chars.next()) else {
        return None;
    };
    Some(match c {
        'a'..='z' => LETTERS[c as usize - 'a' as usize],
        'A'..='Z' => LETTERS[c as usize - 'A' as usize],
        '0'..='9' => DIGITS[c as usize - '0' as usize],
        ' ' => "Space",
        '`' | '~' => "Backquote",
        '-' | '_' => "Minus",
        '=' | '+' => "Equal",
        '[' | '{' => "BracketLeft",
        ']' | '}' => "BracketRight",
        '\\' | '|' => "Backslash",
        ';' | ':' => "Semicolon",
        '\'' | '"' => "Quote",
        ',' | '<' => "Comma",
        '.' | '>' => "Period",
        '/' | '?' => "Slash",
        '!' => "Digit1",
        '@' => "Digit2",
        '#' => "Digit3",
        '$' => "Digit4",
        '%' => "Digit5",
        '^' => "Digit6",
        '&' => "Digit7",
        '*' => "Digit8",
        '(' => "Digit9",
        ')' => "Digit0",
        _ => return None,
    })
}

/// Submit the line `id` once. It leaves the editor as soon as it is queued, so the next one can
/// be typed, and is kept until its receipt says that it was sent. A line set aside for it returns.
fn submit_line(s: &mut AppState, id: Occurrence) {
    if let Some(line) = s.lines.shown_as(id) {
        line.edit.finish_composition();
        let text = line.edit.text.clone();
        let pending = s.model.pane.as_ref().and_then(|pane| pane.submitting);
        if !line.waits(pending)
            && let Some(receipt) = s.model.submit_line(text.clone())
            && !text.is_empty()
        {
            let submitted = KeptLine {
                id: receipt,
                text,
                state: Kept::Submitted,
            };
            let aside = line.kept.replace(submitted);
            (line.edit).replace_text(aside.map(|aside| aside.text).unwrap_or_default());
        }
    }
    s.flush();
}

/// The recessed terminal paper: content padded from its edge under a shade cast by the header.
fn paper(content: El, cell: CellMetrics, p: &Palette) -> El {
    let shade = rune::el()
        .h(7.0)
        .pin(Some(0.0), Some(-7.0), Some(0.0), None)
        .fill(p.backdrop)
        .shadow(1.0, 5.0, rune::Color::BLACK.alpha(0.65));
    col()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .padding(WELL_PADDING)
        .fill(p.inset)
        .clip_rounded(theme::CARD_RADIUS)
        .radius(theme::CARD_RADIUS)
        .child(
            col()
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .clip_soft(0.0)
                .on_layout(move |s: &mut AppState, [_, _, w, h]: [f32; 4]| {
                    // Whole device pixels, with a hundredth of slack for layout rounding.
                    let fit = |points: f32, pixels: u32| {
                        ((points * cell.scale + 0.01) / pixels as f32) as u16
                    };
                    let size = Size {
                        cols: fit(w, cell.width_px).clamp(1, 500),
                        rows: fit(h, cell.height_px).clamp(1, 300),
                        cell_width: cell.width_px,
                        cell_height: cell.height_px,
                    };
                    s.act(|model| model.pane_viewport(size));
                })
                .child(content),
        )
        .child(shade)
}

/// The terminal page.
pub fn pane(s: &AppState, p: &Palette, insets: Insets, cell: CellMetrics) -> El {
    let Some(pane) = &s.model.pane else {
        return col();
    };
    pane.terminal.set_theme(Theme::new(
        ansi16(p.dark),
        p.terminal_paper(),
        p.terminal_ink(),
    ));
    // The terminal overlaps no glass. Rune's own blur batches the back button's with the
    // composer's if nothing is painted between them; Android's takes what is painted before both
    // for the page, and redraws only that.
    let beside_glass = if p.blur == GlassBlur::Rune { 1 } else { -1 };
    let header = row()
        .key("terminal-header")
        .w_full()
        .h(HEADER)
        .px(theme::BACK_INSET)
        .pt(8.0)
        .gap(8.0)
        .items_start()
        .child(back_button(
            "Back to workspaces",
            p,
            Blur::Own,
            s.closes(BackLayer::Page),
        ))
        .child(breadcrumb(
            &pane.session_name,
            &pane.workspace_name,
            Some(&pane.title),
            s.model.remote_offline(&pane.remote),
            p,
        ));
    let shown = (!pane.paused)
        .then(|| pane.terminal.element(cell))
        .flatten();
    let presented = shown.is_some();
    let well_content = match shown {
        Some(grid) => col().child(grid.key("terminal")),
        None => {
            let message = pane.message().unwrap_or("Connecting to pane…").to_owned();
            let mut waiting = col().w_full().h_full().px(16.0).gap(12.0).center().child(
                text(message)
                    .key("pane-message")
                    .font(sans(15.0, 400.0))
                    .color(p.ink)
                    .wrap_anywhere()
                    .align(rune::Align::Center),
            );
            if pane.paused {
                waiting = waiting.child(row().child(pill(
                    "resume-pane",
                    None,
                    "Resume watching",
                    false,
                    true,
                    p,
                    |s: &mut AppState| s.act(|model| model.resume_pane()),
                )));
            }
            waiting
        }
    };
    let enabled = pane.input == InputState::Enabled && !pane.paused;
    let refusal = match pane.input {
        InputState::Refused(refusal) if !pane.paused => Some(refusal),
        _ => None,
    };
    let well = col()
        .key(WELL)
        .role("terminal")
        .label(format!("Terminal {}", pane.title))
        // After a refusal it keeps the keyboard, so that no key does something else instead.
        .focusable(enabled || refusal.is_some())
        .no_focus_ring()
        .grow(1.0)
        .min_h(0.0)
        .mx(6.0)
        .mt(WELL_MARGINS.0)
        .mb(WELL_MARGINS.1)
        // The edge shows as a hairline under the paper.
        .pb(WELL_EDGE)
        .radius(theme::CARD_RADIUS)
        .fill(p.ink.alpha(if p.dark { 0.13 } else { 0.30 }))
        .paint_order(beside_glass)
        .on_press(|s: &mut AppState| s.act(|model| model.activate_pane()))
        .on_key(|s: &mut AppState, event: &KeyEvent, tx: &mut Tx| {
            let (key, repeat) = (tx.physical_key(), tx.key_repeat());
            let Some(input) = key_input(event, repeat) else {
                return false;
            };
            s.act(|model| {
                model.pane_key(input, key, repeat);
            });
            true
        })
        .child(paper(well_content, cell, p));
    let mut page = col().w_full().h_full().child(header).child(well);
    // What is left for the composer once the terminal has given up its rows.
    let mut room = insets.height - HEADER - WELL_MARGINS.0 - WELL_EDGE - WELL_MARGINS.1;
    if let Some(notice) = pane.message()
        && presented
    {
        let height = if refusal.is_some() {
            PILL_HEIGHT
        } else {
            INPUT_STATUS
        };
        room -= height;
        // The line can be checked once it is shown and every receipt for earlier input is in.
        let settled = pane.running && pane.pending == 0;
        let resume = refusal.map(|refusal| {
            let resume = move |s: &mut AppState| s.act(|model| model.continue_input(refusal));
            // Never reached by keys still being typed.
            pill(
                &format!("continue-input-{refusal}"),
                None,
                "Continue",
                false,
                settled,
                p,
                resume,
            )
            .tab_index(-1)
            .shrink_by(0.0)
        });
        page = page.child(
            row()
                .key("input-status")
                .paint_order(beside_glass)
                .w_full()
                .h(height)
                .px(12.0)
                .gap(8.0)
                .center_y()
                .child(
                    body(notice, 13.0, p.secondary)
                        .key("pane-status")
                        .role("status")
                        .max_lines(2)
                        .grow(1.0)
                        .min_w(0.0),
                )
                .children(resume),
        );
    }
    let composes = !pane.paused && pane.running && !s.model.hardware_keyboard;
    if composes && let Some(oldest) = s.lines.oldest() {
        let id = oldest.id;
        let give_up = move |s: &mut AppState| {
            s.lines.give_up(id);
            s.flush();
        };
        // One pane's text is never shown in another, not even to discard it.
        let label = "Discard oldest pane draft";
        page = page.child(
            col()
                .key("lines-full")
                .w_full()
                .padding(12.0)
                .gap(6.0)
                .items_end()
                .child(
                    text(format!("{HELD_PANES} panes hold unsent text"))
                        .key("lines-full-status")
                        .role("status")
                        .font(sans(13.0, 400.0))
                        .color(p.secondary),
                )
                .child(
                    row().max_w_full().child(
                        pill("discard-oldest", None, label, false, true, p, give_up)
                            .min_w(0.0)
                            .shrink(),
                    ),
                ),
        );
    }
    if composes && let Some(line) = s.lines.shown() {
        let id = line.id;
        let editor = composer_editor(
            &line.edit,
            "line",
            "Type into pane",
            ComposerText::Literal,
            enabled,
            p,
            move |s: &mut AppState| s.lines.editor_mut(id),
        )
        .on_submit(move |s: &mut AppState, tx: &mut Tx| {
            // A held Return submits once.
            if !tx.key_repeat() {
                submit_line(s, id);
            }
        });
        let send = composer_action(
            "send-line",
            &icons::SEND,
            "Enter",
            true,
            enabled && pane.submitting.is_none() && !line.waits(None),
            p,
            move |s: &mut AppState| submit_line(s, id),
        );
        let kept = line.kept.as_ref().and_then(|kept| {
            let (label, kept) = (kept_label(kept, pane.submitting)?, kept.id);
            let restore = move |s: &mut AppState| s.lines.restore(id, kept);
            let discard = move |s: &mut AppState| s.lines.discard(id, kept);
            Some(
                row()
                    .key(format!("kept-{kept}"))
                    .max_w_full()
                    .gap(6.0)
                    .center_y()
                    .child(
                        pill("restore-line", None, &label, false, true, p, restore)
                            .min_w(0.0)
                            .shrink(),
                    )
                    .child(
                        pill("discard-line", None, "Discard", false, true, p, discard)
                            .shrink_by(0.0),
                    ),
            )
        });
        room -= 2.0 * COMPOSER_PADDING + COMPOSER_RIM;
        if kept.is_some() {
            room -= PILL_HEIGHT + KEPT_GAP;
        }
        page = page.child(
            // Keyed by the line, so no focus or input method of one pane reaches another's.
            col()
                .key(format!("composer-{id}"))
                .w_full()
                .padding(COMPOSER_PADDING)
                .gap(KEPT_GAP)
                .items_end()
                .children(kept)
                .child(composer_bubble(editor, room, vec![send], Vec::new(), p)),
        );
    }
    page
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::Mods;

    fn event(key: Key, mods: Mods) -> KeyEvent {
        KeyEvent { key, mods }
    }

    #[test]
    fn hardware_keys_send_terminal_codes() {
        let none = Mods::default();
        assert!(matches!(
            key_input(&event(Key::Text("a".into()), none), false),
            Some(PaneInput::Text(text)) if text == "a"
        ));
        let ctrl = Mods {
            ctrl: true,
            cmd: true,
            ..Mods::default()
        };
        assert!(matches!(
            key_input(&event(Key::Command('c'), ctrl), true),
            Some(PaneInput::Key { key, modifiers: 2, repeat: true }) if key == "KeyC"
        ));
        let shift = Mods {
            shift: true,
            ..Mods::default()
        };
        assert!(matches!(
            key_input(&event(Key::Tab, shift), true),
            Some(PaneInput::Key { key, modifiers: 1, repeat: true }) if key == "Tab"
        ));
        assert!(matches!(
            key_input(&event(Key::Up, none), false),
            Some(PaneInput::Key { key, modifiers: 0, repeat: false }) if key == "ArrowUp"
        ));
    }
}
