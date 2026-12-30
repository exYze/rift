//! Pane rendering: pre-wrapped line buffers, markdown, code boxes,
//! selection, and the ASCII logo. Pure rendering — no app state.

use super::input::*;
use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    User,
    Assistant,
    /// A markdown heading inside assistant text (`## …`) — bold accent.
    Heading,
    Code,
    Thinking,
    Tool,
    ToolErr,
    Warn,
    Info,
    /// Startup ASCII banner — regenerated to fit the pane width on every
    /// re-wrap (see the Kind::Logo branch in Pane::rebuild), accent-colored.
    Logo,
    DiffAdd,
    DiffDel,
    DiffHunk,
    DiffMeta,
}

impl Kind {
    /// Kinds whose lines must be hard-cut (never re-wrapped) so indentation
    /// and alignment stay exact.
    fn hard_cut(self) -> bool {
        matches!(
            self,
            Kind::Code | Kind::DiffAdd | Kind::DiffDel | Kind::DiffHunk | Kind::DiffMeta
        )
    }
}

pub(crate) fn style_for(kind: Kind, t: &theme::Theme) -> Style {
    match kind {
        Kind::User => Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
        Kind::Assistant => Style::default(),
        Kind::Heading => Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
        Kind::Code => Style::default().fg(t.code),
        Kind::Thinking => Style::default().fg(t.muted).add_modifier(Modifier::ITALIC),
        Kind::Tool => Style::default().fg(t.tool),
        Kind::ToolErr => Style::default().fg(t.error),
        Kind::Warn => Style::default().fg(t.warn),
        Kind::Info => Style::default().fg(t.muted),
        Kind::Logo => Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
        Kind::DiffAdd => Style::default().fg(t.diff_add),
        Kind::DiffDel => Style::default().fg(t.diff_del),
        Kind::DiffHunk => Style::default().fg(t.diff_hunk),
        Kind::DiffMeta => Style::default().fg(t.muted).add_modifier(Modifier::BOLD),
    }
}

pub(super) struct BlockEntry {
    pub(super) kind: Kind,
    pub(super) text: String,
    /// Whether a blank separator line follows this block when rendered.
    pub(super) gap: bool,
    /// Streamed text never extends this block, even of the same kind.
    pub(super) sealed: bool,
}

/// RIFT rendered on a 5-row pixel grid ('#' = on). Each pixel draws as a
/// 2·s × s block of █, so letters keep their shape at every scale and the
/// banner grows with the terminal instead of arriving at one fixed size.
pub(super) const LOGO_GRID: [&str; 5] = [
    "####  ### ##### #####",
    "#   #  #  #       #  ",
    "####   #  ####    #  ",
    "#  #   #  #       #  ",
    "#   # ### #       #  ",
];

/// Fallback for panes too narrow for even a scale-1 pixel render.
pub(super) const LOGO_SMALL: [&str; 6] = [
    "██████╗ ██╗███████╗████████╗",
    "██╔══██╗██║██╔════╝╚══██╔══╝",
    "██████╔╝██║█████╗     ██║",
    "██╔══██╗██║██╔══╝     ██║",
    "██║  ██║██║██║        ██║",
    "╚═╝  ╚═╝╚═╝╚═╝        ╚═╝",
];

/// Largest logo variant that fits in `w` columns: scaled pixel grid (capped
/// at 2× so it stays a banner, not a wall), then the compact box-drawing
/// version, then plain text when the pane can't fit any art at all.
pub(super) fn logo_art(w: usize) -> Vec<String> {
    let grid_w = LOGO_GRID[0].len(); // 21 pixels
    let scale = (w / (grid_w * 2)).min(2);
    if scale >= 1 {
        let mut out = Vec::with_capacity(LOGO_GRID.len() * scale);
        for row in LOGO_GRID {
            let mut line = String::new();
            for px in row.chars() {
                let cell = if px == '#' { '█' } else { ' ' };
                for _ in 0..(2 * scale) {
                    line.push(cell);
                }
            }
            let line = line.trim_end().to_string();
            for _ in 0..scale {
                out.push(line.clone());
            }
        }
        out
    } else if w >= LOGO_SMALL[0].chars().count() {
        LOGO_SMALL.iter().map(|s| s.to_string()).collect()
    } else {
        vec!["r i f t".into()]
    }
}

/// One pre-wrapped visual line. `spans` (fenced code only) carries syntect
/// foreground colors; plain lines style by `kind` at draw time so a theme
/// switch recolors them without a re-wrap.
pub(super) struct WrappedLine {
    pub(super) kind: Kind,
    pub(super) text: String,
    pub(super) spans: Option<Vec<(Color, String)>>,
}

impl WrappedLine {
    pub(super) fn plain(kind: Kind, text: String) -> Self {
        Self {
            kind,
            text,
            spans: None,
        }
    }
}

/// A mouse text selection inside a pane, in CONTENT coordinates: (wrapped-line
/// index, char column). Content coordinates — not screen rows — so the
/// selection stays anchored to its text while the pane scrolls under it, and
/// while new output streams in below.
#[derive(Clone, Copy)]
pub(crate) struct Sel {
    pub(super) anchor: (usize, usize),
    pub(super) cursor: (usize, usize),
}

impl Sel {
    /// (start, end) in reading order — the anchor may be after the cursor when
    /// the drag went up or leftwards.
    fn ordered(&self) -> ((usize, usize), (usize, usize)) {
        if self.anchor <= self.cursor {
            (self.anchor, self.cursor)
        } else {
            (self.cursor, self.anchor)
        }
    }
}

/// A scrollable region with its own content and bottom-anchored scroll state.
pub(crate) struct Pane {
    pub(super) blocks: Vec<BlockEntry>,
    pub(super) wrapped: Vec<WrappedLine>,
    /// syntect theme for fenced code; None = flat theme color.
    pub(super) syntax: Option<&'static str>,
    /// Wrapped line count per block (parallel to `blocks`), so a streaming
    /// append re-wraps only the tail block instead of the whole transcript.
    pub(super) line_counts: Vec<usize>,
    /// Index of the first block whose cached wrap is stale.
    pub(super) first_dirty: usize,
    pub(super) wrap_width: u16,
    /// Full invalidation (width-independent), e.g. after suspending for $EDITOR.
    pub(crate) dirty: bool,
    pub(crate) scroll_from_bottom: usize,
    pub(crate) view_height: usize,
    /// Last rendered screen area, for mouse-wheel routing.
    pub(crate) area: Rect,
    /// Live drag-selection, highlighted on screen and copied on mouse-up.
    pub(crate) sel: Option<Sel>,
}

/// Strip ANSI escape sequences and control characters before text enters a
/// pane. Tool output (npm, cargo, git…) is full of color codes; written raw
/// into the terminal they desync the cursor and corrupt the whole frame.
/// Tabs become spaces, \r is dropped, \n survives.
pub(crate) fn sanitize_for_pane(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => match chars.peek() {
                // CSI: ESC [ … final byte in @..=~
                Some('[') => {
                    chars.next();
                    for n in chars.by_ref() {
                        if ('@'..='~').contains(&n) {
                            break;
                        }
                    }
                }
                // OSC: ESC ] … BEL or ESC \
                Some(']') => {
                    chars.next();
                    while let Some(n) = chars.next() {
                        if n == '\x07' || (n == '\x1b' && chars.peek() == Some(&'\\')) {
                            if n == '\x1b' {
                                chars.next();
                            }
                            break;
                        }
                    }
                }
                // Two-char escapes (ESC c, ESC 7, …)
                _ => {
                    chars.next();
                }
            },
            '\t' => out.push_str("    "),
            '\n' => out.push('\n'),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

impl Pane {
    pub(crate) fn new() -> Self {
        Self {
            blocks: vec![],
            wrapped: vec![],
            syntax: None,
            line_counts: vec![],
            first_dirty: 0,
            wrap_width: 0,
            dirty: true,
            scroll_from_bottom: 0,
            view_height: 0,
            area: Rect::default(),
            sel: None,
        }
    }

    /// Enable/switch syntect highlighting for fenced code (transcript only).
    /// Forces a full re-wrap: cached spans hold the old theme's colors.
    pub(crate) fn set_syntax(&mut self, syntax: Option<&'static str>) {
        if self.syntax != syntax {
            self.syntax = syntax;
            self.dirty = true;
        }
    }

    pub(crate) fn push_block(&mut self, kind: Kind, text: String) {
        self.first_dirty = self.first_dirty.min(self.blocks.len());
        self.blocks.push(BlockEntry {
            kind,
            text: sanitize_for_pane(&text),
            gap: true,
            sealed: false,
        });
    }

    /// A complete block that streaming must not append to — e.g. a /bg
    /// report shown as an assistant block while the main reply streams.
    pub(crate) fn push_sealed(&mut self, kind: Kind, text: String) {
        self.first_dirty = self.first_dirty.min(self.blocks.len());
        self.blocks.push(BlockEntry {
            kind,
            text: sanitize_for_pane(&text),
            gap: true,
            sealed: true,
        });
    }

    /// Dense single line, no blank separator after it (tool logs, diffs).
    pub(crate) fn push_line(&mut self, kind: Kind, text: String) {
        self.first_dirty = self.first_dirty.min(self.blocks.len());
        self.blocks.push(BlockEntry {
            kind,
            text: sanitize_for_pane(&text),
            gap: false,
            sealed: false,
        });
    }

    pub(crate) fn append_stream(&mut self, kind: Kind, text: &str) {
        let text = sanitize_for_pane(text);
        match self.blocks.last_mut() {
            Some(last) if last.kind == kind && !last.sealed => last.text.push_str(&text),
            _ => self.blocks.push(BlockEntry {
                kind,
                text,
                gap: true,
                sealed: false,
            }),
        }
        // Only the tail block changed; leave earlier wrap caches intact.
        self.first_dirty = self.first_dirty.min(self.blocks.len() - 1);
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    /// The pane's full content as plain text (for clipboard export).
    pub(crate) fn raw_text(&self) -> String {
        self.blocks
            .iter()
            .map(|b| b.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub(crate) fn rebuild(&mut self, width: u16, t: &theme::Theme) {
        let width_changed = width != self.wrap_width;
        if self.dirty || width_changed {
            // Width change (or external invalidation) voids every block's cache.
            self.first_dirty = 0;
            self.dirty = false;
            self.wrap_width = width;
            // Every line index is about to move — a selection held across a
            // re-wrap would highlight (and copy) unrelated text.
            self.sel = None;
        }
        if self.first_dirty >= self.blocks.len() {
            return;
        }
        let old_total = self.wrapped.len();
        let w = width.max(10) as usize;
        // Drop cached lines from the first stale block onward; re-wrap the tail.
        self.line_counts.truncate(self.first_dirty);
        let keep: usize = self.line_counts.iter().sum();
        self.wrapped.truncate(keep);
        for block in &self.blocks[self.first_dirty..] {
            let lines_before = self.wrapped.len();
            // The startup banner is generated here, not stored: every re-wrap
            // picks the largest variant that fits the current width and
            // centers it, so a resize re-renders the logo instead of
            // hard-cutting a fixed-size one into garbage. The block text is
            // the version tagline, centered beneath the art.
            if block.kind == Kind::Logo {
                let art = logo_art(w);
                let art_w = art.iter().map(|l| l.chars().count()).max().unwrap_or(0);
                let pad = " ".repeat(w.saturating_sub(art_w) / 2);
                for line in art {
                    self.wrapped
                        .push(WrappedLine::plain(Kind::Logo, format!("{pad}{line}")));
                }
                if !block.text.is_empty() {
                    self.wrapped
                        .push(WrappedLine::plain(Kind::Logo, String::new()));
                    let tag_pad = " ".repeat(w.saturating_sub(block.text.chars().count()) / 2);
                    self.wrapped.push(WrappedLine::plain(
                        Kind::Info,
                        format!("{tag_pad}{}", block.text),
                    ));
                }
                if block.gap {
                    self.wrapped
                        .push(WrappedLine::plain(Kind::Info, String::new()));
                }
                self.line_counts.push(self.wrapped.len() - lines_before);
                continue;
            }
            let prefixed = match block.kind {
                Kind::User => format!("❯ {}", block.text),
                _ => block.text.clone(),
            };
            // Fenced code blocks inside assistant text render as a bordered
            // box with a language-labeled header; the raw ``` fences are
            // consumed, not shown. The highlighter is stateful per block so
            // multi-line strings and comments color correctly.
            let mut in_fence = false;
            let mut hl: Option<crate::highlight::BlockHighlighter> = None;
            // Indexed loop: tables need lookahead (the |---| delimiter row
            // is what makes the line above it a header).
            let block_lines: Vec<&str> = prefixed.lines().collect();
            let mut li = 0;
            while li < block_lines.len() {
                let raw_line = block_lines[li];
                li += 1;
                // A ``` line opens or closes the box (and is not itself drawn).
                if block.kind == Kind::Assistant && raw_line.trim_start().starts_with("```") {
                    if in_fence {
                        in_fence = false;
                        hl = None;
                        self.wrapped.push(code_box_border(false, "", w, t.muted));
                    } else {
                        in_fence = true;
                        let lang = raw_line.trim_start().trim_start_matches('`').trim();
                        hl = match (self.syntax, lang.is_empty()) {
                            (Some(theme), false) => {
                                crate::highlight::BlockHighlighter::new(lang, theme)
                            }
                            _ => None,
                        };
                        self.wrapped.push(code_box_border(true, lang, w, t.muted));
                    }
                    continue;
                }
                if in_fence {
                    // Boxed code content: a `│ ` gutter + hard-cut source (so
                    // alignment stays exact), highlighted when a syntect theme
                    // and known language are set, else the flat code color.
                    if raw_line.is_empty() {
                        self.wrapped.push(WrappedLine {
                            kind: Kind::Code,
                            text: "│".into(),
                            spans: Some(vec![(t.muted, "│".into())]),
                        });
                        continue;
                    }
                    let cut_w = w.saturating_sub(2).max(1);
                    match hl.as_mut().and_then(|h| h.line(raw_line)) {
                        Some(spans) => {
                            for piece in cut_spans(spans, cut_w, "") {
                                self.wrapped.push(code_box_line(piece, t.muted));
                            }
                        }
                        None => {
                            let mut rest = raw_line;
                            loop {
                                let cut = floor_boundary(rest, cut_w);
                                self.wrapped.push(code_box_line(
                                    vec![(t.code, rest[..cut].to_string())],
                                    t.muted,
                                ));
                                rest = &rest[cut..];
                                if rest.is_empty() {
                                    break;
                                }
                            }
                        }
                    }
                    continue;
                }
                // Assistant prose: rules collapse to one clean line, pipe
                // tables render as aligned columns instead of raw | walls.
                if block.kind == Kind::Assistant {
                    if md_is_rule(raw_line) {
                        let rule = "─".repeat(w.min(48));
                        // Dedup past blank lines too: `---`, blank, `---`
                        // (a model tic) must still collapse to ONE rule.
                        let last_visible = self
                            .wrapped
                            .iter()
                            .rev()
                            .find(|l| !l.text.trim().is_empty());
                        if last_visible.is_none_or(|l| l.text != rule) {
                            self.wrapped.push(WrappedLine {
                                kind: Kind::Assistant,
                                text: rule.clone(),
                                spans: Some(vec![(t.muted, rule)]),
                            });
                        }
                        continue;
                    }
                    if raw_line.contains('|')
                        && li < block_lines.len()
                        && md_is_table_delim(block_lines[li])
                    {
                        let mut end = li + 1;
                        while end < block_lines.len()
                            && block_lines[end].contains('|')
                            && !block_lines[end].trim().is_empty()
                        {
                            end += 1;
                        }
                        for wl in md_render_table(raw_line, &block_lines[li + 1..end], w, t) {
                            self.wrapped.push(wl);
                        }
                        li = end;
                        continue;
                    }
                }
                // Non-fenced content: diffs hard-cut, everything else wraps.
                let kind = block.kind;
                if raw_line.is_empty() {
                    self.wrapped.push(WrappedLine::plain(kind, String::new()));
                } else if kind == Kind::Assistant {
                    // Lightweight markdown for assistant prose: headings get
                    // the bold accent, bullets get •, `inline code` and
                    // **bold** get span colors. Anything unmarked is plain.
                    if let Some(text) = md_heading(raw_line) {
                        for piece in textwrap::wrap(text, w) {
                            self.wrapped
                                .push(WrappedLine::plain(Kind::Heading, piece.into_owned()));
                        }
                    } else {
                        let line = md_bullet(raw_line);
                        if line.contains('`') || line.contains("**") {
                            let spans = md_inline_spans(&line, t);
                            for piece in wrap_spans(&spans, w) {
                                self.wrapped.push(WrappedLine {
                                    kind,
                                    text: piece.iter().map(|(_, s)| s.as_str()).collect(),
                                    spans: Some(piece),
                                });
                            }
                        } else {
                            for piece in textwrap::wrap(&line, w) {
                                self.wrapped
                                    .push(WrappedLine::plain(kind, piece.into_owned()));
                            }
                        }
                    }
                } else if kind.hard_cut() {
                    let mut rest = raw_line;
                    loop {
                        let cut = floor_boundary(rest, w);
                        self.wrapped
                            .push(WrappedLine::plain(kind, rest[..cut].to_string()));
                        rest = &rest[cut..];
                        if rest.is_empty() {
                            break;
                        }
                    }
                } else {
                    for piece in textwrap::wrap(raw_line, w) {
                        self.wrapped
                            .push(WrappedLine::plain(kind, piece.into_owned()));
                    }
                }
            }
            // Auto-close an unterminated fence (normal mid-stream, or a model
            // that dropped the closing ```), so the box always looks complete.
            if in_fence {
                self.wrapped.push(code_box_border(false, "", w, t.muted));
            }
            if block.gap {
                self.wrapped
                    .push(WrappedLine::plain(block.kind, String::new()));
            }
            self.line_counts.push(self.wrapped.len() - lines_before);
        }
        self.first_dirty = self.blocks.len();
        if self.scroll_from_bottom > 0 && !width_changed && self.wrapped.len() > old_total {
            self.scroll_from_bottom = self
                .scroll_from_bottom
                .saturating_add(self.wrapped.len() - old_total);
        }
    }

    pub(crate) fn max_scroll(&self) -> usize {
        self.wrapped.len().saturating_sub(self.view_height)
    }

    pub(crate) fn scroll_up(&mut self, n: usize) {
        self.scroll_from_bottom = (self.scroll_from_bottom + n).min(self.max_scroll());
    }

    pub(crate) fn scroll_down(&mut self, n: usize) {
        self.scroll_from_bottom = self.scroll_from_bottom.saturating_sub(n);
    }

    /// Index of the first wrapped line currently on screen — the inverse of
    /// the slice `visible_lines` renders, so screen rows map back to content.
    pub(crate) fn view_start(&self) -> usize {
        let total = self.wrapped.len();
        let end = total - self.scroll_from_bottom.min(total);
        end.saturating_sub(self.view_height)
    }

    /// Content position under a screen cell, clamped to real text: a click
    /// past the end of a line lands at its end, past the last line at the
    /// last line.
    pub(crate) fn pos_at(&self, col: u16, row: u16) -> (usize, usize) {
        if self.wrapped.is_empty() {
            return (0, 0);
        }
        let rel = row.saturating_sub(self.area.y) as usize;
        let idx = (self.view_start() + rel).min(self.wrapped.len() - 1);
        // The mouse reports terminal CELLS, but content positions are char
        // indices: a CJK glyph takes two cells, so walking chars is required
        // or the selection lands off by up to 2x on Chinese text.
        let x = col.saturating_sub(self.area.x) as usize;
        let mut used = 0usize;
        let mut chars = 0usize;
        for ch in self.wrapped[idx].text.chars() {
            let cw = char_cells(ch);
            if used + cw > x {
                break;
            }
            used += cw;
            chars += 1;
        }
        (idx, chars)
    }

    /// Start a selection at a screen cell (a bare click selects nothing).
    pub(crate) fn select_from(&mut self, col: u16, row: u16) {
        let pos = self.pos_at(col, row);
        self.sel = Some(Sel {
            anchor: pos,
            cursor: pos,
        });
    }

    /// Extend the live selection to a screen cell (mouse drag).
    pub(crate) fn select_to(&mut self, col: u16, row: u16) {
        let pos = self.pos_at(col, row);
        if let Some(sel) = &mut self.sel {
            sel.cursor = pos;
        }
    }

    /// The selected text, or None when nothing (or only blank space) is
    /// selected. Code renders inside a `│ ` gutter box; a selection that
    /// covers the gutter means the code, not the border, so the gutter is
    /// dropped — pasted code stays pasteable.
    pub(crate) fn selected_text(&self) -> Option<String> {
        let ((l0, c0), (l1, c1)) = self.sel?.ordered();
        let last = self.wrapped.len().checked_sub(1)?;
        // A streaming re-wrap can shrink the buffer under a live selection.
        let (l0, l1) = (l0.min(last), l1.min(last));
        let mut out = String::new();
        for (i, wl) in self.wrapped.iter().enumerate().take(l1 + 1).skip(l0) {
            let text = &wl.text;
            let n = text.chars().count();
            let from = if i == l0 { c0.min(n) } else { 0 };
            let to = if i == l1 { c1.min(n) } else { n };
            let piece: String = text
                .chars()
                .skip(from)
                .take(to.saturating_sub(from))
                .collect();
            let piece = match piece.strip_prefix("│ ") {
                Some(rest) => rest,
                None => piece.strip_prefix('│').unwrap_or(&piece),
            };
            out.push_str(piece.trim_end());
            if i < l1 {
                out.push('\n');
            }
        }
        (!out.trim().is_empty()).then_some(out)
    }

    pub(crate) fn visible_lines(&mut self, t: &theme::Theme) -> Vec<Line<'static>> {
        self.scroll_from_bottom = self.scroll_from_bottom.min(self.max_scroll());
        let total = self.wrapped.len();
        let end = total - self.scroll_from_bottom.min(total);
        let start = end.saturating_sub(self.view_height);
        let sel = self.sel.map(|s| s.ordered());
        self.wrapped[start..end]
            .iter()
            .enumerate()
            .map(|(row, wl)| render_wrapped(wl, t, selected_cols(sel, start + row)))
            .collect()
    }

    pub(crate) fn contains(&self, col: u16, row: u16) -> bool {
        self.area.contains(Position { x: col, y: row })
    }
}

/// The selected char range within wrapped line `idx`, if any. `usize::MAX`
/// as the end means "to the end of the line" (a middle line of a multi-line
/// selection) — `render_wrapped` clamps it to the line's own length.
pub(super) fn selected_cols(
    sel: Option<((usize, usize), (usize, usize))>,
    idx: usize,
) -> Option<(usize, usize)> {
    let ((l0, c0), (l1, c1)) = sel?;
    if idx < l0 || idx > l1 {
        return None;
    }
    let from = if idx == l0 { c0 } else { 0 };
    let to = if idx == l1 { c1 } else { usize::MAX };
    (from < to).then_some((from, to))
}

/// One wrapped line as a ratatui `Line`, with `sel`'s char range drawn
/// reversed. Reverse video rather than a fixed highlight color: it reads
/// correctly on every theme, including the syntect-colored code spans.
pub(super) fn render_wrapped(
    wl: &WrappedLine,
    t: &theme::Theme,
    sel: Option<(usize, usize)>,
) -> Line<'static> {
    let base: Vec<(Style, &str)> = match &wl.spans {
        Some(spans) => spans
            .iter()
            .map(|(c, s)| (Style::default().fg(*c), s.as_str()))
            .collect(),
        None => vec![(style_for(wl.kind, t), wl.text.as_str())],
    };
    let Some((from, to)) = sel else {
        return Line::from(
            base.into_iter()
                .map(|(st, s)| Span::styled(s.to_string(), st))
                .collect::<Vec<_>>(),
        );
    };
    let mut out: Vec<Span<'static>> = Vec::with_capacity(base.len() + 2);
    // Walk the spans in char space, splitting each one where it crosses a
    // selection edge.
    let mut span_start = 0usize;
    for (st, text) in base {
        let n = text.chars().count();
        let mut i = 0usize;
        while i < n {
            let abs = span_start + i;
            let inside = abs >= from && abs < to;
            // Next boundary in absolute chars: the selection's start when
            // we're before it, its end when we're inside it.
            let boundary = if inside {
                to
            } else if abs < from {
                from
            } else {
                usize::MAX
            };
            let stop = boundary.saturating_sub(span_start).min(n).max(i + 1);
            let piece: String = text.chars().skip(i).take(stop - i).collect();
            out.push(Span::styled(
                piece,
                if inside {
                    st.add_modifier(Modifier::REVERSED)
                } else {
                    st
                },
            ));
            i = stop;
        }
        span_start += n;
    }
    Line::from(out)
}

/// Classify a unified-diff line for coloring (shared with the swarm TUI).
pub(crate) fn diff_kind(line: &str) -> Kind {
    if line.starts_with("diff ")
        || line.starts_with("index ")
        || line.starts_with("+++")
        || line.starts_with("---")
        || line.starts_with("new file")
        || line.starts_with("deleted file")
    {
        Kind::DiffMeta
    } else if line.starts_with("@@") {
        Kind::DiffHunk
    } else if line.starts_with('+') {
        Kind::DiffAdd
    } else if line.starts_with('-') {
        Kind::DiffDel
    } else {
        Kind::Assistant
    }
}

/// Hard-cut colored spans into visual lines of at most `width` chars, each
/// prefixed with `indent`. The char under the cut keeps its color; span
/// boundaries never shift.
pub(super) fn cut_spans(
    spans: Vec<(Color, String)>,
    width: usize,
    indent: &str,
) -> Vec<Vec<(Color, String)>> {
    let width = width.max(1);
    let mut out: Vec<Vec<(Color, String)>> = vec![];
    let mut cur: Vec<(Color, String)> = vec![(Color::Reset, indent.to_string())];
    let mut cur_w = 0usize;
    for (color, text) in spans {
        let mut buf = String::new();
        for ch in text.chars() {
            let cw = char_cells(ch);
            // Flush when this char would overrun the line. A wide char that
            // alone exceeds the width still gets placed (it can't be split).
            let has_content = !buf.is_empty() || cur.len() > 1;
            if has_content && cur_w + cw > width {
                if !buf.is_empty() {
                    cur.push((color, std::mem::take(&mut buf)));
                }
                out.push(std::mem::take(&mut cur));
                cur.push((Color::Reset, indent.to_string()));
                cur_w = 0;
            }
            buf.push(ch);
            cur_w += cw;
        }
        if !buf.is_empty() {
            cur.push((color, buf));
        }
    }
    if out.is_empty() || cur.len() > 1 {
        out.push(cur);
    }
    out
}

/// `## Heading` → `Heading` (1-6 hashes followed by a space). Anything else
/// — including `#hashtag` and shebang-looking lines — is not a heading.
pub(super) fn md_heading(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    let hashes = trimmed.len() - trimmed.trim_start_matches('#').len();
    if (1..=6).contains(&hashes) && trimmed[hashes..].starts_with(' ') {
        Some(trimmed[hashes + 1..].trim_start())
    } else {
        None
    }
}

/// `- item` / `* item` → `• item`, preserving leading indent.
pub(super) fn md_bullet(line: &str) -> String {
    let indent_len = line.len() - line.trim_start().len();
    let rest = &line[indent_len..];
    for marker in ["- ", "* "] {
        if let Some(item) = rest.strip_prefix(marker) {
            return format!("{}• {}", &line[..indent_len], item);
        }
    }
    line.to_string()
}

/// A thematic-break line: nothing but 3+ rule characters. Models (DeepSeek
/// especially) also draw ASCII rules as long runs of -/─/═; both collapse
/// to one clean horizontal rule instead of a raw dash wall.
pub(super) fn md_is_rule(line: &str) -> bool {
    let s = line.trim();
    s.chars().count() >= 3
        && s.chars()
            .all(|c| matches!(c, '-' | '─' | '—' | '━' | '═' | '_' | '=' | '*'))
}

/// A GFM table delimiter row (`|---|:--:|…`) — the line that makes the row
/// above it a header.
pub(super) fn md_is_table_delim(line: &str) -> bool {
    let s = line.trim();
    s.contains('|')
        && s.matches('-').count() >= 2
        && s.chars().all(|c| matches!(c, '|' | '-' | ':' | ' '))
}

/// Cells of one table row: split on `|`, outer pipes dropped, `` ` `` and
/// `**` markers consumed (color is per-row here, not per-cell).
pub(super) fn md_table_cells(row: &str) -> Vec<String> {
    let mut s = row.trim();
    s = s.strip_prefix('|').unwrap_or(s);
    s = s.strip_suffix('|').unwrap_or(s);
    s.split('|')
        .map(|c| c.trim().replace("**", "").replace('`', ""))
        .collect()
}

/// Render a pipe table as aligned columns: heading-colored header, a ─ rule
/// under it, cells padded (and `…`-truncated) to fit the pane width.
pub(super) fn md_render_table(
    header: &str,
    body: &[&str],
    w: usize,
    t: &theme::Theme,
) -> Vec<WrappedLine> {
    const GAP: usize = 2;
    const MIN_COL: usize = 4;
    let rows: Vec<Vec<String>> = std::iter::once(header)
        .chain(body.iter().copied())
        .map(md_table_cells)
        .collect();
    let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
    if cols == 0 {
        return vec![];
    }
    let mut widths: Vec<usize> = (0..cols)
        .map(|i| {
            rows.iter()
                .map(|r| r.get(i).map_or(0, |c| str_cells(c)))
                .max()
                .unwrap_or(0)
                .max(MIN_COL)
        })
        .collect();
    // Over-wide table: shave the widest column until it fits (or every
    // column is at the floor — then the pane hard-clips, which is fine).
    let fits = |ws: &[usize]| ws.iter().sum::<usize>() + GAP * (cols - 1) <= w;
    while !fits(&widths) {
        let Some((imax, _)) = widths.iter().enumerate().max_by_key(|(_, n)| **n) else {
            break;
        };
        if widths[imax] <= MIN_COL {
            break;
        }
        widths[imax] -= 1;
    }
    let pad_row = |cells: &[String]| -> String {
        let mut line = String::new();
        for (i, width) in widths.iter().enumerate() {
            let cell = cells.get(i).map(String::as_str).unwrap_or("");
            let (mut shown, truncated) = trunc_cells(cell, *width);
            if truncated {
                // Leave a column for the ellipsis; never overrun the column.
                let mut head = String::new();
                let mut used = 0usize;
                for ch in shown.chars() {
                    let cw = char_cells(ch);
                    if used + cw + 1 > *width {
                        break;
                    }
                    head.push(ch);
                    used += cw;
                }
                head.push('…');
                shown = head;
            }
            let pad = width.saturating_sub(str_cells(&shown));
            line.push_str(&shown);
            if i + 1 < cols {
                line.push_str(&" ".repeat(pad + GAP));
            }
        }
        line
    };
    let total: usize = widths.iter().sum::<usize>() + GAP * (cols - 1);
    let mut out = Vec::with_capacity(rows.len() + 1);
    out.push(WrappedLine {
        kind: Kind::Assistant,
        text: pad_row(&rows[0]),
        spans: Some(vec![(t.accent, pad_row(&rows[0]))]),
    });
    out.push(WrappedLine {
        kind: Kind::Assistant,
        text: "─".repeat(total.min(w)),
        spans: Some(vec![(t.muted, "─".repeat(total.min(w)))]),
    });
    for cells in &rows[1..] {
        out.push(WrappedLine::plain(Kind::Assistant, pad_row(cells)));
    }
    out
}

/// Compact display of a tool call for the activity log: the salient
/// argument first (path, command, pattern…), remaining args as k=v, JSON
/// braces and quotes dropped. Falls back to the raw JSON head when the
/// arguments don't parse.
pub(super) fn tool_call_summary(name: &str, args_json: &str) -> String {
    let clip = |s: &str, max: usize| -> String {
        let flat = s.replace('\n', " ");
        let mut out: String = flat.chars().take(max).collect();
        if out.chars().count() < flat.chars().count() {
            out.push('…');
        }
        out
    };
    let scalar = |v: &serde_json::Value| match v {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let Ok(map) = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(args_json)
    else {
        return format!("→ {name} {}", clip(args_json, 120));
    };
    const SALIENT: &[&str] = &["path", "command", "pattern", "url", "query", "condition"];
    let salient = SALIENT.iter().find(|k| map.contains_key(**k)).copied();
    let mut out = format!("→ {name}");
    if let Some(key) = salient {
        out.push(' ');
        out.push_str(&clip(&scalar(&map[key]), 90));
    }
    for (key, value) in &map {
        if Some(key.as_str()) == salient {
            continue;
        }
        out.push_str(&format!(" {key}={}", clip(&scalar(value), 40)));
    }
    out
}

/// Split one line into colored spans: `` `code` `` gets the code color,
/// `**bold**` gets the accent, everything else the default foreground. The
/// markers themselves are consumed. Unclosed markers render literally.
pub(super) fn md_inline_spans(line: &str, t: &theme::Theme) -> Vec<(Color, String)> {
    let mut out: Vec<(Color, String)> = Vec::new();
    let mut plain = String::new();
    let mut rest = line;
    let flush = |plain: &mut String, out: &mut Vec<(Color, String)>| {
        if !plain.is_empty() {
            out.push((Color::Reset, std::mem::take(plain)));
        }
    };
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix("**") {
            if let Some(end) = after.find("**") {
                flush(&mut plain, &mut out);
                out.push((t.accent, after[..end].to_string()));
                rest = &after[end + 2..];
                continue;
            }
        }
        if let Some(after) = rest.strip_prefix('`') {
            if let Some(end) = after.find('`') {
                flush(&mut plain, &mut out);
                out.push((t.code, after[..end].to_string()));
                rest = &after[end + 1..];
                continue;
            }
        }
        let Some(ch) = rest.chars().next() else { break };
        plain.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    flush(&mut plain, &mut out);
    out
}

/// Word-wrap colored spans to `w` columns (greedy fill; a single word longer
/// than the width is hard-cut). Space runs collapse at wrap points only.
pub(super) fn wrap_spans(spans: &[(Color, String)], w: usize) -> Vec<Vec<(Color, String)>> {
    let w = w.max(1);
    // Tokenize into (color, word) + implicit single-space separators.
    let mut words: Vec<(Color, String)> = Vec::new();
    for (color, text) in spans {
        for word in text.split(' ') {
            if word.is_empty() {
                continue;
            }
            words.push((*color, word.to_string()));
        }
    }
    let mut lines: Vec<Vec<(Color, String)>> = Vec::new();
    let mut cur: Vec<(Color, String)> = Vec::new();
    let mut cur_w = 0usize;
    for (color, word) in words {
        let wl = str_cells(&word);
        if !cur.is_empty() && cur_w + 1 + wl > w {
            lines.push(std::mem::take(&mut cur));
            cur_w = 0;
        }
        if wl > w {
            // Hard-cut an overlong word across lines. This is the normal path
            // for Chinese prose: CJK has no spaces, so a whole sentence is
            // one "word".
            let mut restw = word.as_str();
            while str_cells(restw) > w {
                let cut = floor_boundary(restw, w);
                lines.push(vec![(color, restw[..cut].to_string())]);
                restw = &restw[cut..];
            }
            cur.push((color, restw.to_string()));
            cur_w = str_cells(restw);
            continue;
        }
        if !cur.is_empty() {
            // The separator space stays in the PRECEDING span so colored
            // spans hold exactly their own text (spaces render identically
            // in any color).
            if let Some((_, s)) = cur.last_mut() {
                s.push(' ');
            }
            match cur.last_mut() {
                Some((c, s)) if *c == color => s.push_str(&word),
                _ => cur.push((color, word)),
            }
            cur_w += 1 + wl;
        } else {
            cur.push((color, word));
            cur_w = wl;
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    if lines.is_empty() {
        lines.push(vec![(Color::Reset, String::new())]);
    }
    lines
}

/// Top (`╭─ python ────`) or bottom (`╰──────`) border of a fenced code box,
/// spanning the full pane width. `label` is the fence's language tag ("" →
/// "code" on the top border; ignored on the bottom).
pub(super) fn code_box_border(top: bool, label: &str, w: usize, border: Color) -> WrappedLine {
    let s = if top {
        let mut head = format!("╭─ {} ", if label.is_empty() { "code" } else { label });
        let used = str_cells(&head);
        if used < w {
            head.push_str(&"─".repeat(w - used));
        }
        head
    } else {
        format!("╰{}", "─".repeat(w.saturating_sub(1)))
    };
    WrappedLine {
        kind: Kind::Code,
        text: s.clone(),
        spans: Some(vec![(border, s)]),
    }
}

/// One code line inside the box: a border-colored `│ ` gutter followed by the
/// (already width-cut) content spans.
pub(super) fn code_box_line(inner: Vec<(Color, String)>, border: Color) -> WrappedLine {
    let mut spans = vec![(border, "│ ".to_string())];
    spans.extend(inner);
    let text = spans.iter().map(|(_, s)| s.as_str()).collect();
    WrappedLine {
        kind: Kind::Code,
        text,
        spans: Some(spans),
    }
}
