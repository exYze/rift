//! Input-box helpers: line wrapping, cursor movement, height math.

use unicode_width::UnicodeWidthChar;

/// Display columns a char occupies in the terminal grid (CJK/full-width and
/// most emoji are 2, combining marks 0). Wrapping must use this, not
/// `chars().count()`: prose is routinely Chinese.
pub(super) fn char_cells(c: char) -> usize {
    UnicodeWidthChar::width(c).unwrap_or(0)
}

/// Display columns of a string.
pub(super) fn str_cells(s: &str) -> usize {
    unicode_width::UnicodeWidthStr::width(s)
}

/// Longest prefix of `s` no wider than `max` display columns, and whether
/// anything was dropped.
pub(super) fn trunc_cells(s: &str, max: usize) -> (String, bool) {
    let mut out = String::new();
    let mut used = 0usize;
    for ch in s.chars() {
        let cw = char_cells(ch);
        if used + cw > max {
            return (out, true);
        }
        out.push(ch);
        used += cw;
    }
    (out, false)
}

/// Byte offset after the longest char prefix of `s` that fits in `max`
/// display columns. Always consumes at least one char (hard-cut loops must
/// make progress) and never splits a UTF-8 boundary.
pub(super) fn floor_boundary(s: &str, max: usize) -> usize {
    let mut used = 0usize;
    for (i, ch) in s.char_indices() {
        let cw = char_cells(ch);
        if i > 0 && used + cw > max {
            return i;
        }
        used += cw;
    }
    s.len()
}

// ---- input cursor helpers (byte offsets, always on char boundaries) ----

pub(super) fn prev_char(s: &str, i: usize) -> usize {
    s[..i]
        .char_indices()
        .next_back()
        .map(|(j, _)| j)
        .unwrap_or(0)
}

pub(super) fn next_char(s: &str, i: usize) -> usize {
    s[i..].chars().next().map(|c| i + c.len_utf8()).unwrap_or(i)
}

pub(super) fn prev_word(s: &str, i: usize) -> usize {
    let mut j = i;
    while j > 0
        && s[..j]
            .chars()
            .next_back()
            .is_some_and(|c| !c.is_alphanumeric())
    {
        j = prev_char(s, j);
    }
    while j > 0
        && s[..j]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_alphanumeric())
    {
        j = prev_char(s, j);
    }
    j
}

pub(super) fn next_word(s: &str, i: usize) -> usize {
    let mut j = i;
    while j < s.len() && s[j..].chars().next().is_some_and(|c| !c.is_alphanumeric()) {
        j = next_char(s, j);
    }
    while j < s.len() && s[j..].chars().next().is_some_and(|c| c.is_alphanumeric()) {
        j = next_char(s, j);
    }
    j
}

/// Start of the line containing byte offset `i`.
pub(super) fn line_start(s: &str, i: usize) -> usize {
    s[..i].rfind('\n').map(|p| p + 1).unwrap_or(0)
}

/// End of the line containing byte offset `i` (before its newline).
pub(super) fn line_end(s: &str, i: usize) -> usize {
    i + s[i..].find('\n').unwrap_or(s.len() - i)
}

/// Max input rows shown at once before the box stops growing and scrolls to
/// follow the cursor — keeps a long paste from eating the whole screen.
pub(super) const MAX_INPUT_ROWS: usize = 8;

/// Columns available for input text on one row: the terminal width minus the
/// block borders (2) and the "❯ "/"… " prefix (2). At least 1.
pub(super) fn input_content_width(term_width: u16) -> usize {
    (term_width as usize).saturating_sub(4).max(1)
}

/// The input's wrapped rows WITH their byte ranges in the original text
/// (`start..end`, newlines excluded). Same wrapping as `wrap_input`, but in
/// byte space so a mouse selection can slice the raw text without injecting
/// newlines at soft wraps.
pub(super) fn input_rows(input: &str, w: usize) -> Vec<(String, usize, usize)> {
    let w = w.max(1);
    let mut rows: Vec<(String, usize, usize)> = Vec::new();
    let mut line_start = 0usize;
    for line in input.split('\n') {
        let mut row = String::new();
        let mut start = line_start;
        let mut used = 0usize;
        for (bi, ch) in line.char_indices() {
            let cw = char_cells(ch);
            if used + cw > w && !row.is_empty() {
                rows.push((std::mem::take(&mut row), start, line_start + bi));
                start = line_start + bi;
                used = 0;
            }
            row.push(ch);
            used += cw;
        }
        rows.push((std::mem::take(&mut row), start, line_start + line.len()));
        line_start += line.len() + 1;
    }
    rows
}

/// Wrap the input to `content_w` columns, returning the display rows (prefix
/// excluded) plus the cursor's (row, column) among them. Every logical line
/// (split on '\n') hard-wraps into chunks of `content_w`; a cursor sitting
/// exactly at the end of a full-width line gets its own trailing row, the way
/// a terminal wraps it. This is what lets the input box scale with the window
/// instead of running text off the right edge.
pub(super) fn wrap_input(
    input: &str,
    cursor_byte: usize,
    content_w: usize,
) -> (Vec<String>, usize, usize) {
    let w = content_w.max(1);
    let cursor = cursor_byte.min(input.len());
    let cursor_line = input[..cursor].matches('\n').count();
    let line_start = input[..cursor].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let cursor_char_col = input[line_start..cursor].chars().count();

    let mut rows: Vec<String> = Vec::new();
    let mut cursor_row = 0;
    let mut cursor_col = 0;
    for (li, line) in input.split('\n').enumerate() {
        let base = rows.len();
        let mut row = String::new();
        let mut used = 0usize;
        let mut rel_row = 0usize;
        let mut idx = 0usize;
        let mut placed = false;
        for ch in line.chars() {
            if li == cursor_line && idx == cursor_char_col && !placed {
                placed = true;
                if used >= w && !row.is_empty() {
                    // Cursor one past a full row — terminal-style wrap puts it
                    // on a fresh row instead of past the edge.
                    rows.push(std::mem::take(&mut row));
                    rel_row += 1;
                    used = 0;
                }
                cursor_row = base + rel_row;
                cursor_col = used;
            }
            let cw = char_cells(ch);
            if used + cw > w && !row.is_empty() {
                rows.push(std::mem::take(&mut row));
                rel_row += 1;
                used = 0;
            }
            row.push(ch);
            used += cw;
            idx += 1;
        }
        rows.push(std::mem::take(&mut row));
        if !placed && li == cursor_line && idx == cursor_char_col {
            // Cursor at end of line; a full row gets its own empty row.
            if used >= w {
                rows.push(String::new());
                rel_row += 1;
                used = 0;
            }
            cursor_row = base + rel_row;
            cursor_col = used;
        }
    }
    if rows.is_empty() {
        rows.push(String::new());
    }
    (rows, cursor_row, cursor_col)
}

/// Height of the input pane (including borders) for the current text, cursor,
/// and terminal width — grows with wrapped rows up to [`MAX_INPUT_ROWS`].
pub(super) fn input_height(input: &str, cursor: usize, term_width: u16) -> u16 {
    let (rows, _, _) = wrap_input(input, cursor, input_content_width(term_width));
    (rows.len().clamp(1, MAX_INPUT_ROWS) as u16) + 2
}
