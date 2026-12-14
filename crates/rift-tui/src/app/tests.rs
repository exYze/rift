use super::draw::*;
use super::editor::*;
use super::input::*;
use super::render::*;
use super::*;

#[test]
fn split_bold_handles_markers_and_wraps_notes() {
    let base = Style::default();
    let bold = Style::default().add_modifier(Modifier::BOLD);
    // Balanced markers → bold run between, base runs outside.
    let runs = split_bold("a **b** c", base, bold);
    assert_eq!(
        runs.iter().map(|(_, s)| s.as_str()).collect::<Vec<_>>(),
        vec!["a ", "b", " c"]
    );
    assert!(runs[1].0.add_modifier.contains(Modifier::BOLD));
    assert!(!runs[0].0.add_modifier.contains(Modifier::BOLD));
    // Unbalanced marker → the remainder stays verbatim (no panic, no drop).
    let runs = split_bold("x **y", base, bold);
    assert_eq!(
        runs.iter().map(|(_, s)| s.clone()).collect::<String>(),
        "x **y"
    );

    // render_notes_lines: a bullet gets a marker, and a line longer than
    // the width wraps onto more than one display line.
    let t = theme::DARK;
    let lines = render_notes_lines(
        &["- **feat**: a reasonably long sentence that must wrap here".into()],
        20,
        &t,
    );
    assert!(lines.len() >= 2, "long bullet should wrap");
    let first: String = lines[0].spans.iter().map(|s| s.content.as_ref()).collect();
    assert!(first.starts_with("• "), "bullet marker missing: {first:?}");
}

#[test]
fn input_wraps_to_width_and_tracks_cursor() {
    // A single long line folds into ceil(len/width) rows instead of
    // running off the edge — the reported bug.
    let (rows, cr, cc) = wrap_input("abcdefghij", 0, 4);
    assert_eq!(rows, vec!["abcd", "efgh", "ij"]);
    assert_eq!((cr, cc), (0, 0));
    // Cursor mid-text lands on the right wrapped row/column.
    let (_, cr, cc) = wrap_input("abcdefghij", 6, 4);
    assert_eq!((cr, cc), (1, 2)); // 6/4 = row 1, 6%4 = col 2
                                  // Cursor at the very end of a full-width line gets its own row so it
                                  // stays visible (terminal-style wrap), not clipped past the edge.
    let (rows, cr, cc) = wrap_input("abcd", 4, 4);
    assert_eq!(rows, vec!["abcd", ""]);
    assert_eq!((cr, cc), (1, 0));
    // Explicit newlines still split; continuation rows are counted.
    let (rows, _, _) = wrap_input("hello world\nbye", 999, 5);
    assert_eq!(rows, vec!["hello", " worl", "d", "bye"]);
    // Empty input is one row; height includes the two borders.
    assert_eq!(wrap_input("", 0, 4).0, vec![String::new()]);
    assert_eq!(input_height("", 0, 80), 3);
}

#[test]
fn input_pane_renders_long_line_across_multiple_rows() {
    // End-to-end render at a narrow width: a long line must appear on
    // several rows, not run off the right edge (the reported bug).
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    let mut app = App::new(
        String::new(),
        vec![],
        theme::DARK,
        std::path::PathBuf::from("."),
    );
    app.input = "x".repeat(100);
    app.cursor = app.input.len();
    let mut term = Terminal::new(TestBackend::new(30, 20)).unwrap();
    term.draw(|f| draw(f, &mut app)).unwrap();
    let buf = term.backend().buffer();
    let mut rows_with_text = 0;
    for y in 0..buf.area.height {
        let mut s = String::new();
        for x in 0..buf.area.width {
            s.push_str(buf[(x, y)].symbol());
        }
        if s.contains("xx") {
            // No row may overflow the frame width.
            assert!(s.chars().count() <= 30, "row wider than frame: {s:?}");
            rows_with_text += 1;
        }
    }
    assert!(
        rows_with_text >= 2,
        "input did not wrap (rows_with_text={rows_with_text})"
    );
}

#[test]
fn input_height_grows_with_wrapping_and_is_capped() {
    // Narrow terminal: a line that fits at full width now wraps to more
    // rows, so the box grows — this is the fix for text disappearing.
    let long = "x".repeat(50);
    assert!(input_height(&long, 0, 20) > input_height(&long, 0, 200));
    // But never past the cap (+2 borders), so a huge paste can't eat the
    // whole screen — it scrolls instead.
    let huge = "y".repeat(10_000);
    assert_eq!(input_height(&huge, 0, 30), (MAX_INPUT_ROWS + 2) as u16);
}

#[test]
fn gui_editors_recognized_terminal_editors_left_to_handover() {
    // GUI editors keep the TUI up with the modal; recognizing these is
    // what fixes the notepad "blank terminal" bug.
    for e in [
        "notepad",
        "code",
        "code -w",
        "cursor",
        "subl",
        "gedit",
        "zed",
        "notepad++",
    ] {
        assert!(editor_is_gui(e), "{e} should be treated as a GUI editor");
    }
    // Terminal editors (and anything unknown) MUST fall to the TTY
    // handover — misclassifying one as GUI leaves it fighting the TUI
    // for the console. Full paths and .exe suffixes still classify.
    for e in [
        "vim",
        "vi",
        "nvim",
        "nano",
        "hx",
        "emacs",
        "micro",
        "some-unknown-editor",
    ] {
        assert!(!editor_is_gui(e), "{e} must use the TTY handover");
    }
    // Full paths classify by basename — using each platform's own
    // separator (backslash is not a path separator on Unix).
    #[cfg(windows)]
    {
        assert!(editor_is_gui(r"C:\Program Files\Notepad++\notepad++.exe"));
        assert!(!editor_is_gui(r"C:\tools\vim\vim.exe"));
    }
    #[cfg(not(windows))]
    {
        assert!(editor_is_gui("/usr/bin/gedit"));
        assert!(!editor_is_gui("/usr/local/bin/nvim"));
    }
}

#[test]
fn config_editor_beats_env_and_blank_means_unset() {
    set_config_editor(Some("code -w".into()));
    assert_eq!(
        resolve_editor_with_source(),
        ("code -w".into(), "config \"editor\"")
    );
    // Whitespace-only is treated as unset, falling through to the env
    // vars / default (which of those wins depends on the test env, so
    // only the source not being "config" is asserted).
    set_config_editor(Some("   ".into()));
    assert_ne!(resolve_editor_with_source().1, "config \"editor\"");
    set_config_editor(None);
}

#[test]
fn default_editor_prefers_terminal_over_notepad() {
    // The whole point of the probe: any terminal editor on PATH beats
    // notepad, and `edit` (in-box on Windows 11) wins when present.
    let all = pick_terminal_editor(|_| true);
    assert_eq!(all.as_deref(), Some("edit"));
    let vim_only = pick_terminal_editor(|name| name == "vim");
    assert_eq!(vim_only.as_deref(), Some("vim"));
    // Notepad is strictly a last resort — never picked by the probe
    // itself, only by `default_editor` when the probe comes up empty.
    assert_eq!(pick_terminal_editor(|_| false), None);
    // Everything the probe can return must take the TTY handover, not
    // the GUI modal — otherwise the "fix" reintroduces the popup.
    for name in ["edit", "nano", "vim", "nvim", "vi", "hx", "micro"] {
        let picked = pick_terminal_editor(|n| n == name).unwrap();
        assert!(!editor_is_gui(&picked), "{picked} must not classify as GUI");
    }
}

#[test]
fn logo_scales_to_width_and_always_fits() {
    // Every variant must fit the width it was asked for; the pixel grid
    // rows must agree on width or the letters shear.
    for row in LOGO_GRID {
        assert_eq!(row.len(), LOGO_GRID[0].len());
    }
    for w in [10, 20, 27, 28, 41, 42, 80, 84, 120, 300] {
        for line in logo_art(w) {
            assert!(
                line.chars().count() <= w,
                "logo line wider than pane at w={w}"
            );
        }
    }
    // Tier selection: 2x pixel art on wide panes, 1x when it fits,
    // box-drawing fallback, then plain text.
    assert_eq!(logo_art(84).len(), LOGO_GRID.len() * 2);
    assert_eq!(logo_art(42).len(), LOGO_GRID.len());
    assert_eq!(logo_art(28).len(), LOGO_SMALL.len());
    assert_eq!(logo_art(10), vec!["r i f t".to_string()]);
    // The cap keeps huge terminals at 2x rather than a screen-filling 7x.
    assert_eq!(logo_art(300).len(), LOGO_GRID.len() * 2);
}

#[tokio::test]
async fn btw_without_provider_reports_cleanly() {
    // A ctx with no sub-agent handle (fresh, no frontend install) must
    // produce a friendly error effect, not hang or panic.
    let (fx, mut rx) = mpsc::unbounded_channel();
    let ctx = rift_core::ToolCtx::new(std::env::temp_dir());
    spawn_btw(
        fx,
        ctx,
        std::env::temp_dir().join("no-such-session.json"),
        vec![],
        "hi?".into(),
    );
    match tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap()
    {
        UiEffect::Btw { ok, reply, .. } => {
            assert!(!ok);
            assert!(reply.contains("no provider"));
        }
        _ => panic!("expected Btw effect"),
    }
}

/// Live test against a local OpenAI-compatible server — runs only when
/// the env vars are set (same self-skip pattern as the provider live
/// suites):
/// `RIFT_BTW_TEST_URL=http://host:8000/v1 RIFT_BTW_TEST_MODEL=<model> cargo test btw_live`
#[tokio::test]
async fn btw_live_side_question() {
    let (Ok(url), Ok(model)) = (
        std::env::var("RIFT_BTW_TEST_URL"),
        std::env::var("RIFT_BTW_TEST_MODEL"),
    ) else {
        eprintln!("skipping: set RIFT_BTW_TEST_URL and RIFT_BTW_TEST_MODEL to run");
        return;
    };
    let ctx = rift_core::ToolCtx::new(std::env::temp_dir());
    ctx.set_subagent(rift_core::SubAgentHandle {
        client: std::sync::Arc::new(rift_openai::OpenAiClient::new(&url, None)),
        cfg: rift_core::AgentConfig {
            model,
            ..Default::default()
        },
        factory: None,
        roles: std::collections::HashMap::new(),
        personas: vec![],
    });
    // A session snapshot the side question should see through.
    let session = std::env::temp_dir().join("rift-btw-test-session.json");
    let saved = rift_core::SavedSession {
        model: "test".into(),
        saved_at: 0,
        cwd: ".".into(),
        messages: vec![
            Message::system("You are a coding agent."),
            Message::user("The secret project codename is ZEPHYR-9."),
            Message {
                role: Role::Assistant,
                content: "Noted — the codename is ZEPHYR-9.".into(),
                thinking: None,
                tool_calls: vec![],
                tool_name: None,
                tool_call_id: None,
                provider_data: None,
                images: vec![],
            },
        ],
        plan: vec![],
    };
    std::fs::write(&session, serde_json::to_string(&saved).unwrap()).unwrap();

    let (fx, mut rx) = mpsc::unbounded_channel();
    spawn_btw(
        fx,
        ctx,
        session,
        vec![],
        "btw, what was the codename again? Reply with just it.".into(),
    );
    match tokio::time::timeout(Duration::from_secs(120), rx.recv())
        .await
        .unwrap()
        .unwrap()
    {
        UiEffect::Btw { ok, reply, .. } => {
            println!("btw reply: {reply}");
            assert!(ok, "side question failed: {reply}");
            assert!(
                reply.to_uppercase().contains("ZEPHYR"),
                "answer ignored conversation context: {reply}"
            );
        }
        _ => panic!("expected Btw effect"),
    }
}

#[test]
fn seed_user_preview_collapses_walls_and_strips_notes() {
    // Short messages pass through untouched.
    assert_eq!(seed_user_preview("hi there"), "hi there");
    // Long expanded prompts collapse to a head + count.
    let wall = (1..=30)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let seeded = seed_user_preview(&wall);
    assert!(seeded.starts_with("line 1\n"));
    assert!(seeded.ends_with("… [22 more lines]"), "got: {seeded}");
    // The Esc-interrupt note is bookkeeping, not something to re-show.
    let noted = "[note: the user pressed Esc to CANCEL your previous, incomplete turn. Treat that \
                 interrupted task as abandoned — do NOT resume it unless this message asks you to.]\n\nwhat is 2+2?";
    assert_eq!(seed_user_preview(noted), "what is 2+2?");
}

#[test]
fn bg_command_accepts_any_whitespace_after_the_name() {
    assert!(is_bg_command("/bg"));
    assert!(is_bg_command("  /bg audit the crates"));
    assert!(is_bg_command("/bg\naudit the crates"));
    assert!(is_bg_command("/bg\taudit"));
    assert!(!is_bg_command("/bgx"));
    assert!(!is_bg_command("/btw what is this"));
}

#[test]
fn sealed_blocks_do_not_absorb_streamed_text() {
    let mut pane = Pane::new();
    pane.push_sealed(Kind::Assistant, "/bg #1 report:\nall good".into());
    pane.append_stream(Kind::Assistant, "main reply");
    assert_eq!(pane.blocks.len(), 2);
    assert_eq!(pane.blocks[1].text, "main reply");
}

#[test]
fn pasted_text_lands_at_the_cursor_as_one_insert() {
    // Ctrl+V / right-click arrive as an InsertInput effect, because the
    // clipboard read runs off the UI thread. The insert must behave like
    // bracketed paste: whole clipboard at once, CRLF normalized, so a
    // pasted stack trace cannot send its first line by itself.
    let mut app = App::new("m".into(), vec![], theme::DARK, std::env::temp_dir());
    app.input = "see: ".into();
    app.cursor = app.input.len();
    app.handle_ui_effect(UiEffect::InsertInput("one\r\ntwo\rthree".into()));
    assert_eq!(app.input, "see: one\ntwo\nthree");
    assert_eq!(app.cursor, app.input.len());
    assert!(
        app.status.contains("pasted 13 chars"),
        "status was {:?}",
        app.status
    );

    // A second paste goes in wherever the cursor now sits, not at the end.
    app.cursor = 3; // between "see" and ":"
    app.handle_ui_effect(UiEffect::InsertInput("!".into()));
    assert_eq!(app.input, "see!: one\ntwo\nthree");
    assert_eq!(app.cursor, 4);
}

#[test]
fn apply_theme_switches_and_rejects_unknown() {
    // Regression: theme switching is UI-side; both the typed form and
    // the picker route through apply_theme (the picker used to forward
    // "/theme <name>" to the agent dispatcher → "unknown command").
    let mut app = App::new("m".into(), vec![], theme::DARK, std::env::temp_dir());
    app.apply_theme("mono");
    assert_eq!(app.theme.name, "mono");
    app.apply_theme("dracula");
    assert_eq!(app.theme.name, "dracula");
    app.apply_theme("not-a-theme");
    assert_eq!(app.theme.name, "dracula"); // unchanged, warning pushed
    assert!(app.transcript.raw_text().contains("unknown theme"));
}

#[test]
fn sanitize_strips_ansi_and_controls_expands_tabs() {
    assert_eq!(sanitize_for_pane("\x1b[1;32m✓\x1b[0m ok"), "✓ ok");
    assert_eq!(sanitize_for_pane("a\tb"), "a    b");
    assert_eq!(sanitize_for_pane("line1\r\nline2"), "line1\nline2");
    assert_eq!(sanitize_for_pane("\x1b]0;win title\x07text"), "text");
    assert_eq!(sanitize_for_pane("bell\x07backspace\x08"), "bellbackspace");
    assert_eq!(sanitize_for_pane("plain text"), "plain text");
}

#[test]
fn interval_parses_units_and_rejects_junk() {
    assert_eq!(parse_interval("30s"), Some(Duration::from_secs(30)));
    assert_eq!(parse_interval("5m"), Some(Duration::from_secs(300)));
    assert_eq!(parse_interval("2h"), Some(Duration::from_secs(7200)));
    assert_eq!(parse_interval("45"), Some(Duration::from_secs(45)));
    assert_eq!(parse_interval("0s"), None);
    assert_eq!(parse_interval("m"), None);
    assert_eq!(parse_interval(""), None);
    assert_eq!(parse_interval("soon"), None);
    assert_eq!(parse_interval("5x"), None);

    assert_eq!(fmt_interval(Duration::from_secs(90)), "90s");
    assert_eq!(fmt_interval(Duration::from_secs(300)), "5m");
    assert_eq!(fmt_interval(Duration::from_secs(7200)), "2h");
}

#[test]
fn goal_met_is_line_anchored() {
    assert!(goal_met("All tests pass.\nGOAL MET — 42/42 green"));
    assert!(goal_met("  GOAL MET: verified with cargo test"));
    // Mentions mid-sentence (echoing the instruction) don't count.
    assert!(!goal_met("I will write GOAL MET once the suite is green."));
    assert!(!goal_met("still two failures — not done yet"));
    assert!(!goal_met(""));
}

#[test]
fn scope_flag_parses_and_placements_differ() {
    assert_eq!(
        parse_scope_flag(" make coffee"),
        (false, "make coffee".into())
    );
    assert_eq!(
        parse_scope_flag(" --global make coffee"),
        (true, "make coffee".into())
    );
    assert_eq!(
        parse_scope_flag(" -g make coffee"),
        (true, "make coffee".into())
    );
    assert_eq!(parse_scope_flag(" --user x"), (true, "x".into()));
    // Flag must be a whole word, not a prefix of the description.
    assert_eq!(
        parse_scope_flag(" --globalist ideas"),
        (false, "--globalist ideas".into())
    );
    assert_eq!(parse_scope_flag(" --global"), (true, String::new()));

    let (dir, scope) = skill_target(false);
    assert_eq!(dir, ".rift/skills");
    assert!(scope.contains("project"));
    let (dir, scope) = skill_target(true);
    assert!(dir.ends_with("rift/skills") && dir != ".rift/skills");
    assert!(scope.contains("every project"));

    let p = mcp_placement(false);
    assert_eq!(p.config_path, ".rift.json");
    assert_eq!(p.args_path, ".rift/mcp/<name>.py");
    assert!(p.trust_note.contains("trust"));
    let p = mcp_placement(true);
    // Global registrations MUST be absolute — relative args resolve
    // against whatever cwd rift happens to run from.
    assert!(
        std::path::Path::new(&p.args_path).is_absolute(),
        "{}",
        p.args_path
    );
    assert!(p.config_path.ends_with("rift/config.json"));
}

#[test]
fn markdown_headings_bullets_and_inline_styles_render() {
    let mut p = Pane::new();
    p.set_syntax(None);
    p.push_block(
        Kind::Assistant,
        "## Results\n- fix applied in `stats.py`\nThis is **important** to know\n#not-a-heading"
            .into(),
    );
    p.rebuild(60, &theme::DARK);
    let lines = &p.wrapped;

    // Heading: hashes stripped, Kind::Heading (bold accent via style_for).
    assert_eq!(lines[0].kind, Kind::Heading);
    assert_eq!(lines[0].text, "Results");

    // Bullet marker becomes •, inline code gets a code-colored span.
    assert!(
        lines[1].text.starts_with("• fix applied in "),
        "{}",
        lines[1].text
    );
    let spans = lines[1].spans.as_ref().expect("inline code produces spans");
    assert!(spans
        .iter()
        .any(|(c, s)| s.trim() == "stats.py" && *c == theme::DARK.code));
    assert!(!lines[1].text.contains('`'), "backticks must be consumed");

    // Bold: markers consumed, accent-colored span.
    let spans = lines[2].spans.as_ref().expect("bold produces spans");
    assert!(spans
        .iter()
        .any(|(c, s)| s.trim() == "important" && *c == theme::DARK.accent));
    assert!(!lines[2].text.contains("**"));

    // A #hashtag without a following space is NOT a heading.
    assert_eq!(lines[3].kind, Kind::Assistant);
    assert_eq!(lines[3].text, "#not-a-heading");
}

#[test]
fn markdown_inline_spans_wrap_by_words() {
    let spans = vec![
        (Color::Reset, "alpha beta".to_string()),
        (Color::Red, "gamma".to_string()),
    ];
    let wrapped = wrap_spans(&spans, 11);
    // "alpha beta" fits line 1 (10 cols); "gamma" wraps to line 2.
    assert_eq!(wrapped.len(), 2);
    assert_eq!(
        wrapped[0]
            .iter()
            .map(|(_, s)| s.as_str())
            .collect::<String>(),
        "alpha beta"
    );
    assert_eq!(wrapped[1][0], (Color::Red, "gamma".to_string()));

    // Unclosed markers render literally, nothing is eaten.
    let spans = md_inline_spans("a `dangling and **half", &theme::DARK);
    let text: String = spans.iter().map(|(_, s)| s.as_str()).collect();
    assert_eq!(text, "a `dangling and **half");
}

#[test]
fn rules_and_table_delims_detect() {
    assert!(md_is_rule("---"));
    assert!(md_is_rule("  ────────────  "));
    assert!(md_is_rule(&"-".repeat(72)));
    assert!(md_is_rule("========"));
    assert!(!md_is_rule("--"));
    assert!(!md_is_rule("- item"));
    assert!(!md_is_rule("a---b"));

    assert!(md_is_table_delim("|---|---|"));
    assert!(md_is_table_delim("| :--- | :--: |"));
    assert!(!md_is_table_delim("| File | Purpose |"));
    assert!(!md_is_table_delim("just text"));
}

#[test]
fn tables_render_as_aligned_columns() {
    let lines = md_render_table(
        "| File | Purpose |",
        &[
            "| `README.md` | Project overview |",
            "| main.py | FastAPI entry point |",
        ],
        60,
        &theme::DARK,
    );
    // header + rule + 2 body rows
    assert_eq!(lines.len(), 4);
    // Backticks are consumed, columns align at the same offset.
    assert!(lines[2].text.starts_with("README.md"));
    assert!(!lines[2].text.contains('`') && !lines[2].text.contains('|'));
    let col2 = |s: &str| {
        s.find("Purpose")
            .or_else(|| s.find("Project"))
            .or_else(|| s.find("FastAPI"))
            .unwrap()
    };
    assert_eq!(col2(&lines[0].text), col2(&lines[2].text));
    assert_eq!(col2(&lines[2].text), col2(&lines[3].text));
    assert!(lines[1].text.starts_with('─'), "rule under the header");

    // Over-wide tables shrink and truncate with … instead of wrapping.
    let narrow = md_render_table(
        "| A | B |",
        &["| averyveryverylongcellvaluethatcannotfit | second |"],
        20,
        &theme::DARK,
    );
    assert!(narrow.iter().all(|l| l.text.chars().count() <= 20));
    assert!(narrow[2].text.contains('…'));
}

#[test]
fn tool_call_summaries_lead_with_the_salient_arg() {
    assert_eq!(
        tool_call_summary("read", r#"{"path":"backend/main.py"}"#),
        "→ read backend/main.py"
    );
    let s = tool_call_summary(
        "edit",
        r#"{"path":"stats.py","old_string":"a\nb","new_string":"c"}"#,
    );
    assert!(s.starts_with("→ edit stats.py"), "got: {s}");
    assert!(s.contains("old_string=a b"), "newlines flatten: {s}");
    // Unparseable args fall back to the raw head, capped.
    let raw = tool_call_summary("bash", "not-json");
    assert_eq!(raw, "→ bash not-json");
}

#[test]
fn fenced_code_renders_as_a_labeled_box() {
    let mut p = Pane::new();
    p.set_syntax(None); // flat colors -> deterministic text assertions
    p.push_block(
        Kind::Assistant,
        "before\n```python\nx = 1\n\ny = 2\n```\nafter".into(),
    );
    p.rebuild(40, &theme::DARK);
    let texts: Vec<&str> = p.wrapped.iter().map(|w| w.text.as_str()).collect();

    // Prose around the block survives unchanged.
    assert!(texts.contains(&"before"));
    assert!(texts.contains(&"after"));
    // Language-labeled top border and a bottom border, full width.
    let top = texts
        .iter()
        .find(|t| t.starts_with("╭"))
        .expect("top border");
    assert!(top.starts_with("╭─ python "), "label missing: {top}");
    assert_eq!(top.chars().count(), 40, "top border should span the width");
    assert!(texts.iter().any(|t| t.starts_with("╰")), "bottom border");
    // Raw fences are consumed, never rendered.
    assert!(!texts.iter().any(|t| t.contains("```")), "raw ``` leaked");
    // Content is gutter-prefixed; a blank code line keeps the bar.
    assert!(texts.contains(&"│ x = 1"));
    assert!(texts.contains(&"│ y = 2"));
    assert!(texts.contains(&"│"), "blank code line keeps the gutter");
}

#[test]
fn unterminated_fence_auto_closes_the_box() {
    // Mid-stream: opening fence + content but no closing ``` yet.
    let mut p = Pane::new();
    p.set_syntax(None);
    p.push_block(Kind::Assistant, "```rust\nfn main() {}".into());
    p.rebuild(30, &theme::DARK);
    let texts: Vec<&str> = p.wrapped.iter().map(|w| w.text.as_str()).collect();
    assert!(texts.iter().any(|t| t.starts_with("╭─ rust")));
    assert!(texts.contains(&"│ fn main() {}"));
    assert!(texts.iter().any(|t| t.starts_with("╰")), "box auto-closes");
}

#[test]
fn paste_bursts_are_told_apart_from_typing() {
    let ms = Duration::from_millis;
    // A console paste: keys arrive back to back.
    assert!(is_paste_burst(ms(0), 0, true));
    assert!(is_paste_burst(ms(1), 5, false));
    // Human typing, even fast (200 wpm is ~60ms/char), is not a paste —
    // and a queued mouse-move event must not make it look like one.
    assert!(!is_paste_burst(ms(40), 0, true));
    assert!(!is_paste_burst(ms(300), 0, false));
    // A chunked paste can pause between chunks: the queue signal carries
    // it, but only once a run of keys has already looked pasted.
    assert!(is_paste_burst(ms(40), 9, true));
    assert!(!is_paste_burst(ms(40), 1, true));
    // Nothing queued and a human-sized gap: a keystroke, whatever came
    // before it — this is the Enter that finally sends a pasted block.
    assert!(!is_paste_burst(ms(40), 9, false));
}

#[test]
fn drag_selection_extracts_pane_text() {
    let mut p = Pane::new();
    p.push_line(Kind::Info, "first line".into());
    p.push_line(Kind::Info, "second line".into());
    p.push_line(Kind::Info, "third line".into());
    p.rebuild(40, &theme::DARK);
    p.area = Rect {
        x: 0,
        y: 0,
        width: 40,
        height: 10,
    };
    p.view_height = 10;
    // Fewer lines than the viewport: screen row N is wrapped line N.
    p.select_from(6, 0);
    p.select_to(6, 2);
    assert_eq!(p.selected_text().unwrap(), "line\nsecond line\nthird");
    // Dragging backwards selects the same span.
    p.select_from(6, 2);
    p.select_to(6, 0);
    assert_eq!(p.selected_text().unwrap(), "line\nsecond line\nthird");
    // A click without a drag selects nothing.
    p.select_from(3, 1);
    assert!(p.selected_text().is_none());
    // Past the right edge clamps to the end of the line.
    p.select_from(0, 1);
    p.select_to(200, 1);
    assert_eq!(p.selected_text().unwrap(), "second line");
    // A re-wrap moves every line index — the selection must not survive it.
    p.rebuild(20, &theme::DARK);
    assert!(p.sel.is_none());
}

#[test]
fn selection_drops_the_code_box_gutter() {
    let mut p = Pane::new();
    p.set_syntax(None);
    p.push_block(Kind::Assistant, "```\nlet x = 1;\nlet y = 2;\n```".into());
    p.rebuild(40, &theme::DARK);
    p.area = Rect {
        x: 0,
        y: 0,
        width: 40,
        height: 10,
    };
    p.view_height = 10;
    // Rows: 0 = ╭─ code ─…, 1..=2 = gutter-prefixed content.
    assert!(p.wrapped[1].text.starts_with("│ "));
    p.select_from(0, 1);
    p.select_to(200, 2);
    assert_eq!(p.selected_text().unwrap(), "let x = 1;\nlet y = 2;");
}

#[test]
fn selection_highlight_splits_only_the_selected_run() {
    let wl = WrappedLine::plain(Kind::Info, "abcdef".into());
    let line = render_wrapped(&wl, &theme::DARK, Some((2, 4)));
    let texts: Vec<&str> = line.spans.iter().map(|s| s.content.as_ref()).collect();
    assert_eq!(texts, vec!["ab", "cd", "ef"]);
    assert!(line.spans[1]
        .style
        .add_modifier
        .contains(Modifier::REVERSED));
    assert!(!line.spans[0]
        .style
        .add_modifier
        .contains(Modifier::REVERSED));
    assert!(!line.spans[2]
        .style
        .add_modifier
        .contains(Modifier::REVERSED));
    // No selection on this line → one span, untouched.
    let plain = render_wrapped(&wl, &theme::DARK, None);
    assert_eq!(plain.spans.len(), 1);
    assert!(!plain.spans[0]
        .style
        .add_modifier
        .contains(Modifier::REVERSED));

    // Middle lines of a multi-line selection highlight to end of line.
    let sel = Some(((1usize, 3usize), (3usize, 2usize)));
    assert_eq!(selected_cols(sel, 0), None);
    assert_eq!(selected_cols(sel, 1), Some((3, usize::MAX)));
    assert_eq!(selected_cols(sel, 2), Some((0, usize::MAX)));
    assert_eq!(selected_cols(sel, 3), Some((0, 2)));
    assert_eq!(selected_cols(sel, 4), None);
}

#[test]
fn cut_spans_preserves_text_and_colors_across_cuts() {
    let spans = vec![
        (Color::Red, "let x".to_string()),
        (Color::Blue, " = 42;".to_string()),
    ];
    let lines = cut_spans(spans, 6, "  ");
    // 11 content chars at width 6 → two visual lines, each indent-prefixed.
    let text = |l: &Vec<(Color, String)>| l.iter().map(|(_, s)| s.as_str()).collect::<String>();
    assert_eq!(lines.len(), 2);
    assert_eq!(text(&lines[0]), "  let x ");
    assert_eq!(text(&lines[1]), "  = 42;");
    // The char under the cut keeps its span's color.
    assert!(lines[0].iter().any(|(c, s)| *c == Color::Blue && s == " "));
    assert!(lines[1]
        .iter()
        .any(|(c, s)| *c == Color::Blue && s == "= 42;"));
}

#[test]
fn bg_label_keeps_the_first_words() {
    assert_eq!(bg_label("run the test suite"), "run the test suite");
    assert_eq!(
        bg_label("audit every crate for unused dependencies and report"),
        "audit every crate for unused dependencies…"
    );
    assert!(bg_label(&"x".repeat(80)).chars().count() <= 48);
}

#[test]
fn expand_mentions_attaches_outline_and_reports_missing() {
    let dir = std::env::temp_dir().join(format!("rift-mention-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("lib.rs"), "pub fn hello() -> u32 { 41 + 1 }\n").unwrap();

    let (expanded, notes, images) = expand_mentions("check @lib.rs and @nope.rs please", &dir);
    assert!(expanded.starts_with("check @lib.rs and @nope.rs please"));
    assert!(
        expanded.contains("pub fn hello() -> u32"),
        "outline missing: {expanded}"
    );
    assert!(
        !expanded.contains("41 + 1"),
        "body should be elided: {expanded}"
    );
    assert!(notes.iter().any(|n| n.contains("nope.rs not found")));
    assert!(images.is_empty());
    // No mentions → prompt passes through untouched.
    let (same, notes2, _) = expand_mentions("no mentions here", &dir);
    assert_eq!(same, "no mentions here");
    assert!(notes2.is_empty());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn image_mentions_attach_as_data_urls() {
    let dir = std::env::temp_dir().join(format!("rift-img-mention-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // A tiny valid PNG header + junk is fine — attachment doesn't decode.
    std::fs::write(dir.join("shot.png"), [0x89, b'P', b'N', b'G', 1, 2, 3, 4]).unwrap();

    let (expanded, notes, images) = expand_mentions("what's wrong in @shot.png here", &dir);
    assert_eq!(images.len(), 1);
    assert!(
        images[0].starts_with("data:image/png;base64,"),
        "got: {}",
        &images[0][..40]
    );
    assert!(expanded.contains("[attached image shot.png"));
    assert!(
        !expanded.contains("base64"),
        "raw data must not enter the prompt text"
    );
    assert!(notes.iter().any(|n| n.contains("vision-capable")));
    // And the data URL round-trips through the provider-side parser.
    let (mime, data) = rift_ollama::parse_data_url(&images[0]).unwrap();
    assert_eq!(mime, "image/png");
    assert!(!data.is_empty());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn head_of_caps_long_files() {
    let content: String = (0..200).map(|i| format!("line {i}\n")).collect();
    let head = head_of(&content);
    assert!(head.contains("line 79"));
    assert!(!head.contains("line 80\n"));
    assert!(head.contains("120 more lines"));
}

fn pitem(text: &str, done: bool) -> PlanItem {
    PlanItem {
        text: text.into(),
        done,
    }
}

#[test]
fn auto_continue_fires_on_compaction_and_on_abnormal_unfinished_plan() {
    let open = vec![pitem("step 1", true), pitem("step 2", false)];
    // Trigger 1: mid-turn compaction — plan state is irrelevant.
    assert!(auto_continue_due(
        true,
        true,
        TurnEnding::Answered,
        &[],
        0,
        false
    ));
    assert!(auto_continue_due(
        true,
        true,
        TurnEnding::Answered,
        &open,
        2,
        false
    ));
    // Trigger 2: abnormal ending + unfinished items.
    for ending in [
        TurnEnding::Wrapped,
        TurnEnding::Stuck,
        TurnEnding::MaxIterations,
        TurnEnding::Error,
        TurnEnding::Empty,
        TurnEnding::Overflow,
    ] {
        assert!(ending.abnormal());
        assert!(auto_continue_due(false, true, ending, &open, 0, false));
        // No plan (or a done plan) gives trigger 2 nothing to finish.
        assert!(!auto_continue_due(false, true, ending, &[], 0, false));
        assert!(!auto_continue_due(
            false,
            true,
            ending,
            &[pitem("step 1", true)],
            0,
            false
        ));
    }
    // A clean answer never continues on its own, plan or no plan.
    assert!(!auto_continue_due(
        false,
        true,
        TurnEnding::Answered,
        &open,
        0,
        false
    ));
    // Cancelled is the user's doing — never auto-continue after Esc.
    assert!(!auto_continue_due(
        false,
        true,
        TurnEnding::Cancelled,
        &open,
        0,
        false
    ));
    // Compaction continues regardless of the checklist: an all-done list
    // is often stale and must not strand a turn disturbed mid-work.
    assert!(auto_continue_due(
        true,
        true,
        TurnEnding::Answered,
        &[pitem("step 1", true)],
        0,
        false
    ));
}

#[test]
fn auto_continue_respects_cap_typing_and_failed_turns() {
    let open = vec![pitem("step 1", false)];
    // Cap reached — 3 turns in a row is the limit.
    assert!(auto_continue_due(
        true,
        true,
        TurnEnding::Answered,
        &[],
        2,
        false
    ));
    assert!(!auto_continue_due(
        true,
        true,
        TurnEnding::Answered,
        &[],
        3,
        false
    ));
    // The user is typing: their next instruction wins.
    assert!(!auto_continue_due(
        true,
        true,
        TurnEnding::Answered,
        &[],
        0,
        true
    ));
    // The turn never ran (synthesized Done on provider error before any
    // iteration) — nothing happened, nothing to continue.
    assert!(!auto_continue_due(
        true,
        false,
        TurnEnding::Error,
        &[],
        0,
        false
    ));
    assert!(!auto_continue_due(
        false,
        false,
        TurnEnding::Stuck,
        &open,
        0,
        false
    ));
}

#[test]
fn cjk_with_inline_markup_wraps_to_display_width() {
    // Chinese prose is one long "word" (no spaces); with inline code or
    // bold the span wrapper must count terminal cells (wide chars = 2),
    // not chars — otherwise the line overruns the pane and gets clipped
    // at the sidebar.
    let spans = md_inline_spans(
        "VDO（dm-vdo）根本不是文件系统，它是 `device-mapper` 模块，插在**块设备**和文件系统之间，上面可以随意叠加。",
        &theme::DARK,
    );
    let w = 40;
    let lines = wrap_spans(&spans, w);
    assert!(lines.len() > 1, "long CJK prose must wrap");
    for line in &lines {
        let text: String = line.iter().map(|(_, s)| s.as_str()).collect();
        assert!(
            str_cells(&text) <= w,
            "line exceeds {w} cells ({}): {text:?}",
            str_cells(&text)
        );
    }
    let joined: String = lines
        .iter()
        .flat_map(|l| l.iter().map(|(_, s)| s.as_str()))
        .collect();
    assert!(joined.contains("device-mapper") && joined.contains("块设备"));
}

#[test]
fn pane_wraps_cjk_assistant_text_to_pane_width() {
    let mut p = Pane::new();
    p.set_syntax(None);
    p.push_block(
        Kind::Assistant,
        "结论：这不是\"文件系统 vs VDO\"的问题，而是**块层**与文件系统职责不同。VDO 维护自己独立的一套元数据（去重索引、压缩状态），对上层文件系统完全透明，还可以在块层自由做 CoW 和引用计数。".into(),
    );
    p.rebuild(40, &theme::DARK);
    for l in &p.wrapped {
        assert!(
            str_cells(&l.text) <= 40,
            "wrapped line exceeds pane: {:?} ({} cells)",
            l.text,
            str_cells(&l.text)
        );
    }
}

#[test]
fn cjk_tables_fit_pane_width() {
    let lines = md_render_table(
        "| 方案 | 压缩 | 去重 |",
        &[
            "| VDO | ✅ | ✅ |",
            "| ZFS | ✅ | ✅ 块级（但 DDT 极耗内存） |",
        ],
        40,
        &theme::DARK,
    );
    for l in &lines {
        assert!(
            str_cells(&l.text) <= 40,
            "table line exceeds pane: {:?} ({} cells)",
            l.text,
            str_cells(&l.text)
        );
    }
}

#[test]
fn cut_spans_cuts_cjk_by_cells() {
    let spans = vec![(Color::Green, "中文字符测试内容".to_string())];
    let lines = cut_spans(spans, 5, "");
    let text: String = lines
        .iter()
        .flat_map(|l| l.iter().map(|(_, s)| s.as_str()))
        .collect();
    assert_eq!(text, "中文字符测试内容");
    for l in &lines {
        let t: String = l.iter().map(|(_, s)| s.as_str()).collect();
        assert!(str_cells(&t) <= 5, "{t:?} is {} cells", str_cells(&t));
    }
}

#[test]
fn input_wraps_cjk_by_display_width() {
    let (rows, cr, cc) = wrap_input("中文中文中文", 0, 5);
    for r in &rows {
        assert!(str_cells(r) <= 5, "{r:?} is {} cells", str_cells(r));
    }
    assert_eq!((cr, cc), (0, 0));
    // Cursor after three chars lands on row 0's successor at column 2.
    let (_, cr, cc) = wrap_input("中文中文中文", "中文中".len(), 5);
    assert_eq!((cr, cc), (1, 2));
}

#[test]
fn pane_pos_at_maps_cells_to_chars_for_cjk() {
    let mut p = Pane::new();
    p.set_syntax(None);
    p.push_block(Kind::Assistant, "中文abc".into());
    p.rebuild(40, &theme::DARK);
    p.area = Rect {
        x: 0,
        y: 0,
        width: 40,
        height: 10,
    };
    p.view_height = 10;
    // Cells: 中 0-1, 文 2-3, a 4, b 5, c 6. A click inside a wide char
    // snaps to its left edge instead of counting it as one column.
    assert_eq!(p.pos_at(0, 0).1, 0);
    assert_eq!(p.pos_at(1, 0).1, 0);
    assert_eq!(p.pos_at(2, 0).1, 1);
    assert_eq!(p.pos_at(4, 0).1, 2);
    assert_eq!(p.pos_at(5, 0).1, 3);
}

#[test]
fn input_drag_selection_slices_bytes_without_soft_wrap_newlines() {
    let mut app = App::new(
        String::new(),
        vec![],
        theme::DARK,
        std::path::PathBuf::from("."),
    );
    app.input = "abcdefghij".into();
    app.cursor = app.input.len();
    // Inner width 6 → content 4 → rows abcd | efgh | ij.
    app.input_box = Rect {
        x: 0,
        y: 0,
        width: 6,
        height: 3,
    };
    app.input_first_row = 0;
    app.input_sel = Some((0, app.input.len()));
    assert_eq!(app.input_selected_text().as_deref(), Some("abcdefghij"));
    // The same selection mapped back from screen cells: row 1, after
    // "efgh" (prefix cells + 4 content cells) → byte 8.
    assert_eq!(app.input_offset_at(2 + 4, 1), 8);
}

#[test]
fn input_selection_maps_cells_to_bytes_for_cjk() {
    let mut app = App::new(
        String::new(),
        vec![],
        theme::DARK,
        std::path::PathBuf::from("."),
    );
    app.input = "中文abc".into();
    app.cursor = app.input.len();
    app.input_box = Rect {
        x: 0,
        y: 0,
        width: 40,
        height: 3,
    };
    app.input_first_row = 0;
    // The row renders as "❯ 中文abc": 2 prefix cells, then wide chars.
    assert_eq!(app.input_offset_at(2, 0), 0); // before 中
    assert_eq!(app.input_offset_at(4, 0), 3); // after 中
    assert_eq!(app.input_offset_at(6, 0), 6); // after 文
    app.input_sel = Some((0, app.input.len()));
    assert_eq!(app.input_selected_text().as_deref(), Some("中文abc"));
    // Clearing drops it.
    assert!(app.clear_selection());
    assert!(app.input_sel.is_none());
    assert!(app.input_selected_text().is_none());
}

#[test]
fn selection_text_prefers_the_pane_and_covers_the_input() {
    let mut app = App::new(
        String::new(),
        vec![],
        theme::DARK,
        std::path::PathBuf::from("."),
    );
    // No pane selection → the input selection is what a copy takes.
    app.input = "draft".into();
    app.cursor = app.input.len();
    app.input_sel = Some((0, 5));
    assert_eq!(app.selection_text().as_deref(), Some("draft"));
    // A pane selection wins (the sidebar panes are checked first).
    app.transcript
        .push_block(Kind::Assistant, "pane text".into());
    app.transcript.rebuild(40, &theme::DARK);
    app.transcript.sel = Some(Sel {
        anchor: (0, 0),
        cursor: (0, 4),
    });
    assert_eq!(app.selection_text().as_deref(), Some("pane"));
}

#[test]
fn input_selection_renders_reversed_cells() {
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    let mut app = App::new(
        String::new(),
        vec![],
        theme::DARK,
        std::path::PathBuf::from("."),
    );
    app.input = "你好".into();
    app.cursor = app.input.len();
    app.input_sel = Some((0, app.input.len()));
    let mut term = Terminal::new(TestBackend::new(40, 12)).unwrap();
    term.draw(|f| draw(f, &mut app)).unwrap();
    let b = app.input_box;
    assert!(b.width > 0 && b.height > 0, "input box geometry missing");
    let buf = term.backend().buffer();
    // Both wide chars sit after the 2-cell "❯ " prefix and are reversed.
    for x in [b.x + 2, b.x + 4] {
        assert!(
            buf[(x, b.y)].modifier.contains(Modifier::REVERSED),
            "cell {x} not highlighted"
        );
    }
}

#[test]
fn bare_and_quoted_image_paths_attach() {
    let dir = std::env::temp_dir().join(format!("rift-img-bare-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("shot.png"), [0x89, b'P', b'N', b'G']).unwrap();
    std::fs::write(dir.join("with space.png"), [0x89, b'P', b'N', b'G']).unwrap();

    // A bare absolute path (a dragged screenshot pasted into the prompt)
    // attaches without the @ prefix.
    let shot = dir.join("shot.png");
    let (_, notes, images) = expand_mentions(&format!("看下 {} 里的报错", shot.display()), &dir);
    assert_eq!(images.len(), 1);
    assert!(notes.iter().any(|n| n.contains("attached image")));

    // Quoted path with a space; bare paths leave the prompt text alone.
    let input = format!(
        "what is wrong in '{}'",
        dir.join("with space.png").display()
    );
    let (expanded, _, images) = expand_mentions(&input, &dir);
    assert_eq!(images.len(), 1);
    assert_eq!(expanded, input);

    // The file:// form terminals produce on drag-and-drop.
    let (_, _, images) = expand_mentions(&format!("file://{}", shot.display()), &dir);
    assert_eq!(images.len(), 1);

    // A bare TEXT file stays text — outlines still require the @.
    std::fs::write(dir.join("a.rs"), "fn main() {}").unwrap();
    assert!(expand_mentions("look at a.rs", &dir).2.is_empty());

    // @ and bare spellings of the same file attach once.
    let p = shot.display().to_string();
    assert_eq!(expand_mentions(&format!("@{p} and {p}"), &dir).2.len(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn prose_apostrophes_do_not_swallow_mentions() {
    let dir = std::env::temp_dir().join(format!("rift-img-apos-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("shot.png"), [0x89, b'P', b'N', b'G']).unwrap();
    let (_, _, images) = expand_mentions("what's wrong in @shot.png?", &dir);
    assert_eq!(images.len(), 1, "apostrophe broke tokenization");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pasted_image_path_is_staged_not_typed() {
    let dir = std::env::temp_dir().join(format!("rift-img-paste-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("shot.png"), [0x89, b'P', b'N', b'G']).unwrap();
    std::fs::write(dir.join("a b.png"), [0x89, b'P', b'N', b'G']).unwrap();
    let shot = dir.join("shot.png");
    // Trailing newline from a copied path still matches.
    assert_eq!(
        staged_image_path(&format!("{}\n", shot.display()), &dir),
        Some(shot.clone())
    );
    // Quoted path with spaces, and the file:// URI form.
    assert_eq!(
        staged_image_path(&format!("'{}'", dir.join("a b.png").display()), &dir),
        Some(dir.join("a b.png"))
    );
    assert_eq!(
        staged_image_path(&format!("file://{}", shot.display()), &dir),
        Some(shot)
    );
    // Everything else stays plain text: prose, multi-token, non-image.
    assert!(staged_image_path("hello", &dir).is_none());
    assert!(staged_image_path("two words", &dir).is_none());
    std::fs::write(dir.join("a.rs"), "fn main() {}").unwrap();
    assert!(staged_image_path("a.rs", &dir).is_none());
    let _ = std::fs::remove_dir_all(&dir);
}
