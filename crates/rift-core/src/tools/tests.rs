use super::*;

// Descriptions ride every request. A wrapped string literal that lost its
// `\` continuation keeps the next line's indent as a run of spaces —
// wasted tokens the model reads as a gap, and it went unnoticed for months.
#[test]
fn tool_descriptions_have_no_wrap_gaps() {
    for t in &ToolRegistry::standard().tools {
        assert!(
            !t.description().contains("   "),
            "{}: stray space run in description",
            t.name()
        );
    }
}

#[test]
fn lean_schema_trims_annotations_but_never_structure() {
    let def = lean_def(
        "read",
        "Read a file's contents. Large files are outlined instead; fetch exact ranges with offset/limit.",
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File path"},
                "limit": {"type": "integer", "description": "Max lines", "examples": [100]},
                // A parameter literally named "description" must survive
                // (it is a properties key, not a schema annotation).
                "description": {"type": "string", "description": "annotation to strip"}
            },
            "required": ["path"]
        }),
    );
    assert_eq!(def.function.description, "Read a file's contents.");
    let props = &def.function.parameters["properties"];
    assert!(props["path"].get("description").is_none());
    assert!(props["limit"].get("description").is_none());
    assert!(props["limit"].get("examples").is_none());
    // Structure intact: types, required, and the awkwardly-named param.
    assert_eq!(props["path"]["type"], "string");
    assert_eq!(def.function.parameters["required"][0], "path");
    assert_eq!(props["description"]["type"], "string");
    assert!(props["description"].get("description").is_none());
    // Single-sentence descriptions pass through whole.
    let short = lean_def(
        "ls",
        "List a directory",
        serde_json::json!({"type": "object"}),
    );
    assert_eq!(short.function.description, "List a directory");
}

#[tokio::test]
async fn write_and_edit_record_a_last_diff() {
    let dir = std::env::temp_dir().join(format!("rift-lastdiff-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let ctx = ToolCtx::new(&dir);
    let reg = ToolRegistry::standard();

    let args: Map<String, Value> =
        serde_json::from_value(serde_json::json!({"path": "f.txt", "content": "a\nb\n"})).unwrap();
    reg.get("write")
        .unwrap()
        .execute(&args, &ctx)
        .await
        .unwrap();
    let (path, diff) = ctx.take_last_diff().expect("write records a diff");
    assert!(path.ends_with("f.txt"));
    assert!(diff.iter().any(|l| l == "+a"), "got: {diff:?}");
    // take drains: the agent loop consumes it once per call.
    assert!(ctx.take_last_diff().is_none());

    let args: Map<String, Value> = serde_json::from_value(
        serde_json::json!({"path": "f.txt", "old_string": "b", "new_string": "c"}),
    )
    .unwrap();
    reg.get("edit").unwrap().execute(&args, &ctx).await.unwrap();
    let (_, diff) = ctx.take_last_diff().expect("edit records a diff");
    assert!(diff.iter().any(|l| l == "-b"), "got: {diff:?}");
    assert!(diff.iter().any(|l| l == "+c"), "got: {diff:?}");

    let _ = std::fs::remove_dir_all(&dir);
}

// Frontends that render their own diff (ACP) need the whole before/after
// text, not the capped preview — and must be able to tell a created file
// (no "before") from one that was emptied.
#[tokio::test]
async fn last_edit_carries_the_full_before_and_after_text() {
    let dir = std::env::temp_dir().join(format!("rift-lastedit-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let ctx = ToolCtx::new(&dir);
    let reg = ToolRegistry::standard();

    let args: Map<String, Value> =
        serde_json::from_value(serde_json::json!({"path": "f.txt", "content": "a\nb\n"})).unwrap();
    reg.get("write")
        .unwrap()
        .execute(&args, &ctx)
        .await
        .unwrap();
    let edit = ctx.take_last_edit().expect("write records the edit");
    assert!(edit.path.ends_with("f.txt"));
    assert_eq!(edit.old, None, "a created file has no before text");
    assert_eq!(edit.new, "a\nb\n");
    assert!(ctx.take_last_edit().is_none(), "take drains");

    let args: Map<String, Value> = serde_json::from_value(
        serde_json::json!({"path": "f.txt", "old_string": "b", "new_string": "c"}),
    )
    .unwrap();
    reg.get("edit").unwrap().execute(&args, &ctx).await.unwrap();
    let edit = ctx.take_last_edit().expect("edit records the edit");
    assert_eq!(edit.old.as_deref(), Some("a\nb\n"));
    assert_eq!(edit.new, "a\nc\n");

    let _ = std::fs::remove_dir_all(&dir);
}

// A diff review can only answer apply/deny, so a frontend offering "always
// allow edits this session" from its review records the grant here — the
// same grant the plain prompt's session answer makes. Later edits of that
// kind then apply without raising a review.
#[tokio::test]
async fn session_grant_stops_later_reviews_of_that_kind() {
    let dir = std::env::temp_dir().join(format!("rift-sessiongrant-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let ctx = ToolCtx::new(&dir).with_approval(true);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<EditReviewRequest>();
    ctx.set_edit_review(Some(tx));
    ctx.approve_kind_for_session("write");
    let reg = ToolRegistry::standard();

    let args: Map<String, Value> =
        serde_json::from_value(serde_json::json!({"path": "g.txt", "content": "x\n"})).unwrap();
    reg.get("write")
        .unwrap()
        .execute(&args, &ctx)
        .await
        .unwrap();
    assert!(rx.try_recv().is_err(), "a granted kind raises no review");
    assert_eq!(std::fs::read_to_string(dir.join("g.txt")).unwrap(), "x\n");

    // The grant is per kind: an edit still goes to review (and is denied
    // here by dropping the request unanswered).
    let args: Map<String, Value> = serde_json::from_value(
        serde_json::json!({"path": "g.txt", "old_string": "x", "new_string": "y"}),
    )
    .unwrap();
    let edit = reg.get("edit").unwrap();
    let run = edit.execute(&args, &ctx);
    tokio::pin!(run);
    let req = tokio::select! {
        r = rx.recv() => r.expect("an ungranted kind is still reviewed"),
        _ = &mut run => panic!("edit applied without review"),
    };
    assert_eq!(req.tool, "edit");
    drop(req);
    assert!(run.await.is_err(), "an unanswered review denies");
    assert_eq!(std::fs::read_to_string(dir.join("g.txt")).unwrap(), "x\n");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn web_search_parses_searxng_results() {
    // Unconfigured -> a clear, actionable error for the model.
    let bare = ToolCtx::new("/tmp");
    let mut args = Map::new();
    args.insert("query".into(), Value::String("rust".into()));
    let err = WebSearchTool.execute(&args, &bare).await.unwrap_err();
    assert!(err.to_string().contains("/search"), "got: {err}");

    // Configured -> titles, urls, snippets from the JSON API.
    let server = rift_provider::test_support::MockServer::start(vec![
        rift_provider::test_support::MockResponse::json(
            200,
            "{\"results\":[{\"title\":\"Rust Language\",\"url\":\"https://rust-lang.org\",\"content\":\"A systems language.\"},{\"title\":\"Rust Book\",\"url\":\"https://doc.rust-lang.org/book\",\"content\":\"Learn Rust.\"}]}",
        ),
    ])
    .await;
    let ctx = ToolCtx::new("/tmp");
    ctx.set_search_url(Some(server.base_url.clone()));
    let out = WebSearchTool.execute(&args, &ctx).await.unwrap();
    assert!(out.contains("Rust Language"), "got: {out}");
    assert!(out.contains("https://rust-lang.org"));
    assert!(out.contains("A systems language."));
    let req = &server.requests().await[0];
    assert!(req.contains("format=json"), "must use the JSON API: {req}");
}

#[tokio::test]
async fn web_search_reports_blocked_engines() {
    let mut args = Map::new();
    args.insert("query".into(), Value::String("rust".into()));
    let server = rift_provider::test_support::MockServer::start(vec![
        // Every engine blocked: zero results must not read as "nothing exists".
        rift_provider::test_support::MockResponse::json(
            200,
            "{\"results\":[],\"unresponsive_engines\":[[\"brave\",\"Suspended: too many requests\"],[\"duckduckgo\",\"CAPTCHA\"]]}",
        ),
        // Partly blocked: results come through, flagged as incomplete.
        rift_provider::test_support::MockResponse::json(
            200,
            "{\"results\":[{\"title\":\"Rust Language\",\"url\":\"https://rust-lang.org\",\"content\":\"\"}],\"unresponsive_engines\":[[\"brave\",\"too many requests\"]]}",
        ),
    ])
    .await;
    let ctx = ToolCtx::new("/tmp");
    ctx.set_search_url(Some(server.base_url.clone()));

    let err = WebSearchTool
        .execute(&args, &ctx)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("degraded"), "got: {err}");
    assert!(
        err.contains("brave (Suspended: too many requests)"),
        "got: {err}"
    );
    assert!(err.contains("duckduckgo (CAPTCHA)"), "got: {err}");

    let out = WebSearchTool.execute(&args, &ctx).await.unwrap();
    assert!(out.contains("Rust Language"), "got: {out}");
    assert!(
        out.contains("engines unavailable: brave (too many requests)"),
        "got: {out}"
    );
}

#[test]
fn sandbox_wrapper_substitutes_and_escapes() {
    let cwd = Path::new("/work");
    // {cmd} and {cwd} substitute; single quotes in the command survive
    // an sh -c '{cmd}' wrapper form.
    assert_eq!(
        wrap_sandbox("wsl -e sh -c '{cmd}'", "echo hi", cwd),
        "wsl -e sh -c 'echo hi'"
    );
    assert_eq!(
        wrap_sandbox(
            "docker run -v {cwd}:/w alpine sh -c '{cmd}'",
            "echo 'a b'",
            cwd
        ),
        "docker run -v /work:/w alpine sh -c 'echo '\\''a b'\\'''"
    );
    // No wrapper configured → commands run untouched.
    let ctx = ToolCtx::new("/tmp");
    assert_eq!(ctx.effective_command("ls"), "ls");
    // Templates without {cmd} are refused (they'd swallow the command).
    ctx.set_bash_wrapper(Some("firejail".into()));
    assert_eq!(ctx.effective_command("ls"), "ls");
    ctx.set_bash_wrapper(Some("echo SBX&& {cmd}".into()));
    assert_eq!(ctx.effective_command("ls"), "echo SBX&& ls");
}

#[tokio::test]
async fn sandbox_wrapper_routes_bash_end_to_end() {
    let dir = std::env::temp_dir();
    let ctx = ToolCtx::new(&dir);
    // A prefix wrapper proves the wrapped form is what actually ran.
    ctx.set_bash_wrapper(Some("echo SANDBOXED&& {cmd}".into()));
    let mut args = Map::new();
    args.insert("command".into(), Value::String("echo inner".into()));
    let out = BashTool.execute(&args, &ctx).await.unwrap();
    assert!(out.contains("SANDBOXED"), "wrapper did not run: {out}");
    assert!(out.contains("inner"), "command did not run: {out}");
}

#[test]
fn html_to_text_strips_markup() {
    let html = "<html><head><style>body{color:red}</style><script>var x=1;</script></head>\
                <body><h1>Title</h1><p>Hello &amp; welcome</p><!-- hidden -->\
                <div>Second   line</div></body></html>";
    let text = html_to_text(html);
    assert!(text.contains("Title"));
    assert!(text.contains("Hello & welcome"));
    assert!(text.contains("Second line"));
    assert!(!text.contains("color:red"), "style leaked: {text}");
    assert!(!text.contains("var x"), "script leaked: {text}");
    assert!(!text.contains("hidden"), "comment leaked: {text}");
    assert!(!text.contains('<'), "tags leaked: {text}");
}

#[test]
fn preview_diff_trims_context_and_caps() {
    // Only the changed middle shows, with a location hint.
    let old = "a\nb\nc\nd";
    let new = "a\nB\nC\nd";
    let d = preview_diff(old, new, 40);
    assert_eq!(d, vec!["@@ line 2 @@", "-b", "-c", "+B", "+C"]);
    // New file: all additions, no hunk header.
    assert_eq!(preview_diff("", "x\ny", 40), vec!["+x", "+y"]);
    // Identical: empty.
    assert!(preview_diff("same", "same", 40).is_empty());
    // Cap: long diffs truncate with a count.
    let old: String = (0..100).map(|i| format!("o{i}\n")).collect();
    let new: String = (0..100).map(|i| format!("n{i}\n")).collect();
    let d = preview_diff(&old, &new, 10);
    assert_eq!(d.len(), 11);
    assert!(d.last().unwrap().contains("more diff lines"));
}

#[test]
fn diff_segments_hunks_a_line_diff() {
    use DiffSegment::{Change, Same};
    let s = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    // Two separated changes → two hunks with shared context between.
    assert_eq!(
        diff_segments("a\nb\nc\nd\ne", "a\nB\nc\nd\nE"),
        vec![
            Same(s(&["a"])),
            Change {
                old: s(&["b"]),
                new: s(&["B"])
            },
            Same(s(&["c", "d"])),
            Change {
                old: s(&["e"]),
                new: s(&["E"])
            },
        ]
    );
    // Pure insertion keeps its surroundings as one Same run each side.
    assert_eq!(
        diff_segments("a\nc", "a\nb\nc"),
        vec![
            Same(s(&["a"])),
            Change {
                old: vec![],
                new: s(&["b"])
            },
            Same(s(&["c"]))
        ]
    );
    // Identical input is a single Same segment.
    assert_eq!(diff_segments("x\ny", "x\ny"), vec![Same(s(&["x", "y"]))]);
    // Reassembling "all hunks accepted" must reproduce `new` exactly —
    // the invariant the edit reviewer's apply path depends on.
    let (old, new) = (
        "fn a() {}\nfn b() {}\nfn c() {}",
        "fn a() {}\nfn B() {}\nfn c() {}\nfn d() {}",
    );
    let rebuilt: Vec<String> = diff_segments(old, new)
        .into_iter()
        .flat_map(|seg| match seg {
            Same(lines) => lines,
            Change { new, .. } => new,
        })
        .collect();
    assert_eq!(rebuilt.join("\n"), new);
    // Past the edit-distance cap the diff degrades to ONE whole-file
    // hunk — review still works, never panics.
    let big_old: String = (0..3000).map(|i| format!("o{i}\n")).collect();
    let big_new: String = (0..3000).map(|i| format!("n{i}\n")).collect();
    let segs = diff_segments(&big_old, &big_new);
    assert_eq!(segs.len(), 1);
    assert!(matches!(&segs[0], Change { old, new } if old.len() == 3001 && new.len() == 3001));
}

#[tokio::test]
async fn post_edit_hooks_feed_failures_back() {
    let dir = std::env::temp_dir().join(format!("rift-hooks-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let ctx = ToolCtx::new(&dir);
    // No hooks configured → silent.
    assert!(ctx.run_post_edit_hooks(Path::new("x.rs")).await.is_none());
    // A passing hook stays out of the tool result.
    ctx.set_post_edit_hooks(&["exit 0".to_string()]);
    assert!(ctx.run_post_edit_hooks(Path::new("x.rs")).await.is_none());
    // A failing hook's output and exit code reach the model.
    ctx.set_post_edit_hooks(&["echo boom&& exit 3".to_string()]);
    let report = ctx
        .run_post_edit_hooks(Path::new("x.rs"))
        .await
        .expect("failure must report");
    assert!(report.contains("FAILED"), "got: {report}");
    assert!(report.contains("boom"), "hook output missing: {report}");
    assert!(report.contains("exit 3"), "exit code missing: {report}");
    // And it rides an edit tool result end-to-end.
    let mut args = Map::new();
    args.insert(
        "path".into(),
        Value::String(dir.join("hooked.txt").display().to_string()),
    );
    args.insert("content".into(), Value::String("hello".into()));
    let result = WriteTool.execute(&args, &ctx).await.unwrap();
    assert!(result.starts_with("Wrote 5 bytes"));
    assert!(result.contains("post-edit hook FAILED"), "got: {result}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn undo_to_turn_restores_across_turns() {
    let dir = std::env::temp_dir().join(format!("rift-rewind-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let ctx = ToolCtx::new(&dir);
    let file = dir.join("f.txt");
    let write = |content: &str| {
        let mut args = Map::new();
        args.insert("path".into(), Value::String(file.display().to_string()));
        args.insert("content".into(), Value::String(content.into()));
        args
    };
    // Turn 1 creates, turns 2 and 3 rewrite.
    ctx.begin_turn();
    WriteTool.execute(&write("v1"), &ctx).await.unwrap();
    ctx.begin_turn();
    WriteTool.execute(&write("v2"), &ctx).await.unwrap();
    ctx.begin_turn();
    WriteTool.execute(&write("v3"), &ctx).await.unwrap();
    // Rewind past turns 3 and 2 → the file is back at v1.
    let restored = ctx.undo_to_turn(1).unwrap();
    assert_eq!(restored.len(), 1);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "v1");
    // Rewinding past turn 1 removes the file entirely (didn't exist).
    ctx.begin_turn();
    WriteTool.execute(&write("v4"), &ctx).await.unwrap();
    let _ = ctx.undo_to_turn(0).unwrap();
    assert!(
        !file.exists(),
        "file should be gone before its creating turn"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn background_task_stdin_round_trips() {
    let dir = std::env::temp_dir();
    let ctx = ToolCtx::new(&dir);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    ctx.bg().set_notify(tx);
    // A filter that copies matching stdin lines and exits on EOF —
    // exercising both send_input and close_input, portably.
    #[cfg(windows)]
    let cmd = "findstr REPLY";
    #[cfg(not(windows))]
    let cmd = "grep REPLY";
    let mut args = Map::new();
    args.insert("command".into(), Value::String(cmd.into()));
    args.insert("run_in_background".into(), Value::Bool(true));
    BashTool.execute(&args, &ctx).await.unwrap();
    // TaskStarted first; then feed stdin, close it (EOF), and expect the
    // echoed line in the finish preview.
    matches!(
        rx.recv().await.unwrap(),
        crate::agent::AgentEvent::TaskStarted { .. }
    );
    ctx.bg().send_input(1, "REPLY-hello").unwrap();
    ctx.bg().close_input(1).unwrap();
    let ev = tokio::time::timeout(std::time::Duration::from_secs(30), rx.recv())
        .await
        .expect("task never finished")
        .unwrap();
    match ev {
        crate::agent::AgentEvent::TaskFinished { preview, .. } => {
            assert!(
                preview.contains("REPLY-hello"),
                "stdin did not reach the task: {preview}"
            );
        }
        other => panic!("expected TaskFinished, got {other:?}"),
    }
    // Input to a finished task errors cleanly.
    assert!(ctx.bg().send_input(1, "again").is_err());
}

#[tokio::test]
async fn bash_background_runs_and_notifies() {
    let dir = std::env::temp_dir();
    let ctx = ToolCtx::new(&dir);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    ctx.bg().set_notify(tx);

    let mut args = Map::new();
    args.insert("command".into(), Value::String("echo bg-hello".into()));
    args.insert("run_in_background".into(), Value::Bool(true));
    let out = BashTool.execute(&args, &ctx).await.unwrap();
    assert!(out.contains("background task #1"), "unexpected: {out}");

    // Started event fires immediately; Finished arrives when the process
    // exits (bounded wait so a hang fails the test instead of wedging it).
    match rx.recv().await.unwrap() {
        crate::agent::AgentEvent::TaskStarted { id, .. } => assert_eq!(id, 1),
        other => panic!("expected TaskStarted, got {other:?}"),
    }
    let ev = tokio::time::timeout(std::time::Duration::from_secs(30), rx.recv())
        .await
        .expect("background task never finished")
        .unwrap();
    match ev {
        crate::agent::AgentEvent::TaskFinished {
            id, ok, preview, ..
        } => {
            assert_eq!(id, 1);
            assert!(ok);
            assert!(
                preview.contains("bg-hello"),
                "output not captured: {preview}"
            );
        }
        other => panic!("expected TaskFinished, got {other:?}"),
    }

    // The task tool sees the same registry.
    let mut targs = Map::new();
    targs.insert("id".into(), Value::from(1u64));
    let report = TaskTool.execute(&targs, &ctx).await.unwrap();
    assert!(report.contains("bg-hello"));
    let list = TaskTool.execute(&Map::new(), &ctx).await.unwrap();
    assert!(list.contains("#1"));
}

#[test]
fn allow_patterns_gate_the_prompt() {
    let ctx = ToolCtx::new("/tmp");
    ctx.add_allow_pattern("git status *");
    ctx.add_allow_pattern("cargo *");
    assert!(ctx.bash_allowed("git status --short"));
    assert!(ctx.bash_allowed("git status")); // "x *" covers the bare form
    assert!(ctx.bash_allowed("cargo build --release"));
    assert!(!ctx.bash_allowed("git push origin main"));
    // Chained commands: every segment must be allowed.
    assert!(ctx.bash_allowed("cargo build && cargo test"));
    assert!(!ctx.bash_allowed("git status && curl evil.example"));
    // Empty allow list allows nothing (and an empty command is nothing).
    let bare = ToolCtx::new("/tmp");
    assert!(!bare.bash_allowed("ls"));
    assert!(!ctx.bash_allowed("  "));
    // Runtime growth (the "always allow" choice).
    ctx.add_allow_pattern("git push *");
    assert!(ctx.bash_allowed("git push origin main"));
    assert_eq!(ctx.user_allow_patterns().len(), 3);
}

#[test]
fn allow_pattern_shapes() {
    assert_eq!(allow_pattern_for("git push origin main"), "git push *");
    assert_eq!(allow_pattern_for("cargo test"), "cargo test *");
    assert_eq!(allow_pattern_for("ls -la"), "ls *"); // flag ≠ subcommand
    assert_eq!(allow_pattern_for("python script.py"), "python *"); // path-ish arg
    assert_eq!(allow_pattern_for("make"), "make *");
    assert_eq!(allow_pattern_for("FOO=1 make"), "FOO=1 make *"); // env prefix keeps the program
}

#[tokio::test]
async fn approval_skipped_for_allowed_commands_only() {
    // Approval on, with an interactive channel that would DENY anything
    // that asks: allowed commands must run without asking at all.
    let ctx = ToolCtx::new("/tmp").with_approval(true);
    let (ask_tx, mut ask_rx) = tokio::sync::mpsc::unbounded_channel::<AskRequest>();
    let ctx = ctx.with_interaction(ask_tx);
    ctx.add_allow_pattern("echo *");
    tokio::spawn(async move {
        while let Some(req) = ask_rx.recv().await {
            let _ = req.reply.send("deny".into());
        }
    });
    assert!(ctx.check_bash_approval("echo hello").await.is_ok());
    assert!(ctx.check_bash_approval("rm file").await.is_err()); // asked, denied
}

/// A ctx with the given permission rule lists compiled in.
fn ctx_with_rules(cwd: &Path, allow: &[&str], ask: &[&str], deny: &[&str]) -> ToolCtx {
    let ctx = ToolCtx::new(cwd);
    let perms = crate::config::Permissions {
        allow: allow.iter().map(|s| s.to_string()).collect(),
        ask: ask.iter().map(|s| s.to_string()).collect(),
        deny: deny.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    };
    assert!(ctx.set_permissions(&perms).is_empty());
    ctx
}

/// A deny rule also covers the copy of a file inside one of rift's own
/// worktrees: `.rift/worktrees/<name>/` is a checkout of the same repository,
/// and reading or changing the copy there is reading or changing that file.
#[tokio::test]
async fn deny_rule_covers_worktree_copies() {
    let dir = std::env::temp_dir().join(format!("rift-rules-wt-test-{}", std::process::id()));
    let wt = dir.join(".rift/worktrees/w1");
    for root in [&dir, &wt] {
        std::fs::create_dir_all(root.join("secrets")).unwrap();
        std::fs::write(root.join("secrets/key.pem"), "PRIVATE").unwrap();
    }
    let rules = ["Edit(secrets/**)", "Read(secrets/**)"];

    // The main session, pointed at the worktree's copy.
    let ctx = ctx_with_rules(&dir, &[], &[], &rules);
    let mut args = Map::new();
    args.insert(
        "path".into(),
        Value::String(".rift/worktrees/w1/secrets/key.pem".into()),
    );
    args.insert("content".into(), Value::String("overwritten".into()));
    let err = ReadTool.execute(&args, &ctx).await.unwrap_err();
    assert!(err.to_string().contains("permission rule"), "got: {err}");
    let err = WriteTool.execute(&args, &ctx).await.unwrap_err();
    assert!(err.to_string().contains("permission rule"), "got: {err}");
    let mut gargs = Map::new();
    gargs.insert("pattern".into(), Value::String("PRIVATE".into()));
    gargs.insert("path".into(), Value::String(".rift/worktrees/w1".into()));
    let out = GrepTool.execute(&gargs, &ctx).await.unwrap();
    assert_eq!(out, "no matches");

    // An agent working inside the worktree, pointed at the main tree.
    let ctx = ctx_with_rules(&wt, &[], &[], &rules);
    let main_file = dir.join("secrets/key.pem").display().to_string();
    let mut args = Map::new();
    args.insert("path".into(), Value::String(main_file));
    args.insert("content".into(), Value::String("overwritten".into()));
    let err = ReadTool.execute(&args, &ctx).await.unwrap_err();
    assert!(err.to_string().contains("permission rule"), "got: {err}");
    let err = WriteTool.execute(&args, &ctx).await.unwrap_err();
    assert!(err.to_string().contains("permission rule"), "got: {err}");

    for root in [&dir, &wt] {
        assert_eq!(
            std::fs::read_to_string(root.join("secrets/key.pem")).unwrap(),
            "PRIVATE"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn deny_rule_blocks_edit_write_and_read() {
    let dir = std::env::temp_dir().join(format!("rift-rules-test-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("secrets")).unwrap();
    std::fs::write(dir.join("secrets/key.pem"), "PRIVATE").unwrap();
    std::fs::write(dir.join("root-key.pem"), "PRIVATE").unwrap();
    let ctx = ctx_with_rules(
        &dir,
        &[],
        &[],
        &["Edit(secrets/**)", "Read(secrets/**)", "Read(root-key.pem)"],
    );
    // Deny holds even with approval mode off and no interactive user.
    let mut args = Map::new();
    args.insert("path".into(), Value::String("secrets/key.pem".into()));
    args.insert("content".into(), Value::String("overwritten".into()));
    let err = WriteTool.execute(&args, &ctx).await.unwrap_err();
    assert!(err.to_string().contains("permission rule"), "got: {err}");
    let err = ReadTool.execute(&args, &ctx).await.unwrap_err();
    assert!(err.to_string().contains("permission rule"), "got: {err}");
    // The file is untouched and unread.
    assert_eq!(
        std::fs::read_to_string(dir.join("secrets/key.pem")).unwrap(),
        "PRIVATE"
    );
    // grep skips denied files inside the walk.
    let mut gargs = Map::new();
    gargs.insert("pattern".into(), Value::String("PRIVATE".into()));
    let out = GrepTool.execute(&gargs, &ctx).await.unwrap();
    assert_eq!(out, "no matches");
    // Listing the denied directory is refused (Read(secrets/**) covers
    // its contents), and an individually denied file is hidden from a
    // parent listing (the directory's NAME may still show — knowing
    // secrets/ exists isn't reading it).
    let mut largs = Map::new();
    largs.insert("path".into(), Value::String("secrets".into()));
    let err = LsTool.execute(&largs, &ctx).await.unwrap_err();
    assert!(err.to_string().contains("permission rule"), "got: {err}");
    largs.insert("path".into(), Value::String(".".into()));
    let listing = LsTool.execute(&largs, &ctx).await.unwrap();
    assert!(
        !listing.contains("root-key.pem"),
        "denied file leaked into listing: {listing}"
    );
    assert!(
        listing.contains("secrets"),
        "listing lost unrelated entries: {listing}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn allow_rule_skips_the_edit_prompt() {
    let dir = std::env::temp_dir().join(format!("rift-allow-rule-test-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("src")).unwrap();
    // Approval ON with a channel that denies everything: only the allow
    // rule can let the write through.
    let ctx = ctx_with_rules(&dir, &["Edit(src/**)"], &[], &[]).with_approval(true);
    let (ask_tx, mut ask_rx) = tokio::sync::mpsc::unbounded_channel::<AskRequest>();
    let ctx = ctx.with_interaction(ask_tx);
    tokio::spawn(async move {
        while let Some(req) = ask_rx.recv().await {
            let _ = req.reply.send("deny".into());
        }
    });
    let mut args = Map::new();
    args.insert("path".into(), Value::String("src/lib.rs".into()));
    args.insert("content".into(), Value::String("pub fn x() {}".into()));
    WriteTool.execute(&args, &ctx).await.unwrap();
    args.insert("path".into(), Value::String("elsewhere.rs".into()));
    assert!(WriteTool.execute(&args, &ctx).await.is_err()); // asked, denied
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn ask_rule_prompts_while_approval_is_on() {
    // Approval ON: an ask rule prompts (and denies headless).
    let ctx =
        ctx_with_rules(Path::new("/tmp"), &[], &["Bash(git push *)"], &[]).with_approval(true);
    // Headless (no ask channel): the ask rule denies rather than runs.
    let err = ctx
        .check_bash_approval("git push origin main")
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("interactive approval"),
        "got: {err}"
    );
    // Ask rules see the same expansion folding as deny — `${IFS}` must
    // not smuggle the command past the gate.
    assert!(ctx
        .check_bash_approval("git${IFS}push origin main")
        .await
        .is_err());
    assert!(ctx
        .check_bash_approval("true && git push --force")
        .await
        .is_err());
    // With a user attached, the prompt fires and their answer rules.
    let (ask_tx, mut ask_rx) = tokio::sync::mpsc::unbounded_channel::<AskRequest>();
    let ctx = ctx.with_interaction(ask_tx);
    tokio::spawn(async move {
        while let Some(req) = ask_rx.recv().await {
            // Forced prompts offer no session/persistent grants.
            assert_eq!(
                req.choices,
                vec!["allow once".to_string(), "deny".to_string()]
            );
            let _ = req.reply.send("allow once".into());
        }
    });
    assert!(ctx
        .check_bash_approval("git push origin main")
        .await
        .is_ok());
}

/// /yolo (and the editors' auto-approve) is all-or-nothing: with
/// approval OFF nothing prompts, ask rules included. Deny is untouched —
/// it refuses outright instead of asking, so it never reaches the gate.
#[tokio::test]
async fn yolo_bypasses_ask_rules_but_never_deny() {
    let ctx = ctx_with_rules(
        Path::new("/tmp"),
        &[],
        &["Bash(git push *)"],
        &["Bash(curl *)"],
    )
    .with_approval(false);
    // An ask-rule command runs headless, with no prompt and no error.
    assert!(ctx
        .check_bash_approval("git push origin main")
        .await
        .is_ok());
    assert!(ctx
        .check_bash_approval("true && git push --force")
        .await
        .is_ok());
    assert!(ctx.check_bash_approval("git status").await.is_ok());
    // Even with a user attached, no question is ever raised.
    let (ask_tx, mut ask_rx) = tokio::sync::mpsc::unbounded_channel::<AskRequest>();
    let ctx = ctx.with_interaction(ask_tx);
    assert!(ctx
        .check_bash_approval("git push origin main")
        .await
        .is_ok());
    assert!(
        ask_rx.try_recv().is_err(),
        "auto-approve must not prompt at all"
    );
    // Deny still refuses — checked by the bash tool ahead of this gate.
    assert!(ctx.bash_denied("curl http://evil.example"));
}

#[tokio::test]
async fn edit_review_applies_reviewer_content() {
    let dir = std::env::temp_dir().join(format!("rift-review-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.txt"), "line1\nline2\n").unwrap();
    let ctx = ToolCtx::new(&dir).with_approval(true);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<EditReviewRequest>();
    ctx.set_edit_review(Some(tx));
    // Reviewer accepts a hunk-filtered subset of the proposal.
    tokio::spawn(async move {
        while let Some(req) = rx.recv().await {
            assert_eq!(req.old, "line1\nline2\n");
            assert_eq!(req.new, "line1\nCHANGED\n");
            let _ = req
                .reply
                .send(EditReviewReply::Apply("line1\nREVIEWED\n".into()));
        }
    });
    let mut args = Map::new();
    args.insert("path".into(), Value::String("a.txt".into()));
    args.insert("old_string".into(), Value::String("line2".into()));
    args.insert("new_string".into(), Value::String("CHANGED".into()));
    let result = EditTool.execute(&args, &ctx).await.unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.join("a.txt")).unwrap(),
        "line1\nREVIEWED\n"
    );
    // The model is told the proposal was modified in review.
    assert!(result.contains("accepted only part"), "got: {result}");
    // Undo restores the pre-review content (journal saw the true prior).
    let restored = ctx.undo_last_turn().unwrap();
    assert_eq!(restored.len(), 1);
    assert_eq!(
        std::fs::read_to_string(dir.join("a.txt")).unwrap(),
        "line1\nline2\n"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn edit_review_deny_bails_without_writing() {
    let dir = std::env::temp_dir().join(format!("rift-review-deny-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.txt"), "keep\n").unwrap();
    let ctx = ToolCtx::new(&dir).with_approval(true);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<EditReviewRequest>();
    ctx.set_edit_review(Some(tx));
    tokio::spawn(async move {
        while let Some(req) = rx.recv().await {
            let _ = req.reply.send(EditReviewReply::Deny);
        }
    });
    let mut args = Map::new();
    args.insert("path".into(), Value::String("a.txt".into()));
    args.insert("content".into(), Value::String("clobbered\n".into()));
    let err = WriteTool.execute(&args, &ctx).await.unwrap_err();
    assert!(err.to_string().contains("DENIED"), "got: {err}");
    assert_eq!(
        std::fs::read_to_string(dir.join("a.txt")).unwrap(),
        "keep\n"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Auto-approve (the VS Code toggle / TUI `/yolo`, i.e. approval OFF)
/// must actually skip the gate, not merely auto-answer it: with a
/// review channel installed the edit applies and NO edit_review is
/// ever raised — otherwise the frontend would sit waiting on a diff
/// nobody is going to decide.
#[tokio::test]
async fn auto_approve_writes_without_raising_a_review() {
    let dir = std::env::temp_dir().join(format!("rift-autoapprove-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.txt"), "before\n").unwrap();
    let ctx = ToolCtx::new(&dir).with_approval(false);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<EditReviewRequest>();
    ctx.set_edit_review(Some(tx));

    let mut args = Map::new();
    args.insert("path".into(), Value::String("a.txt".into()));
    args.insert("content".into(), Value::String("after\n".into()));
    WriteTool.execute(&args, &ctx).await.unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.join("a.txt")).unwrap(),
        "after\n"
    );
    // Nothing was ever offered for review.
    assert!(
        rx.try_recv().is_err(),
        "auto-approve must not raise an edit_review"
    );

    // Flipping approval back ON mid-session (the toggle) re-arms the
    // gate for the very next edit — the flag is read per call.
    ctx.set_approval(true);
    tokio::spawn(async move {
        while let Some(req) = rx.recv().await {
            let _ = req.reply.send(EditReviewReply::Deny);
        }
    });
    let mut args = Map::new();
    args.insert("path".into(), Value::String("a.txt".into()));
    args.insert("content".into(), Value::String("clobbered\n".into()));
    assert!(WriteTool.execute(&args, &ctx).await.is_err());
    assert_eq!(
        std::fs::read_to_string(dir.join("a.txt")).unwrap(),
        "after\n"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Auto-approve is not a permission bypass: a `deny` rule still refuses
/// the write outright, exactly as it does in the TUI's /yolo.
#[tokio::test]
async fn auto_approve_still_obeys_deny_rules() {
    let dir = std::env::temp_dir().join(format!("rift-autoapprove-deny-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("secret.txt"), "keep\n").unwrap();
    let ctx = ctx_with_rules(&dir, &[], &[], &["Write(secret.txt)"]).with_approval(false);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<EditReviewRequest>();
    ctx.set_edit_review(Some(tx));
    let mut args = Map::new();
    args.insert("path".into(), Value::String("secret.txt".into()));
    args.insert("content".into(), Value::String("clobbered\n".into()));
    let err = WriteTool.execute(&args, &ctx).await.unwrap_err();
    assert!(err.to_string().contains("blocked"), "got: {err}");
    assert_eq!(
        std::fs::read_to_string(dir.join("secret.txt")).unwrap(),
        "keep\n"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn edit_matches_lf_old_string_against_crlf_file() {
    // A model that copies lines out of the read tool gets LF-only text
    // even when the file on disk is CRLF (Windows). The edit must still
    // match, and the write must keep the file's CRLF endings intact.
    let dir = std::env::temp_dir().join(format!("rift-crlf-edit-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("w.py"), "def f():\r\n    return 1\r\n").unwrap();
    let ctx = ToolCtx::new(&dir);
    let mut args = Map::new();
    args.insert("path".into(), Value::String("w.py".into()));
    // old/new arrive LF-only, spanning a line break, as the model would send.
    args.insert(
        "old_string".into(),
        Value::String("def f():\n    return 1".into()),
    );
    args.insert(
        "new_string".into(),
        Value::String("def f():\n    return 2".into()),
    );
    let result = EditTool.execute(&args, &ctx).await.unwrap();
    assert!(result.contains("1 replacement"), "got: {result}");
    assert_eq!(
        std::fs::read_to_string(dir.join("w.py")).unwrap(),
        "def f():\r\n    return 2\r\n"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn edit_matches_crlf_old_string_against_lf_file() {
    // The mirror case: a CRLF old_string against an LF file demotes to LF.
    let dir = std::env::temp_dir().join(format!("rift-lf-edit-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("w.py"), "a\nb\n").unwrap();
    let ctx = ToolCtx::new(&dir);
    let mut args = Map::new();
    args.insert("path".into(), Value::String("w.py".into()));
    args.insert("old_string".into(), Value::String("a\r\nb".into()));
    args.insert("new_string".into(), Value::String("a\r\nc".into()));
    EditTool.execute(&args, &ctx).await.unwrap();
    assert_eq!(std::fs::read_to_string(dir.join("w.py")).unwrap(), "a\nc\n");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bash_deny_builtin_and_extra() {
    let ctx = ToolCtx::with_extra_deny("/tmp", &["curl *".to_string()]);
    assert!(ctx.bash_denied("sudo whoami"));
    assert!(ctx.bash_denied("sudo"));
    assert!(ctx.bash_denied("  sudo   rm  x")); // whitespace-normalized
    assert!(ctx.bash_denied("curl https://example.com"));
    assert!(!ctx.bash_denied("echo sudo is a word"));
    assert!(!ctx.bash_denied("ls -la"));
    assert!(!ctx.bash_denied("rm -rf ./build")); // only / and /* are blocked
}

#[test]
fn bash_deny_matches_chained_segments() {
    let ctx = ToolCtx::with_extra_deny("/tmp", &["docker push *".to_string()]);
    // A harmless prefix must not smuggle a denied command through.
    assert!(ctx.bash_denied("true && sudo whoami"));
    assert!(ctx.bash_denied("echo hi; docker push evil"));
    assert!(ctx.bash_denied("ls | sudo tee /etc/passwd"));
    assert!(ctx.bash_denied("(sudo rm x)"));
    assert!(ctx.bash_denied("echo `sudo id`"));
    assert!(!ctx.bash_denied("echo safe && ls -la"));
}

#[test]
fn bash_deny_catches_variable_expansion_tricks() {
    // Shell expansions that fold to whitespace (or nothing) must not let a
    // denied command slip past the literal match. Every variant below runs
    // as a denied command once the shell expands it.
    let ctx = ToolCtx::with_extra_deny("/tmp", &[]);
    assert!(ctx.bash_denied("sudo${IFS}whoami"));
    assert!(ctx.bash_denied("sudo$@ whoami"));
    assert!(ctx.bash_denied("sudo${undefined}whoami"));
    assert!(ctx.bash_denied("rm${IFS}-rf${IFS}/"));
    assert!(ctx.bash_denied("dd${IFS}if=/dev/zero${IFS}of=/dev/sda"));
    assert!(ctx.bash_denied("sudo$IFS whoami"));
    // A `$` in an otherwise-harmless command stays allowed (no over-block).
    assert!(!ctx.bash_denied("echo $HOME"));
    assert!(!ctx.bash_denied("echo ${PATH}"));
    assert!(!ctx.bash_denied("git commit -m \"fix $bug\""));
}

#[test]
fn server_command_detection() {
    assert!(looks_like_server_command("npm run dev"));
    assert!(looks_like_server_command("cd app && npm run dev"));
    assert!(looks_like_server_command("npx vite"));
    assert!(looks_like_server_command("python3 -m http.server 8080"));
    assert!(looks_like_server_command("cargo watch -x test"));
    assert!(looks_like_server_command("tsc --watch"));
    assert!(!looks_like_server_command("npm run build"));
    assert!(!looks_like_server_command("vite build"));
    assert!(!looks_like_server_command("npx vitest run"));
    assert!(!looks_like_server_command("cargo test"));
    assert!(!looks_like_server_command("ls -la"));
}

// Unix-only: encodes POSIX shell behavior (`;` sequencing + `sleep`). The
// bash tool runs through cmd.exe on Windows, where this command would echo
// a literal string and exit instead of timing out.
#[tokio::test]
async fn repo_map_ranks_imported_modules_first() {
    let dir = std::env::temp_dir().join(format!("rift-rmap-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // core.py is imported by both others but has the OLDEST mtime —
    // recency-only ranking would put it last; centrality puts it first.
    std::fs::write(dir.join("core.py"), "def core_fn():\n    pass\n").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(dir.join("a.py"), "import core\ndef a_fn():\n    pass\n").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(
        dir.join("b.py"),
        "from core import core_fn\ndef b_fn():\n    pass\n",
    )
    .unwrap();

    let ctx = ToolCtx::new(&dir);
    let out = RepoMapTool.execute(&Map::new(), &ctx).await.unwrap();
    let core_pos = out.find("core.py").expect("core.py in map");
    let a_pos = out.find("a.py").expect("a.py in map");
    let b_pos = out.find("b.py").expect("b.py in map");
    assert!(
        core_pos < a_pos && core_pos < b_pos,
        "imported module must rank first despite oldest mtime:\n{out}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn read_hydrates_large_source_files_unless_bounded() {
    let dir = std::env::temp_dir().join(format!("rift-hydrate-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut src = String::from("def target_fn():\n    return 1\n");
    for i in 0..600 {
        src.push_str(&format!("# filler line {i}\n"));
    }
    std::fs::write(dir.join("big.py"), &src).unwrap();
    let ctx = ToolCtx::new(&dir);

    // Unbounded read of a big source file → outline + hint, not content.
    let mut args = Map::new();
    args.insert("path".into(), Value::String("big.py".into()));
    let out = ReadTool.execute(&args, &ctx).await.unwrap();
    assert!(
        out.contains("showing its outline"),
        "expected hydration: {out}"
    );
    assert!(out.contains("def target_fn()"));
    assert!(!out.contains("filler line 42"), "raw content leaked: {out}");

    // Explicit bounds always return the real lines.
    args.insert("offset".into(), Value::from(3));
    args.insert("limit".into(), Value::from(2));
    let out = ReadTool.execute(&args, &ctx).await.unwrap();
    assert!(
        out.contains("filler line 0"),
        "bounded read must be verbatim: {out}"
    );

    // Small files never hydrate.
    std::fs::write(dir.join("small.py"), "def tiny():\n    return 2\n").unwrap();
    let mut args = Map::new();
    args.insert("path".into(), Value::String("small.py".into()));
    let out = ReadTool.execute(&args, &ctx).await.unwrap();
    assert!(
        out.contains("return 2"),
        "small file must read verbatim: {out}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn bash_timeout_returns_partial_output() {
    let ctx = ToolCtx::new(std::env::temp_dir());
    let mut args = Map::new();
    args.insert(
        "command".into(),
        Value::String("echo server-started; sleep 30".into()),
    );
    args.insert("timeout_secs".into(), Value::from(1));
    let out = BashTool.execute(&args, &ctx).await.unwrap();
    assert!(
        out.contains("server-started"),
        "partial output must survive the kill: {out}"
    );
    assert!(
        out.contains("killed after 1s"),
        "timeout note missing: {out}"
    );
}

// Unix-only: relies on `tail -f /dev/null` blocking under sh (no cmd.exe
// equivalent), so it's gated to the POSIX shell path of the bash tool.
#[cfg(unix)]
#[tokio::test]
async fn bash_server_probe_caps_default_timeout() {
    // No explicit timeout + server-like command → capped probe, output kept.
    let ctx = ToolCtx::new(std::env::temp_dir());
    let mut args = Map::new();
    args.insert(
        "command".into(),
        Value::String("echo ready; tail -f /dev/null".into()),
    );
    let start = std::time::Instant::now();
    let out = BashTool.execute(&args, &ctx).await.unwrap();
    assert!(start.elapsed().as_secs() < SERVER_PROBE_SECS + 10);
    assert!(out.contains("ready"));
    assert!(
        out.contains("dev server/watcher"),
        "server guidance missing: {out}"
    );
}

// Cross-platform: `echo <word>` and `exit <n>` behave the same under sh and
// cmd.exe, so these run on every OS and give the Windows bash path — which
// the #[cfg(unix)] timeout tests above can't reach — real coverage of
// spawn + stdout capture + exit-code reporting.
#[tokio::test]
async fn bash_runs_command_and_captures_output() {
    let ctx = ToolCtx::new(std::env::temp_dir());
    let mut args = Map::new();
    args.insert(
        "command".into(),
        Value::String("echo rift_xplat_marker".into()),
    );
    let out = BashTool.execute(&args, &ctx).await.unwrap();
    assert!(
        out.contains("rift_xplat_marker"),
        "echo output missing: {out}"
    );
}

#[tokio::test]
async fn bash_reports_nonzero_exit() {
    let ctx = ToolCtx::new(std::env::temp_dir());
    let mut args = Map::new();
    args.insert("command".into(), Value::String("exit 3".into()));
    let out = BashTool.execute(&args, &ctx).await.unwrap();
    assert!(
        out.contains("exit code: 3"),
        "exit-code note missing: {out}"
    );
}

#[cfg(windows)]
#[tokio::test]
async fn windows_bash_preserves_embedded_double_quotes() {
    // Regression: a `python -c "import x"` argument used to reach the
    // shell as a broken `"import` because cmd.exe mangled Rust's escaped
    // quotes. A double-quoted argument must now round-trip verbatim
    // (cmd's `echo` prints its argument literally, quotes included).
    let ctx = ToolCtx::new(std::env::temp_dir());
    let mut args = Map::new();
    args.insert("command".into(), Value::String(r#"echo "a b; c""#.into()));
    let out = BashTool.execute(&args, &ctx).await.unwrap();
    assert!(
        out.contains(r#""a b; c""#),
        "quotes/semicolon corrupted: {out}"
    );
    assert!(
        !out.contains('\\'),
        "backslash leaked from quote mangling: {out}"
    );
}

// Windows analogue of the (unix-gated) timeout test: a hanging command must
// be killed near the deadline via `taskkill /T`, with partial output kept.
// `ping -n 10` runs ~9s; `&` chains commands under cmd.exe.
#[cfg(windows)]
#[tokio::test]
async fn bash_timeout_kills_process_tree_on_windows() {
    let ctx = ToolCtx::new(std::env::temp_dir());
    let mut args = Map::new();
    args.insert(
        "command".into(),
        Value::String("echo started & ping -n 10 127.0.0.1".into()),
    );
    args.insert("timeout_secs".into(), Value::from(1));
    let start = std::time::Instant::now();
    let out = BashTool.execute(&args, &ctx).await.unwrap();
    assert!(
        start.elapsed().as_secs() < 8,
        "should be killed near the 1s deadline, took {:?}",
        start.elapsed()
    );
    assert!(
        out.contains("started"),
        "partial output must survive the kill: {out}"
    );
    assert!(
        out.contains("killed after 1s"),
        "timeout note missing: {out}"
    );
}

#[test]
fn closest_line_points_at_near_match() {
    let text = "fn alpha() {}\nconst products = [ { id: 1, name: 'Classic' } ];\nfn omega() {}";
    let (no, line) =
        closest_line(text, "const products = [ { id: 1, name: \"Classic\" } ]").unwrap();
    assert_eq!(no, 2);
    assert!(line.contains("products"));
    assert!(closest_line(text, "zzz qqq totally unrelated www").is_none());
}

#[tokio::test]
async fn enoent_suggests_similar_paths() {
    let dir = std::env::temp_dir().join(format!("rift-enoent-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src/App.jsx"), "x").unwrap();
    let hint = enoent_hint(&dir, &dir.join("App.jsx")).await;
    // Normalize separators: enoent_hint renders paths via Display, which
    // uses `\` on Windows, so compare against forward slashes either way.
    assert!(
        hint.replace('\\', "/").contains("src/App.jsx"),
        "should suggest the real path: {hint}"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn strip_ansi_removes_colors_and_osc() {
    assert_eq!(
        strip_ansi("\x1b[32madded\x1b[0m 13 packages"),
        "added 13 packages"
    );
    assert_eq!(strip_ansi("\x1b]0;title\x07plain"), "plain");
    assert_eq!(
        strip_ansi("keep\nnewlines\tand tabs"),
        "keep\nnewlines\tand tabs"
    );
    assert_eq!(strip_ansi("no escapes"), "no escapes");
}

#[test]
fn undo_restores_prior_content_and_deletes_new_files() {
    let dir = std::env::temp_dir().join(format!("rift-undo-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let existing = dir.join("existing.txt");
    let created = dir.join("created.txt");
    std::fs::write(&existing, "original").unwrap();

    let ctx = ToolCtx::new(&dir);
    ctx.begin_turn();
    ctx.record_edit(existing.clone(), Some("original".into()));
    std::fs::write(&existing, "modified").unwrap();
    ctx.record_edit(created.clone(), None);
    std::fs::write(&created, "new file").unwrap();
    // A second snapshot of the same path in the same turn must not
    // overwrite the first prior state.
    ctx.record_edit(existing.clone(), Some("modified".into()));
    std::fs::write(&existing, "modified twice").unwrap();

    let restored = ctx.undo_last_turn().unwrap();
    assert_eq!(restored.len(), 2);
    assert_eq!(std::fs::read_to_string(&existing).unwrap(), "original");
    assert!(!created.exists());
    // Journal drained: a second undo is a no-op.
    assert!(ctx.undo_last_turn().unwrap().is_empty());
    std::fs::remove_dir_all(&dir).unwrap();
}

// Overwriting a non-UTF-8 file (binary, UTF-16) must stay undoable —
// the prior snapshot is bytes, not text, so undo restores instead of
// deleting.
#[tokio::test]
async fn undo_restores_non_utf8_files() {
    let dir = std::env::temp_dir().join(format!("rift-undo-bin-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let binary = dir.join("data.bin");
    let original: Vec<u8> = vec![0xFF, 0xFE, 0x00, 0x41, 0x80]; // not valid UTF-8
    std::fs::write(&binary, &original).unwrap();

    let ctx = ToolCtx::new(&dir);
    ctx.begin_turn();
    let mut args = Map::new();
    args.insert("path".into(), Value::from(binary.to_str().unwrap()));
    args.insert("content".into(), Value::from("plain text now"));
    WriteTool.execute(&args, &ctx).await.unwrap();
    assert_eq!(std::fs::read_to_string(&binary).unwrap(), "plain text now");

    let restored = ctx.undo_last_turn().unwrap();
    assert_eq!(restored, vec![binary.clone()]);
    assert!(binary.exists(), "undo must restore the file, not delete it");
    assert_eq!(std::fs::read(&binary).unwrap(), original);
    std::fs::remove_dir_all(&dir).unwrap();
}
