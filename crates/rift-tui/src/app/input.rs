//! Input-box helpers: line wrapping, cursor movement, height math.

pub(super) fn floor_boundary(s: &str, max: usize) -> usize {
    if max >= s.len() {
        return s.len();
    }
    let mut i = max;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i.max(1) // always make progress even on a pathological boundary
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
    let cur_line = input[..cursor].matches('\n').count();
    let line_start = input[..cursor].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let cursor_char_col = input[line_start..cursor].chars().count();

    let mut rows: Vec<String> = Vec::new();
    let mut cursor_row = 0;
    let mut cursor_col = 0;
    for (li, line) in input.split('\n').enumerate() {
        let chars: Vec<char> = line.chars().collect();
        let base = rows.len();
        let mut off = 0;
        while off < chars.len() {
            let end = (off + w).min(chars.len());
            rows.push(chars[off..end].iter().collect());
            off = end;
        }
        if chars.is_empty() {
            rows.push(String::new());
        }
        if li == cur_line {
            let seg = cursor_char_col / w;
            if seg >= rows.len() - base {
                // Cursor one past the last full-width segment — its own row.
                rows.push(String::new());
                cursor_row = rows.len() - 1;
                cursor_col = 0;
            } else {
                cursor_row = base + seg;
                cursor_col = cursor_char_col % w;
            }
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
