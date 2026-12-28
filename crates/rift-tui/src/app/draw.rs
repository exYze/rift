//! Frame rendering: layout, panes, status line, input box, popups.

use super::input::*;
use super::*;

/// " 13k/32k" — compact token counts for the status-bar context gauge.
pub(super) fn fmt_ctx_detail(used: u64, limit: u64) -> String {
    format!(" {}/{}", fmt_k(used), fmt_k(limit))
}

pub(super) fn fmt_k(n: u64) -> String {
    if n >= 10_000 {
        format!("{}k", n / 1000)
    } else if n >= 1000 {
        format!("{:.1}k", n as f64 / 1000.0)
    } else {
        n.to_string()
    }
}

pub(super) fn draw(frame: &mut Frame, app: &mut App) {
    // Themes with their own background/text paint the whole frame first;
    // widgets then draw over it (unstyled cells keep this fg/bg, styled
    // spans override fg only). Terminal-native themes skip this entirely.
    {
        let t = app.theme;
        if t.bg.is_some() || t.fg.is_some() {
            let mut style = Style::default();
            if let Some(bg) = t.bg {
                style = style.bg(bg);
            }
            if let Some(fg) = t.fg {
                style = style.fg(fg);
            }
            frame.render_widget(Block::new().style(style), frame.area());
        }
    }
    let [main_area, status_area, input_area] = Layout::vertical([
        Constraint::Min(3),
        Constraint::Length(1),
        Constraint::Length(input_height(&app.input, app.cursor, frame.area().width)),
    ])
    .areas(frame.area());

    let (transcript_area, log_area) = if app.show_log && main_area.width >= 60 {
        let [t, l] = Layout::horizontal([Constraint::Percentage(64), Constraint::Percentage(36)])
            .areas(main_area);
        (t, Some(l))
    } else {
        (main_area, None)
    };

    let t = app.theme;
    let focused_style = Style::default().fg(t.accent);
    let unfocused_style = Style::default().fg(t.border);

    // Transcript pane.
    {
        let focused = app.focus == Focus::Transcript || log_area.is_none();
        let block = Block::bordered().title(" Rift ").border_style(if focused {
            focused_style
        } else {
            unfocused_style
        });
        let inner = block.inner(transcript_area);
        app.transcript.area = inner;
        app.transcript.rebuild(inner.width, &t);
        app.transcript.view_height = inner.height as usize;
        let lines = app.transcript.visible_lines(&t);
        frame.render_widget(block, transcript_area);
        frame.render_widget(Paragraph::new(lines), inner);
    }

    // Right-hand pane (activity log or live diff), with the model's plan
    // checklist pinned on top.
    if let Some(log_area) = log_area {
        let focused = app.focus == Focus::Log;
        let title = match app.log_view {
            LogView::Activity => " activity (Ctrl+D diff) ",
            LogView::Diff => " diff — working tree (Ctrl+D activity) ",
        };
        let block = Block::bordered().title(title).border_style(if focused {
            focused_style
        } else {
            unfocused_style
        });
        let inner = block.inner(log_area);
        frame.render_widget(block, log_area);

        let plan_rows = if app.plan.is_empty() {
            0
        } else {
            app.plan.len().min(6)
        };
        let plan_h = if plan_rows > 0 {
            (plan_rows + 1) as u16
        } else {
            0
        }
        .min(inner.height / 2);
        if plan_h > 0 {
            let rows = (plan_h - 1) as usize;
            let done = app.plan.iter().filter(|i| i.done).count();
            let current = app.plan.iter().position(|i| !i.done);
            // Window the list around the active step when it overflows.
            let start = current
                .unwrap_or(0)
                .saturating_sub(1)
                .min(app.plan.len().saturating_sub(rows));
            let mut plines: Vec<Line> = Vec::with_capacity(rows + 1);
            for (i, item) in app.plan.iter().enumerate().skip(start).take(rows) {
                let (mark, style) = if item.done {
                    ("☑", Style::default().fg(t.muted))
                } else if Some(i) == current {
                    ("◐", Style::default().fg(t.warn))
                } else {
                    ("☐", Style::default().fg(t.tool))
                };
                plines.push(Line::from(Span::styled(
                    format!("{mark} {}", item.text),
                    style,
                )));
            }
            let bar = format!(
                "─ plan {done}/{} {}",
                app.plan.len(),
                "─".repeat(inner.width as usize)
            );
            plines.push(Line::from(Span::styled(
                bar.chars().take(inner.width as usize).collect::<String>(),
                Style::default().fg(t.muted),
            )));
            let plan_area = Rect {
                x: inner.x,
                y: inner.y,
                width: inner.width,
                height: plan_h,
            };
            frame.render_widget(Paragraph::new(plines), plan_area);
        }

        let log_inner = Rect {
            x: inner.x,
            y: inner.y + plan_h,
            width: inner.width,
            height: inner.height.saturating_sub(plan_h),
        };
        // The hidden pane gets a zero area so mouse routing can't hit it.
        match app.log_view {
            LogView::Activity => app.diff.area = Rect::default(),
            LogView::Diff => app.log.area = Rect::default(),
        }
        let pane = app.log_like_pane();
        pane.area = log_inner;
        pane.rebuild(log_inner.width, &t);
        pane.view_height = log_inner.height as usize;
        let lines = pane.visible_lines(&t);
        frame.render_widget(Paragraph::new(lines), log_inner);
    } else {
        app.log.area = Rect::default();
        app.diff.area = Rect::default();
    }

    // Status line.
    let pane = match app.focus {
        Focus::Transcript => &app.transcript,
        Focus::Log => match app.log_view {
            LogView::Activity => &app.log,
            LogView::Diff => &app.diff,
        },
    };
    let scroll_note = if pane.scroll_from_bottom > 0 {
        format!("  [↑{} — End to follow]", pane.scroll_from_bottom)
    } else {
        String::new()
    };
    let elapsed = app.turn_started.map(|t| t.elapsed());
    let busy_marker = if app.busy {
        const FRAMES: [&str; 4] = [" ◐ ", " ◓ ", " ◑ ", " ◒ "];
        FRAMES[(elapsed.map_or(0, |e| e.as_millis() / 250) % 4) as usize]
    } else {
        " ● "
    };
    let elapsed_note = match (app.busy, elapsed) {
        (true, Some(e)) => format!(" · {}s", e.as_secs()),
        _ => String::new(),
    };
    let bg_note = match app.bg_running.len() {
        0 => String::new(),
        1 => " · 1 bg task running".into(),
        n => format!(" · {n} bg tasks running"),
    };
    let bg_note = if app.btw_busy {
        format!("{bg_note} · btw pending")
    } else {
        bg_note
    };
    let bg_note = match app.queue.len() {
        0 => bg_note,
        n => format!("{bg_note} · {n} queued"),
    };
    // Context gauge: estimated fill of the working num_ctx, colored by how
    // close the next request is to the window (compaction kicks in near the
    // top, so red is "compaction imminent", not "about to fail").
    let (ctx_note, ctx_color) = match app.ctx_gauge {
        Some((used, limit)) => {
            let pct = (used.saturating_mul(100) / limit).min(999);
            let color = match pct {
                0..=59 => t.ok,
                60..=84 => t.warn,
                _ => t.error,
            };
            (
                format!("ctx {pct}%{} · ", fmt_ctx_detail(used, limit)),
                color,
            )
        }
        None => (String::new(), t.muted),
    };
    let status = Line::from(vec![
        Span::styled(
            format!(" {} ", app.model),
            Style::default().fg(t.sel_fg).bg(t.accent),
        ),
        Span::styled(
            busy_marker,
            Style::default().fg(if app.busy { t.warn } else { t.ok }),
        ),
        Span::styled(
            if app.sleeping {
                "∞ Sleeping · "
            } else if app.persistent.enabled {
                "∞ Persistent · "
            } else {
                ""
            },
            Style::default().fg(t.accent),
        ),
        Span::styled(ctx_note, Style::default().fg(ctx_color)),
        Span::styled(
            format!("{}{elapsed_note}", app.status),
            Style::default().fg(t.muted),
        ),
        Span::styled(bg_note, Style::default().fg(t.warn)),
        Span::styled(scroll_note, Style::default().fg(t.warn)),
    ]);
    frame.render_widget(Paragraph::new(status), status_area);

    // Input pane.
    let line_count = app.input.lines().count();
    let input_title = if app.answering.is_some() {
        " your answer (Enter send · Esc skip) ".to_string()
    } else if app.steering.is_some() {
        " input (Tab to steer · Esc to cancel) ".to_string()
    } else if app.busy {
        " input (Esc cancels the running turn) ".to_string()
    } else if line_count > 1 {
        format!(" input ({line_count} lines — all will be sent) ")
    } else {
        " input ".to_string()
    };
    let input_block = Block::bordered()
        .title(input_title)
        .border_style(unfocused_style);
    let input_inner = input_block.inner(input_area);
    frame.render_widget(input_block, input_area);
    app.input_box = input_inner;
    app.cursor = app.cursor.min(app.input.len());
    // Wrap to the pane width so long lines fold instead of running off the
    // right edge; the visible window scrolls to keep the cursor in view.
    let content_w = (input_inner.width as usize).saturating_sub(2).max(1);
    let (rows, cursor_row, cursor_col) = wrap_input(&app.input, app.cursor, content_w);
    let visible = (input_inner.height as usize).max(1);
    let start = if cursor_row >= visible {
        cursor_row + 1 - visible
    } else {
        0
    };
    app.input_first_row = start;
    // Byte ranges per row, needed only to paint a live drag-selection.
    let sel_rows = app.input_sel.map(|_| input_rows(&app.input, content_w));
    let spand = |s: String, rev: bool| -> Span<'static> {
        if rev {
            Span::styled(s, Style::default().add_modifier(Modifier::REVERSED))
        } else {
            Span::raw(s)
        }
    };
    let mut lines: Vec<Line> = Vec::new();
    for (i, row) in rows.iter().enumerate().skip(start).take(visible) {
        // ❯ marks the very first row; every wrap/continuation row gets ….
        let prefix = if i == 0 { "❯ " } else { "… " };
        let mut spans = vec![Span::styled(prefix, Style::default().fg(t.accent))];
        let n = row.chars().count();
        // Selected char range within this row (byte range → char offsets).
        let sel = sel_rows.as_ref().and_then(|sr| {
            let (text, s, e) = sr.get(i)?;
            let (x, y) = app.input_sel?;
            let (a, b) = (x.min(y), x.max(y));
            let lo = a.max(*s).min(*e);
            let hi = b.max(*s).min(*e);
            let from = text.get(..lo.checked_sub(*s)?)?.chars().count();
            let to = text
                .get(..hi.saturating_sub(*s).min(text.len()))?
                .chars()
                .count();
            (from < to).then_some((from, to))
        });
        let cursor_at = (i == cursor_row).then_some(cursor_col.min(n));
        let reversed =
            |ci: usize| sel.is_some_and(|(f, t)| ci >= f && ci < t) || cursor_at == Some(ci);
        let mut run = String::new();
        let mut run_rev = false;
        for (ci, ch) in row.chars().enumerate() {
            let rev = reversed(ci);
            if rev != run_rev && !run.is_empty() {
                spans.push(spand(std::mem::take(&mut run), run_rev));
            }
            run_rev = rev;
            run.push(ch);
        }
        if !run.is_empty() {
            spans.push(spand(run, run_rev));
        }
        if cursor_at == Some(n) {
            // Cursor one past the last char: a reversed blank cell.
            spans.push(spand(" ".to_string(), true));
        }
        lines.push(Line::from(spans));
    }
    frame.render_widget(Paragraph::new(lines), input_inner);

    // Completion popups anchored above the input pane, filtered live by
    // what's typed; Up/Down select, Tab completes, Enter runs (commands).
    // Commands (input starts with '/') and @-file mentions are mutually
    // exclusive by construction.
    let palette = app.palette();
    let mention = if palette.is_empty() {
        app.mention_palette()
    } else {
        vec![]
    };
    let (entries, popup_title): (Vec<(String, String, String)>, &str) = if !palette.is_empty() {
        (
            palette,
            " commands — ↑↓ select · Tab complete · Enter run · Esc dismiss ",
        )
    } else {
        (
            mention
                .into_iter()
                .map(|p| (format!("@{p}"), String::new(), String::new()))
                .collect(),
            " files — ↑↓ select · Tab attach outline · Esc dismiss ",
        )
    };
    if !entries.is_empty() {
        app.palette_idx = app.palette_idx.min(entries.len() - 1);
        let rows = entries.len().min(8);
        let height = (rows + 2) as u16;
        let width = (frame.area().width.saturating_sub(2)).min(72);
        let area = Rect {
            x: input_area.x,
            y: input_area.y.saturating_sub(height),
            width,
            height,
        };
        // Keep the selection inside the visible window when the list scrolls.
        let start = (app.palette_idx + 1).saturating_sub(rows);
        let mut lines: Vec<Line> = Vec::with_capacity(rows);
        for (row, (name, args, desc)) in entries.iter().enumerate().skip(start).take(rows) {
            let selected = row == app.palette_idx;
            let left = if args.is_empty() {
                name.to_string()
            } else {
                format!("{name} {args}")
            };
            let base = if selected {
                Style::default().bg(t.accent).fg(t.sel_fg)
            } else {
                Style::default()
            };
            let pad = (width as usize).saturating_sub(2 + 30 + desc.len());
            lines.push(Line::from(vec![
                Span::styled(format!(" {left:<29} "), base.add_modifier(Modifier::BOLD)),
                Span::styled(
                    desc.to_string(),
                    if selected {
                        base
                    } else {
                        Style::default().fg(t.muted)
                    },
                ),
                Span::styled(" ".repeat(pad), base),
            ]));
        }
        let block = Block::bordered()
            .title(popup_title)
            .border_style(Style::default().fg(t.accent));
        let inner = block.inner(area);
        frame.render_widget(Clear, area);
        frame.render_widget(block, area);
        frame.render_widget(Paragraph::new(lines), inner);
    }

    // Interactive picker overlay (model/session selection, elicit choices) —
    // drawn last so it sits on top of everything.
    if let Some(p) = &mut app.picker {
        p.selected = p.selected.min(p.items.len().saturating_sub(1));
        let rows = p.items.len().min(10);
        let height = (rows + 2) as u16;
        let width = (frame.area().width.saturating_sub(8)).clamp(40, 90);
        let area = Rect {
            x: (frame.area().width.saturating_sub(width)) / 2,
            y: input_area.y.saturating_sub(height),
            width,
            height,
        };
        let start = (p.selected + 1).saturating_sub(rows);
        let inner_w = width.saturating_sub(2) as usize;
        let mut lines: Vec<Line> = Vec::with_capacity(rows);
        for (row, item) in p.items.iter().enumerate().skip(start).take(rows) {
            let selected = row == p.selected;
            let base = if selected {
                Style::default().bg(t.accent).fg(t.sel_fg)
            } else {
                Style::default()
            };
            let label: String = item.label.chars().take(inner_w.saturating_sub(4)).collect();
            let detail: String = item
                .detail
                .chars()
                .take(inner_w.saturating_sub(label.len() + 5))
                .collect();
            let pad = inner_w.saturating_sub(
                2 + label.chars().count()
                    + if detail.is_empty() {
                        0
                    } else {
                        detail.chars().count() + 2
                    },
            );
            let mut spans = vec![Span::styled(
                format!(" {label} "),
                base.add_modifier(Modifier::BOLD),
            )];
            if !detail.is_empty() {
                spans.push(Span::styled(
                    format!(" {detail}"),
                    if selected {
                        base
                    } else {
                        Style::default().fg(t.muted)
                    },
                ));
            }
            spans.push(Span::styled(" ".repeat(pad), base));
            lines.push(Line::from(spans));
        }
        let title: String = p.title.chars().take(inner_w.saturating_sub(28)).collect();
        let block = Block::bordered()
            .title(format!(" {title} — ↑↓ · Enter · Esc "))
            .border_style(Style::default().fg(t.warn));
        let inner = block.inner(area);
        frame.render_widget(Clear, area);
        frame.render_widget(block, area);
        frame.render_widget(Paragraph::new(lines), inner);
    }

    // Config-editing modal: a GUI editor holds the file open in its own
    // window. Dim the whole frame and show a centered "close the file"
    // notice so the TUI stays visibly present (not blanked) while it waits.
    if let Some((editor, path)) = &app.editing_file {
        // Dim everything behind the modal without restyling each span: a
        // full-frame DIM overlay reads as "greyed out / inactive".
        frame.render_widget(
            Block::new().style(Style::default().add_modifier(Modifier::DIM)),
            frame.area(),
        );
        let body = vec![
            Line::from(Span::styled(
                "⚙  Editing config",
                Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
            )),
            Line::raw(""),
            Line::from(Span::styled(path.clone(), Style::default().fg(t.muted))),
            Line::raw(""),
            Line::from(Span::styled(
                format!("Open in {editor}. Save and close the file to reload."),
                Style::default().fg(t.fg.unwrap_or(Color::Reset)),
            )),
            Line::from(Span::styled(
                "The rift window is waiting — it resumes on its own.",
                Style::default().fg(t.muted),
            )),
        ];
        let width = frame.area().width.saturating_sub(8).clamp(40, 76);
        let height = (body.len() as u16 + 2).min(frame.area().height);
        let area = Rect {
            x: (frame.area().width.saturating_sub(width)) / 2,
            y: (frame.area().height.saturating_sub(height)) / 2,
            width,
            height,
        };
        let block = Block::bordered()
            .title(" close the file to continue ")
            .border_style(Style::default().fg(t.warn));
        let inner = block.inner(area);
        frame.render_widget(Clear, area);
        frame.render_widget(block, area);
        frame.render_widget(
            Paragraph::new(body).alignment(ratatui::layout::Alignment::Center),
            inner,
        );
    }

    // Release-notes popup: dimmed background + a centered, scrollable box.
    // Drawn last so it sits above every pane and the picker.
    if let Some(n) = &mut app.notes_popup {
        frame.render_widget(
            Block::new().style(Style::default().add_modifier(Modifier::DIM)),
            frame.area(),
        );
        let fw = frame.area().width;
        let fh = frame.area().height;
        let width = fw.saturating_sub(6).clamp(40, 92);
        let height = fh.saturating_sub(4).clamp(6, 30);
        let area = Rect {
            x: (fw.saturating_sub(width)) / 2,
            y: (fh.saturating_sub(height)) / 2,
            width,
            height,
        };
        let inner_w = width.saturating_sub(2) as usize;
        let inner_h = height.saturating_sub(2) as usize;
        let all = render_notes_lines(&n.body, inner_w, &t);
        // Clamp scroll so the last page can't scroll off into blank space,
        // and write the clamped value back (End/`G` sets usize::MAX).
        let max_scroll = all.len().saturating_sub(inner_h);
        n.scroll = n.scroll.min(max_scroll);
        let more = if n.scroll < max_scroll {
            " ↓ more "
        } else {
            ""
        };
        let shown: Vec<Line> = all.into_iter().skip(n.scroll).take(inner_h).collect();
        let title: String = n.title.chars().take(inner_w.saturating_sub(26)).collect();
        let block = Block::bordered()
            .title(format!(" What's new — {title} "))
            .title_bottom(format!(" ↑↓ scroll · Esc close{more}"))
            .border_style(Style::default().fg(t.accent));
        let inner = block.inner(area);
        frame.render_widget(Clear, area);
        frame.render_widget(block, area);
        frame.render_widget(Paragraph::new(shown), inner);
    }
}

/// Style + word-wrap the raw changelog body for the popup: `**bold**` runs
/// render in the accent color, `- ` list items get a `•` and a hanging
/// indent, everything wrapped to `width`. Kept deliberately small — this is
/// one embedded document, not a general markdown renderer.
pub(super) fn render_notes_lines(
    body: &[String],
    width: usize,
    t: &theme::Theme,
) -> Vec<Line<'static>> {
    let width = width.max(8);
    let base = Style::default().fg(t.fg.unwrap_or(Color::Reset));
    let bold = Style::default().fg(t.accent).add_modifier(Modifier::BOLD);
    let mut out: Vec<Line> = Vec::new();
    for raw in body {
        let trimmed = raw.trim_start();
        let (prefix, indent, content) = if let Some(rest) = trimmed.strip_prefix("- ") {
            ("• ", "  ", rest)
        } else if let Some(rest) = trimmed.strip_prefix("* ") {
            ("• ", "  ", rest)
        } else {
            ("", "", trimmed)
        };
        if content.is_empty() {
            out.push(Line::raw(""));
            continue;
        }
        // Split the content into styled runs on `**` boundaries, then greedily
        // word-wrap those runs into lines of at most `width`.
        let runs = split_bold(content, base, bold);
        let mut line: Vec<Span> = vec![Span::styled(prefix.to_string(), bold)];
        let mut col = prefix.chars().count();
        let mut first = true;
        for (style, text) in runs {
            for word in text.split_inclusive(' ') {
                let wlen = word.chars().count();
                if !first && col + wlen > width {
                    out.push(Line::from(std::mem::take(&mut line)));
                    line.push(Span::raw(indent.to_string()));
                    col = indent.chars().count();
                }
                line.push(Span::styled(word.to_string(), style));
                col += wlen;
                first = false;
            }
        }
        if !line.is_empty() {
            out.push(Line::from(line));
        }
    }
    out
}

/// Split a string on `**…**` into (style, text) runs — bold inside the
/// markers, base outside. Unbalanced markers fall back to base text.
pub(super) fn split_bold(s: &str, base: Style, bold: Style) -> Vec<(Style, String)> {
    let mut runs = vec![];
    let mut rest = s;
    while let Some(open) = rest.find("**") {
        if open > 0 {
            runs.push((base, rest[..open].to_string()));
        }
        let after = &rest[open + 2..];
        match after.find("**") {
            Some(close) => {
                runs.push((bold, after[..close].to_string()));
                rest = &after[close + 2..];
            }
            None => {
                // No closing marker — emit the rest verbatim (with the `**`).
                runs.push((base, rest[open..].to_string()));
                rest = "";
                break;
            }
        }
    }
    if !rest.is_empty() {
        runs.push((base, rest.to_string()));
    }
    runs
}
