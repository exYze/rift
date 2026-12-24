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

// ── "rift needs you" notifications ──────────────────────────────────────
// The handlers only *request* a notification; `poll` is what the event loop
// calls once per pass to decide whether bytes go to the terminal. These
// drive the real handlers and read the decision off `poll`.

/// A finished turn with `iterations` model steps.
fn turn_done(iterations: usize) -> AgentEvent {
    AgentEvent::Done(TurnStats {
        iterations,
        ..Default::default()
    })
}

/// An App in the given mode whose terminal has just reported losing focus.
fn app_away(mode: crate::notify::NotifyMode) -> App {
    let mut app = App::new("m".into(), vec![], theme::DARK, std::env::temp_dir());
    app.notify = Notifier::new(NotifyHandle::new(mode), std::path::Path::new("/src/demo"));
    app.notify.focus_changed(false);
    app
}

#[test]
fn turn_end_notifies_once_while_unfocused_and_not_at_all_when_focused() {
    use crate::notify::NotifyMode;
    let mut app = app_away(NotifyMode::Auto);

    // Focus lost → turn done → exactly one notification.
    app.begin_turn();
    app.handle_agent_event(turn_done(3));
    assert_eq!(app.notify.poll(Instant::now()), Some(Reason::TurnDone));
    assert_eq!(app.notify.poll(Instant::now()), None);

    // Focus regained → the next turn ends silently.
    app.notify.focus_changed(true);
    app.begin_turn();
    app.handle_agent_event(turn_done(3));
    assert_eq!(app.notify.poll(Instant::now()), None);

    // A terminal that never reports focus: silent under "auto".
    let mut app = App::new("m".into(), vec![], theme::DARK, std::env::temp_dir());
    app.begin_turn();
    app.handle_agent_event(turn_done(3));
    assert_eq!(app.notify.poll(Instant::now()), None);

    // "off" stays silent even with the user known to be away.
    let mut app = app_away(NotifyMode::Off);
    app.begin_turn();
    app.handle_agent_event(turn_done(3));
    assert_eq!(app.notify.poll(Instant::now()), None);
}

#[test]
fn turn_end_notification_says_how_the_turn_ended() {
    let mut app = app_away(crate::notify::NotifyMode::Auto);

    // The error path: the agent task reports a failed turn as a warning
    // plus a Done with default (zero-step) stats.
    app.begin_turn();
    app.handle_agent_event(AgentEvent::Warning("error: connection refused".into()));
    app.handle_agent_event(turn_done(0));
    assert_eq!(app.notify.poll(Instant::now()), Some(Reason::TurnFailed));

    // Cancelled (Esc): the cancel token is set when Done arrives.
    let cancel = app.begin_turn();
    cancel.cancel();
    app.handle_agent_event(turn_done(2));
    assert_eq!(app.notify.poll(Instant::now()), Some(Reason::TurnStopped));
}

#[test]
fn a_typing_user_is_never_notified_under_auto() {
    // The terminal said "unfocused" and never said "focused" again — but a
    // key press arrived, so someone is here.
    let mut app = app_away(crate::notify::NotifyMode::Auto);
    app.notify.user_input(Instant::now());
    app.begin_turn();
    app.handle_agent_event(turn_done(1));
    assert_eq!(app.notify.poll(Instant::now()), None);
}

#[test]
fn always_mode_notifies_without_focus_reports_but_not_right_after_a_key() {
    let mut app = App::new("m".into(), vec![], theme::DARK, std::env::temp_dir());
    app.notify = Notifier::new(
        NotifyHandle::new(crate::notify::NotifyMode::Always),
        std::path::Path::new("."),
    );
    // Enter, and the answer is back at once: the user is still looking.
    let pressed = Instant::now();
    app.notify.user_input(pressed);
    app.begin_turn();
    app.handle_agent_event(turn_done(1));
    assert_eq!(app.notify.poll(pressed + Duration::from_secs(1)), None);
    // A long turn: notify, focus reports or not.
    app.begin_turn();
    app.handle_agent_event(turn_done(1));
    assert_eq!(
        app.notify.poll(pressed + Duration::from_secs(300)),
        Some(Reason::TurnDone)
    );
}

#[test]
fn prompts_that_wait_on_the_user_notify_as_approval_or_question() {
    let mut app = app_away(crate::notify::NotifyMode::Auto);
    let ask = |question: &str, choices: &[&str]| {
        let (reply, _rx) = oneshot::channel();
        AskRequest {
            question: question.into(),
            detail: vec![],
            choices: choices.iter().map(|c| c.to_string()).collect(),
            reply,
        }
    };

    // The shapes the tool layer builds for bash and write/edit approvals.
    app.handle_ask(ask(
        "Allow bash: cargo test",
        &[
            "allow once",
            "always allow 'cargo *'",
            "allow all bash this session",
            "deny",
        ],
    ));
    assert_eq!(app.notify.poll(Instant::now()), Some(Reason::Approval));
    app.picker = None;
    app.handle_ask(ask("Allow edit: src/main.rs", &["allow", "deny"]));
    assert_eq!(app.notify.poll(Instant::now()), Some(Reason::Approval));
    app.picker = None;

    // ask_user: with choices, and free-text.
    app.handle_ask(ask("Which database?", &["postgres", "sqlite"]));
    assert_eq!(app.notify.poll(Instant::now()), Some(Reason::Question));
    app.picker = None;
    app.handle_ask(ask("What should the endpoint be called?", &[]));
    assert_eq!(app.notify.poll(Instant::now()), Some(Reason::Question));
    assert!(app.answering.is_some());

    // One per prompt — and none while the user is looking.
    assert_eq!(app.notify.poll(Instant::now()), None);
    app.notify.focus_changed(true);
    app.handle_ask(ask("Allow bash: ls", &["allow once", "deny"]));
    assert_eq!(app.notify.poll(Instant::now()), None);
}

#[test]
fn the_notification_text_never_carries_the_prompt() {
    // The question comes from the model and the diff from the repository;
    // neither may reach the raw terminal write.
    let mut app = app_away(crate::notify::NotifyMode::Auto);
    let (reply, _rx) = oneshot::channel();
    app.handle_ask(AskRequest {
        question: "Allow bash: printf '\x1b]52;c;ZXZpbA==\x07' # SECRET-MARKER".into(),
        detail: vec!["+ SECRET-MARKER".into()],
        choices: vec!["allow once".into(), "deny".into()],
        reply,
    });
    let reason = app.notify.poll(Instant::now()).expect("a notification");
    let bytes = app.notify.render(reason);
    assert!(
        bytes.contains("rift: waiting for approval (demo)"),
        "{bytes:?}"
    );
    assert!(
        !bytes.contains("SECRET-MARKER") && !bytes.contains("52;c"),
        "{bytes:?}"
    );
}

#[test]
fn turns_that_continue_on_their_own_do_not_notify_until_the_last_one() {
    let mut app = app_away(crate::notify::NotifyMode::Auto);

    // /goal: an unmet goal queues its own continuation — rift isn't waiting
    // on anyone yet.
    app.goal = Some(GoalState {
        condition: "tests pass".into(),
        runs: 1,
    });
    app.begin_turn();
    app.handle_agent_event(AgentEvent::Iteration(1));
    app.handle_agent_event(AgentEvent::Content("still two failures".into()));
    app.handle_agent_event(turn_done(1));
    assert!(app.pending_auto.is_some(), "the goal should continue");
    assert_eq!(app.notify.poll(Instant::now()), None);
    // The turn that meets the goal ends the run: now it notifies.
    app.pending_auto = None;
    app.begin_turn();
    app.handle_agent_event(AgentEvent::Iteration(1));
    app.handle_agent_event(AgentEvent::Content("GOAL MET — all green".into()));
    app.handle_agent_event(turn_done(1));
    assert!(app.goal.is_none() && app.pending_auto.is_none());
    assert_eq!(app.notify.poll(Instant::now()), Some(Reason::TurnDone));

    // A message queued mid-turn goes out as the next turn by itself.
    app.queue.push(rift_core::QueuedInput {
        text: "also update the docs".into(),
        raw: "also update the docs".into(),
        images: vec![],
    });
    app.begin_turn();
    app.handle_agent_event(turn_done(1));
    assert_eq!(app.notify.poll(Instant::now()), None);
    app.queue.take_all();

    // A finished background task is reported to the model in a turn of its
    // own; that turn's end is the notification, not this one's.
    app.begin_turn();
    app.handle_agent_event(AgentEvent::TaskFinished {
        id: 7,
        label: "cargo build".into(),
        ok: true,
        preview: "Finished".into(),
    });
    app.handle_agent_event(turn_done(1));
    assert_eq!(app.notify.poll(Instant::now()), None);
    // …the event loop turns the note into the notification turn; it ends.
    app.task_notes.clear();
    app.begin_turn();
    app.handle_agent_event(turn_done(1));
    assert_eq!(app.notify.poll(Instant::now()), Some(Reason::TurnDone));

    // /loop back-to-back: the next round is already due.
    app.loop_state = Some(LoopState {
        body: "check the build".into(),
        every: None,
        next_at: Instant::now(),
        runs: 1,
    });
    app.begin_turn();
    app.handle_agent_event(turn_done(1));
    assert_eq!(app.notify.poll(Instant::now()), None);
    // /loop on an interval: between rounds rift is idle and the reply is
    // ready to read.
    app.loop_state = Some(LoopState {
        body: "check the build".into(),
        every: Some(Duration::from_secs(3600)),
        next_at: Instant::now() + Duration::from_secs(3600),
        runs: 1,
    });
    app.begin_turn();
    app.handle_agent_event(turn_done(1));
    assert_eq!(app.notify.poll(Instant::now()), Some(Reason::TurnDone));
}

#[test]
fn only_commands_that_ran_a_while_notify() {
    let mut app = app_away(crate::notify::NotifyMode::Auto);

    // An instant command (/help, a picker opening).
    app.begin_turn();
    app.handle_ui_effect(UiEffect::Done("ready".into()));
    assert_eq!(app.notify.poll(Instant::now()), None);
    assert!(!app.busy);

    // rift's own follow-up with no turn clock: the reload after /config edit.
    app.handle_ui_effect(UiEffect::Done("config reloaded".into()));
    assert_eq!(app.notify.poll(Instant::now()), None);

    // A command that took minutes (/swarm, /compact).
    app.begin_turn();
    app.turn_started = Instant::now().checked_sub(Duration::from_secs(120));
    assert!(
        app.turn_started.is_some(),
        "host clock too young for the test"
    );
    app.handle_ui_effect(UiEffect::Done("race finished".into()));
    assert_eq!(app.notify.poll(Instant::now()), Some(Reason::CommandDone));
}
