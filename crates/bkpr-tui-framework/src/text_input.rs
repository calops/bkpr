//! Bounded grapheme-safe editor; applications own key bindings and byte limits.
//! Oversized insertions are rejected atomically, never truncated.

use std::borrow::Cow;
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;

/// Grapheme editing or caret movement within a text value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditAction {
    /// Moves to the preceding grapheme boundary.
    Left,
    /// Moves to the following grapheme boundary.
    Right,
    /// Moves to the start of the current logical line.
    Home,
    /// Moves to the end of the current logical line.
    End,
    /// Moves backward over whitespace and one word.
    WordLeft,
    /// Moves forward over whitespace and one word.
    WordRight,
    /// Removes the preceding grapheme.
    Backspace,
    /// Removes the following grapheme.
    Delete,
    /// Removes whitespace and one word before the caret, crossing to the
    /// previous line when the caret is at the start of a line.
    DeletePreviousWord,
    /// Removes text from the start of the current line to the caret.
    DeleteToLineStart,
    /// Removes text from the caret to the end of the current line.
    DeleteToLineEnd,
    /// Removes all content and clears any insertion error.
    Clear,
}

/// UTF-8 byte-bounded editor with a grapheme-aligned caret.
#[derive(Clone, Debug)]
pub struct TextInput {
    /// Edited content; direct writes bypass sanitization and the byte bound.
    pub value: String,
    /// UTF-8 byte offset at a grapheme or declared atom boundary, not a column.
    pub cursor: usize,
    limit: usize,
    multiline: bool,
    error: Option<String>,
}
impl TextInput {
    /// Creates an editor with the caret at the end, replacing controls with spaces.
    /// If sanitized content exceeds `limit` bytes, starts empty with an error.
    pub fn new(value: String, limit: usize) -> Self {
        if value.len() <= limit && !value.chars().any(char::is_control) {
            let cursor = value.len();
            return Self {
                value,
                cursor,
                limit,
                multiline: false,
                error: None,
            };
        }
        let mut input = Self {
            value: String::new(),
            cursor: 0,
            limit,
            multiline: false,
            error: None,
        };
        input.insert(&value);
        input
    }
    /// Creates an empty editor accepting line feeds in addition to printable text.
    /// Other controls are replaced with spaces, as in a single-line field.
    pub fn multiline(limit: usize) -> Self {
        Self {
            value: String::new(),
            cursor: 0,
            limit,
            multiline: true,
            error: None,
        }
    }
    /// Returns the last rejected-insertion error, cleared by successful edits.
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Replaces controls with spaces before checking the byte bound. On failure
    /// both value and cursor remain exactly unchanged. Returns content change.
    pub fn insert(&mut self, text: &str) -> bool {
        self.insert_with_range(text).is_some()
    }

    /// Inserts at the caret and returns the exact inserted byte range in the new
    /// value. An empty or rejected insertion returns `None` and leaves the caret
    /// and value unchanged.
    pub fn insert_with_range(&mut self, text: &str) -> Option<Range<usize>> {
        let cursor = self.normalized_cursor();
        self.replace_range(cursor..cursor, text)
    }

    /// Replaces a UTF-8 byte range, applying the same sanitization and byte bound
    /// as insertion. Returns the new byte range before caret realignment, or
    /// `None` for a rejected or empty edit.
    ///
    /// # Panics
    ///
    /// Panics if an accepted replacement uses an invalid UTF-8 byte range.
    pub fn replace_range(&mut self, range: Range<usize>, text: &str) -> Option<Range<usize>> {
        self.replace_range_with_atomic_ranges(range, text, std::iter::empty())
    }

    /// Replaces bytes as in [`Self::replace_range`], keeping the resulting caret out of
    /// unchanged atomic ranges, even when Unicode would join a grapheme across their edges.
    /// The caller supplies disjoint, nonempty UTF-8 ranges in the old value. The edit
    /// may replace whole atoms but must not split them.
    ///
    /// # Panics
    ///
    /// Panics if an accepted replacement uses an invalid UTF-8 byte range.
    pub fn replace_range_with_atomic_ranges(
        &mut self,
        range: Range<usize>,
        text: &str,
        atoms: impl Iterator<Item = Range<usize>>,
    ) -> Option<Range<usize>> {
        let remaining = self
            .limit
            .saturating_sub(self.value.len().saturating_sub(range.len()));
        let Some(text) = printable(text, remaining, self.multiline) else {
            self.error = Some(format!(
                "Input exceeds the {}-byte limit; insertion rejected",
                self.limit
            ));
            return None;
        };
        if range.is_empty() && text.is_empty() {
            return None;
        }
        Some(self.replace_bytes(range, &text, atoms))
    }

    /// Returns content change only; navigation can move the cursor while false.
    pub fn edit(&mut self, action: EditAction) -> bool {
        self.edit_with_range(action).is_some()
    }

    /// Applies an action and returns the exact removed byte range in the old
    /// value. Navigation and empty deletions return `None`.
    pub fn edit_with_range(&mut self, action: EditAction) -> Option<Range<usize>> {
        self.edit_with_atomic_ranges(action, std::iter::empty())
    }

    /// Edit without splitting caller-owned tokens. Ranges must be disjoint, nonempty
    /// UTF-8 ranges in the current value. Navigation skips token interiors;
    /// deleting any part deletes the whole token.
    pub fn edit_with_atomic_ranges(
        &mut self,
        action: EditAction,
        atoms: impl Iterator<Item = Range<usize>> + Clone,
    ) -> Option<Range<usize>> {
        self.cursor = self.aligned_cursor(self.cursor, atoms.clone(), false);
        let at = self.cursor;
        let left = atoms
            .clone()
            .filter(|atom| atom.end <= at)
            .max_by_key(|atom| atom.end);
        let right = atoms
            .clone()
            .filter(|atom| atom.start >= at)
            .min_by_key(|atom| atom.start);
        let previous = || {
            let atom = left.as_ref();
            if let Some(atom) = atom.filter(|atom| atom.end == at) {
                return atom.start;
            }
            let start = atom.map_or(0, |atom| atom.end);
            self.value[start..at]
                .grapheme_indices(true)
                .next_back()
                .map_or(start, |(i, _)| start + i)
        };
        let next = || {
            let atom = right.as_ref();
            if let Some(atom) = atom.filter(|atom| atom.start == at) {
                return atom.end;
            }
            let end = atom.map_or(self.value.len(), |atom| atom.start);
            self.value[at..end]
                .graphemes(true)
                .next()
                .map_or(end, |glyph| at + glyph.len())
        };
        let mut removed = None;
        match action {
            EditAction::Home => self.cursor = self.line_start(),
            EditAction::End => self.cursor = self.line_end(),
            EditAction::Left => self.cursor = previous(),
            EditAction::Right => self.cursor = next(),
            EditAction::WordLeft => self.cursor = self.word_start(0, left.as_ref()),
            EditAction::WordRight => {
                let end = right.as_ref().map_or(self.value.len(), |atom| atom.start);
                self.cursor = word_edge(
                    self.value[at..end]
                        .grapheme_indices(true)
                        .map(|(i, g)| (at + i, g)),
                    end,
                    right.as_ref().map_or(end, |atom| atom.end),
                );
            }
            EditAction::Backspace => removed = Some(previous()..at),
            EditAction::Delete => removed = Some(at..next()),
            EditAction::DeletePreviousWord => {
                let line = self.line_start();
                let first = if at == line && line > 0 {
                    let previous_break = line - 1;
                    self.value[..previous_break]
                        .rfind('\n')
                        .map_or(0, |index| index + 1)
                } else {
                    line
                };
                removed = Some(self.word_start(first, left.as_ref())..at);
            }
            EditAction::DeleteToLineStart => removed = Some(self.line_start()..at),
            EditAction::DeleteToLineEnd => removed = Some(at..self.line_end()),
            EditAction::Clear => {
                self.error = None;
                removed = Some(0..self.value.len());
            }
        }
        if let Some(mut range) = removed.filter(|range| !range.is_empty()) {
            for atom in atoms.clone() {
                if atom.start < range.end && atom.end > range.start {
                    range.start = range.start.min(atom.start);
                    range.end = range.end.max(atom.end);
                }
            }
            self.replace_bytes(range.clone(), "", atoms);
            Some(range)
        } else {
            for atom in atoms {
                if atom.start < self.cursor && self.cursor < atom.end {
                    self.cursor = if self.cursor < at {
                        atom.start
                    } else {
                        atom.end
                    };
                    break;
                }
            }
            None
        }
    }

    fn replace_bytes(
        &mut self,
        range: Range<usize>,
        text: &str,
        atoms: impl Iterator<Item = Range<usize>>,
    ) -> Range<usize> {
        let inserted = range.start..range.start + text.len();
        self.value.replace_range(range.clone(), text);
        self.set_cursor_with_atomic_ranges(
            inserted.end,
            atoms.filter_map(|atom| {
                if atom.end <= range.start {
                    Some(atom)
                } else if atom.start >= range.end {
                    Some(
                        inserted.end + (atom.start - range.end)
                            ..inserted.end + (atom.end - range.end),
                    )
                } else {
                    None
                }
            }),
        );
        self.error = None;
        inserted
    }

    fn line_start(&self) -> usize {
        self.value[..self.cursor].rfind('\n').map_or(0, |i| i + 1)
    }

    fn line_end(&self) -> usize {
        self.value[self.cursor..]
            .find('\n')
            .map_or(self.value.len(), |i| self.cursor + i)
    }

    fn word_start(&self, first: usize, atom: Option<&Range<usize>>) -> usize {
        let atom = atom.filter(|atom| atom.start >= first);
        let start = atom.map_or(first, |atom| atom.end);
        word_edge(
            self.value[start..self.cursor]
                .grapheme_indices(true)
                .rev()
                .map(|(i, g)| (start + i + g.len(), g)),
            start,
            atom.map_or(start, |atom| atom.start),
        )
    }

    fn normalized_cursor(&self) -> usize {
        self.aligned_cursor(self.cursor, std::iter::empty(), false)
    }

    /// Moves to the first grapheme or atom boundary at or after `cursor`,
    /// clamping to the value's length. Atoms are disjoint, nonempty UTF-8
    /// ranges in the current value and define independent grapheme boundaries.
    pub fn set_cursor_with_atomic_ranges(
        &mut self,
        cursor: usize,
        atoms: impl Iterator<Item = Range<usize>>,
    ) {
        self.cursor = self.aligned_cursor(cursor, atoms, true);
    }

    fn aligned_cursor(
        &self,
        cursor: usize,
        atoms: impl Iterator<Item = Range<usize>>,
        forward: bool,
    ) -> usize {
        if cursor == 0 || cursor >= self.value.len() {
            return cursor.min(self.value.len());
        }
        let mut start = 0;
        let mut end = self.value.len();
        for atom in atoms {
            if cursor == atom.start || cursor == atom.end {
                return cursor;
            }
            if atom.start < cursor && cursor < atom.end {
                return if forward { atom.end } else { atom.start };
            }
            if atom.end < cursor {
                start = start.max(atom.end);
            } else {
                end = end.min(atom.start);
            }
        }
        let mut boundaries = self.value[start..end]
            .grapheme_indices(true)
            .map(|(index, _)| start + index);
        if forward {
            boundaries.find(|&index| index >= cursor).unwrap_or(end)
        } else {
            boundaries
                .take_while(|&index| index <= cursor)
                .last()
                .unwrap_or(start)
        }
    }
    /// Returns a single-line grapheme-aligned horizontal viewport and caret cell column.
    /// Reserves a cell for the caret, including at the end of a full-width value.
    pub fn visible(&self, columns: usize) -> (String, usize) {
        if columns == 0 {
            return (String::new(), 0);
        }
        let cursor = self.normalized_cursor();
        let mut start = cursor;
        let mut caret = 0;
        for (offset, grapheme) in self.value[..cursor].grapheme_indices(true).rev() {
            let width = unicode_width::UnicodeWidthStr::width(grapheme);
            if caret + width >= columns {
                break;
            }
            start = offset;
            caret += width;
        }
        let mut text = String::new();
        let mut used = 0;
        for grapheme in self.value[start..].graphemes(true) {
            let width = unicode_width::UnicodeWidthStr::width(grapheme);
            if used + width > columns {
                break;
            }
            text.push_str(grapheme);
            used += width;
        }
        (text, caret)
    }
}

fn word_edge<'a>(
    graphemes: impl Iterator<Item = (usize, &'a str)>,
    fallback: usize,
    empty: usize,
) -> usize {
    let mut seen_word = false;
    for (boundary, grapheme) in graphemes {
        if grapheme.starts_with(char::is_whitespace) {
            if seen_word {
                return boundary;
            }
        } else {
            seen_word = true;
        }
    }
    if seen_word { fallback } else { empty }
}

fn printable(text: &str, limit: usize, multiline: bool) -> Option<Cow<'_, str>> {
    let replace = |c: char| c.is_control() && !(multiline && c == '\n');
    if text.chars().any(replace) {
        // Reject before allocating a sanitized copy of an arbitrary-size paste.
        let mut bytes = 0;
        for c in text.chars() {
            bytes += if replace(c) { 1 } else { c.len_utf8() };
            if bytes > limit {
                return None;
            }
        }
        Some(Cow::Owned(
            text.chars()
                .map(|c| if replace(c) { ' ' } else { c })
                .collect(),
        ))
    } else {
        (text.len() <= limit).then_some(Cow::Borrowed(text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const LIMIT: usize = 64;

    #[test]
    fn adjacent_words_and_attachments_remain_separate_edit_units() {
        let token = |start: usize| std::iter::once(start..start + "[File 1]".len());
        let mut input = TextInput::multiline(LIMIT);
        input.insert("[File 1]draft");
        assert_eq!(
            input.edit_with_atomic_ranges(EditAction::DeletePreviousWord, token(0)),
            Some(8..13)
        );
        assert_eq!(input.value, "[File 1]");
        assert_eq!(
            input.edit_with_atomic_ranges(EditAction::DeletePreviousWord, token(0)),
            Some(0..8)
        );
        assert!(input.value.is_empty());

        input.insert("éword[File 1]tail");
        let before = "éword".len();
        let after = before + 8;
        input.cursor = 0;
        for expected in [before, after, input.value.len()] {
            input.edit_with_atomic_ranges(EditAction::WordRight, token(before));
            assert_eq!(input.cursor, expected);
        }
        for expected in [after, before, 0] {
            input.edit_with_atomic_ranges(EditAction::WordLeft, token(before));
            assert_eq!(input.cursor, expected);
        }
        input.cursor = after;
        assert_eq!(
            input.edit_with_atomic_ranges(EditAction::DeletePreviousWord, token(before)),
            Some(before..after)
        );
        assert_eq!(input.value, "éwordtail");
    }

    #[test]
    fn oversized_insert_preserves_content_and_cursor_atomically() {
        let mut input = TextInput::new("existing界".into(), LIMIT);
        input.edit(EditAction::Left);
        let original = (input.value.clone(), input.cursor);
        assert!(!input.insert(&"界".repeat(LIMIT)));
        assert_eq!((&input.value, input.cursor), (&original.0, original.1));
        assert!(input.error().is_some());
        assert!(input.insert("!"));
        assert!(input.error().is_none());
    }
    #[test]
    fn unicode_editing_uses_graphemes_and_navigation_is_not_a_content_change() {
        let mut input = TextInput::new("e\u{301}👩‍💻界".into(), LIMIT);
        assert!(!input.edit(EditAction::Left));
        assert!(input.edit(EditAction::Backspace));
        assert_eq!(input.value, "e\u{301}界");
        assert!(input.edit(EditAction::Delete));
        assert_eq!(input.value, "e\u{301}");
        assert!(input.edit(EditAction::Backspace));
        assert_eq!(input.value, "");
        input.insert("a");
        input.edit(EditAction::Home);
        input.insert("e\u{301}");
        assert_eq!(input.cursor, "e\u{301}".len());
    }
    #[test]
    fn viewport_keeps_caret_visible_without_splitting_graphemes() {
        let input = TextInput::new("start/界e\u{301}👩‍💻end".into(), LIMIT);
        for columns in 0..12 {
            let (text, caret) = input.visible(columns);
            assert!(crate::text_width(&text) <= columns);
            if columns > 0 {
                assert!(caret < columns);
            }
        }
        let mut input = TextInput::new("abcd".into(), LIMIT);
        input.edit(EditAction::Left);
        assert_eq!(input.visible(3), ("bcd".into(), 2));
    }
    #[test]
    fn caret_and_scroll_reserve_whole_grapheme_cell_widths() {
        for (glyph, width) in [
            ("👩‍💻", 2),
            ("✈\u{fe0f}", 2),
            ("🇫🇷", 2),
            ("e\u{301}", 1),
            ("界", 2),
            ("\u{17d8}", 3),
        ] {
            let mut input = TextInput::new(glyph.into(), LIMIT);
            assert_eq!(input.visible(width + 1), (glyph.into(), width));
            assert_eq!(input.visible(width), (String::new(), 0));
            assert!(input.insert("x"));
            assert_eq!(input.visible(width + 2), (format!("{glyph}x"), width + 1));
            input.edit(EditAction::Left);
            assert_eq!(input.visible(width + 1), (format!("{glyph}x"), width));
            assert_eq!(input.visible(width), ("x".into(), 0));
            input.edit(EditAction::Backspace);
            assert_eq!(input.value, "x");
            assert_eq!(input.cursor, 0);
        }
    }
    #[test]
    fn controls_never_escape_and_exact_limit_is_accepted() {
        let mut input = TextInput::new("a\n\u{1b}b".into(), LIMIT);
        assert_eq!(input.value, "a  b");
        input.edit(EditAction::Clear);
        assert!(input.insert(&"x".repeat(LIMIT)));
        assert!(!input.insert("y"));
        assert_eq!(input.value.len(), LIMIT);
    }

    #[test]
    fn multiline_commands_use_logical_lines_and_report_exact_removed_bytes() {
        let mut input = TextInput::multiline(LIMIT);
        let before = "first\n";
        let prefix = "界 ";
        let word = "👩‍💻 \u{2003}";
        let start = before.len();
        let word_start = start + prefix.len();
        let word_end = word_start + word.len();
        assert!(input.insert(&format!("{before}{prefix}{word}tail\nlast")));

        input.cursor = word_end;
        assert_eq!(
            input.edit_with_range(EditAction::DeletePreviousWord),
            Some(word_start..word_end)
        );
        assert_eq!(input.value, "first\n界 tail\nlast");
        assert_eq!(input.cursor, word_start);
        assert_eq!(
            input.edit_with_range(EditAction::DeleteToLineStart),
            Some(start..word_start)
        );
        assert_eq!(input.cursor, start);
        assert_eq!(
            input.edit_with_range(EditAction::DeletePreviousWord),
            Some(0..start)
        );
        assert_eq!(input.value, "tail\nlast");
        assert_eq!(input.cursor, 0);
        assert_eq!(input.edit_with_range(EditAction::DeletePreviousWord), None);
        assert_eq!(input.edit_with_range(EditAction::End), None);
        assert_eq!(input.cursor, "tail".len());
        assert_eq!(input.edit_with_range(EditAction::DeleteToLineEnd), None);
        assert_eq!(input.edit_with_range(EditAction::Home), None);
        assert_eq!(input.cursor, 0);
        assert_eq!(
            input.edit_with_range(EditAction::DeleteToLineEnd),
            Some(0.."tail".len())
        );
        assert_eq!(input.value, "\nlast");
        assert_eq!(input.edit_with_range(EditAction::DeletePreviousWord), None);
    }

    #[test]
    fn previous_word_deletion_at_a_line_start_deletes_the_previous_line_word() {
        let mut input = TextInput::multiline(LIMIT);
        assert!(input.insert("first e\u{301}👩‍💻\nlast"));
        input.edit(EditAction::End);
        input.cursor = "first e\u{301}👩‍💻\n".len();
        let word_start = "first ".len();
        assert_eq!(
            input.edit_with_range(EditAction::DeletePreviousWord),
            Some(word_start.."first e\u{301}👩‍💻\n".len())
        );
        assert_eq!(input.value, "first last");
        assert_eq!(input.cursor, word_start);

        input.edit(EditAction::Clear);
        assert!(input.insert("  alpha béta\u{301}  \nline"));
        input.edit(EditAction::End);
        input.cursor = "  alpha béta\u{301}  \n".len();
        assert_eq!(
            input.edit_with_range(EditAction::DeletePreviousWord),
            Some("  alpha ".len().."  alpha béta\u{301}  \n".len())
        );
        assert_eq!(input.value, "  alpha line");
        assert_eq!(input.cursor, "  alpha ".len());

        input.edit(EditAction::Clear);
        assert!(input.insert("\nline"));
        input.edit(EditAction::End);
        input.cursor = 1;
        assert_eq!(
            input.edit_with_range(EditAction::DeletePreviousWord),
            Some(0..1)
        );
        assert_eq!(input.value, "line");
        assert_eq!(input.cursor, 0);
        assert_eq!(input.edit_with_range(EditAction::DeletePreviousWord), None);

        let mut empty = TextInput::multiline(LIMIT);
        assert_eq!(empty.edit_with_range(EditAction::DeletePreviousWord), None);
        assert!(empty.insert(" leading"));
        empty.edit(EditAction::End);
        empty.cursor = 1;
        assert_eq!(
            empty.edit_with_range(EditAction::DeletePreviousWord),
            Some(0..1)
        );
        assert_eq!(empty.value, "leading");
        assert_eq!(empty.cursor, 0);
    }

    #[test]
    fn previous_word_deletion_stops_at_the_immediately_preceding_line() {
        let mut input = TextInput::multiline(LIMIT);
        assert!(input.insert("alpha\n\nnext"));
        input.cursor = "alpha\n\n".len();
        assert_eq!(
            input.edit_with_range(EditAction::DeletePreviousWord),
            Some("alpha\n".len().."alpha\n\n".len())
        );
        assert_eq!(input.value, "alpha\nnext");
        assert_eq!(input.cursor, "alpha\n".len());

        input.edit(EditAction::Clear);
        assert!(input.insert("alpha\n   \nnext"));
        input.cursor = "alpha\n   \n".len();
        assert_eq!(
            input.edit_with_range(EditAction::DeletePreviousWord),
            Some("alpha\n".len().."alpha\n   \n".len())
        );
        assert_eq!(input.value, "alpha\nnext");
    }

    #[test]
    fn word_motion_and_inserted_ranges_distinguish_bytes_from_graphemes() {
        let mut input = TextInput::multiline(LIMIT);
        assert!(input.insert("👩‍💻\n\u{301}字"));
        input.edit(EditAction::Home);
        let at = "👩‍💻\n".len();
        assert_eq!(input.insert_with_range("e"), Some(at..at + 1));
        assert_eq!(input.cursor, at + "e\u{301}".len());
        assert!(!input.edit(EditAction::WordLeft));
        assert_eq!(input.cursor, at);
        assert!(!input.edit(EditAction::WordLeft));
        assert_eq!(input.cursor, 0);
        assert!(!input.edit(EditAction::WordRight));
        assert_eq!(input.cursor, "👩‍💻".len());
        assert!(!input.edit(EditAction::WordRight));
        assert_eq!(input.cursor, input.value.len());
    }
}
