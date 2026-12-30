//! The TUI event loop: terminal setup, input dispatch, agent event
//! routing, and shutdown/restart handling.

use super::draw::*;
use super::editor::*;
use super::goal::*;
use super::input::*;
use super::mentions::*;
use super::prompts::*;
use super::render::*;
use super::*;

/// Copy a finished selection off the UI thread (the helpers shell out) and
/// report which clipboard it landed in. Both gestures — right-click and
/// releasing a drag — go through here.
fn copy_selection(fx: &mpsc::UnboundedSender<UiEffect>, text: String) {
    let fx = fx.clone();
    tokio::spawn(async move {
        let chars = text.chars().count();
        let msg = match crate::clipboard::copy_via_tool(&text).await {
            Some(tool) => {
                format!("copied {chars} chars (via {tool}) — Esc clears the selection")
            }
            None => {
                let _ = fx.send(UiEffect::Osc52(text));
                format!("sent {chars} chars to the terminal clipboard (OSC 52)")
            }
        };
        // Status only: a Done here would reset the busy state of a turn
        // running while the user selects text.
        let _ = fx.send(UiEffect::Status(msg));
    });
}

pub async fn run_tui(agent: Agent, opts: TuiOptions) -> Result<Option<RestartSpec>> {
    let TuiOptions {
        persistent,
        model,
        store,
        resumed,
        mcp,
        config_path,
        mut ask_rx,
        skills,
        host,
        host_pinned,
        model_pinned,
        providers,
        pricing,
        theme,
    } = opts;
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<AgentEvent>();
    let (fx_tx, mut fx_rx) = mpsc::unbounded_channel::<UiEffect>();
    let (prompt_tx, mut prompt_rx) = mpsc::unbounded_channel::<UiMsg>();

    // Non-blocking update check: at most one network call per 24h, silent
    // unless a newer release actually exists.
    let fx_update = fx_tx.clone();
    tokio::spawn(async move {
        let current = env!("CARGO_PKG_VERSION");
        if let Some(latest) = crate::update::check_for_update(current).await {
            let _ = fx_update.send(UiEffect::Out(
                Kind::Info,
                format!("⬆ rift v{latest} is available (you have v{current}) — run /update or `rift update`"),
            ));
        }
    });

    let cwd = std::env::current_dir()?;
    let cwd_ui = cwd.clone();
    // Captured for /restart before the store/host move into the agent task.
    // The host copy is UPDATED by UiEffect::Host on /host switches, so a
    // restart relaunches against the current server, not the startup one.
    let restart_session = store.path().to_path_buf();
    let mut restart_host = host.clone();
    // Startup values: a /restart re-pins host/model only when they differ
    // from these (mid-session /host, /model switch) or were CLI-pinned.
    let startup_host = host.clone();
    let startup_model = model.clone();
    // UI-side effect sender: for commands the UI handles itself (/copy log).
    let fx_ui = fx_tx.clone();
    // Background-task events must reach the UI outside any turn — give the
    // registry its own clone of the event channel before the agent moves.
    agent.ctx().bg().set_notify(ev_tx.clone());
    // UI-side ToolCtx handle: /btw side questions read the current provider
    // and model from it (kept fresh by run_turn) without touching the agent.
    let ui_ctx = agent.ctx().clone();
    // Mid-turn input queue, shared between the input box and the agent.
    let input_queue = agent.input_queue();
    // The addressable model name rides into the command context for /fork.
    let model_addr = model.clone();
    let agent_task = tokio::spawn(async move {
        let mut agent = agent;
        let mut cx = CmdCx {
            store,
            cwd: cwd.clone(),
            mcp,
            config_path,
            host,
            providers,
            model_addr,
        };
        let cwd_str = cwd.display().to_string();
        // Seed the context gauge so a resumed session shows its fill level
        // before the first turn.
        let (used, limit) = agent.context_usage();
        let _ = ev_tx.send(AgentEvent::Context { used, limit });
        // A restored session re-shows its checklist up front.
        let plan = agent.ctx().plan_snapshot();
        if !plan.is_empty() {
            let _ = ev_tx.send(AgentEvent::Plan(plan));
        }
        while let Some(msg) = prompt_rx.recv().await {
            match msg {
                UiMsg::Prompt(prompt, images, cancel, mode) => {
                    if !images.is_empty() {
                        agent.attach_images(images);
                    }
                    // Re-installed every turn (cheap) so /save and /model
                    // changes are picked up: a compaction must first write
                    // the full pre-compaction history to the current file.
                    let hook_store = cx.store.clone();
                    let hook_model = agent.cfg.model.clone();
                    let hook_cwd = cwd_str.clone();
                    agent.set_pre_compact_hook(Some(std::sync::Arc::new(move |msgs, plan| {
                        let _ = hook_store.save(&hook_model, &hook_cwd, msgs, plan);
                    })));
                    if let Err(e) = agent.run_with_mode(&prompt, &ev_tx, &cancel, mode).await {
                        let _ = ev_tx.send(AgentEvent::Warning(format!("error: {e:#}")));
                        let failed = TurnStats {
                            ending: TurnEnding::Error,
                            ..Default::default()
                        };
                        let _ = ev_tx.send(AgentEvent::Done(failed));
                    }
                    let plan = agent.ctx().plan_snapshot();
                    if let Err(e) =
                        cx.store
                            .save(&agent.cfg.model, &cwd_str, &agent.messages, &plan)
                    {
                        let _ =
                            ev_tx.send(AgentEvent::Warning(format!("session save failed: {e:#}")));
                    }
                    // Compact during idle time (user is reading the reply),
                    // not mid-turn when they're waiting on the next answer.
                    agent.idle_compact(&ev_tx).await;
                }
                UiMsg::Command(line, cancel) => {
                    commands::run_command(&line, &mut agent, &mut cx, &fx_tx, &cancel).await;
                    // /model and /host swap the client between turns; keep
                    // the sub-agent handle current so an idle /bg uses it.
                    agent
                        .ctx()
                        .refresh_subagent(agent.client().clone(), agent.cfg.clone());
                }
            }
            // Refresh the context gauge after every turn AND every command —
            // /clear, /compact, /rewind, /sessions and /model all move it.
            let (used, limit) = agent.context_usage();
            let _ = ev_tx.send(AgentEvent::Context { used, limit });
        }
    });

    let mut terminal = ratatui::init();
    let _ = execute!(stdout(), EnableMouseCapture, EnableBracketedPaste);
    // ratatui's panic hook restores raw mode/alt screen only; also turn off
    // mouse capture + bracketed paste so a panic doesn't leave the shell
    // spewing mouse-escape garbage.
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = execute!(
            std::io::stdout(),
            DisableMouseCapture,
            DisableBracketedPaste
        );
        prev_hook(info);
    }));

    let mut app = App::new(model, skills, theme, cwd_ui.clone());
    app.persistent = persistent;
    app.queue = input_queue;
    app.bg_tasks = ui_ctx.bg().clone();
    app.push_logo();
    if resumed.is_empty() {
        app.push_getting_started();
    }
    app.seed_from_messages(&resumed);

    let result = (|| -> Result<()> {
        let mut needs_redraw = true;
        let mut last_tick = Instant::now();
        // Paste-burst detection state (see PASTE_BURST_GAP): when the last key
        // event arrived, and how much of the time since then we spent drawing
        // rather than waiting — a frame in the middle of a paste must not read
        // as a human-sized pause.
        let mut last_key_at = Instant::now();
        let mut draw_cost = Duration::ZERO;
        // How many keys in a row have looked like a paste.
        let mut burst_run: u32 = 0;
        // A GUI editor we're waiting on (see UiEffect::EditFile), paired
        // with the command to dispatch when it closes cleanly. While Some,
        // the modal is up and input is frozen.
        let mut editing_child: Option<(std::process::Child, String)> = None;
        loop {
            // Watch a GUI editor: when its window closes, drop the modal and
            // dispatch the edit's reload command, exactly as the
            // terminal-editor path does.
            if let Some((child, after)) = editing_child.as_mut() {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        let after = after.clone();
                        editing_child = None;
                        app.editing_file = None;
                        if status.success() {
                            let _ = prompt_tx.send(UiMsg::Command(after, CancellationToken::new()));
                        } else {
                            app.transcript.push_block(
                                Kind::Warn,
                                "! editor exited with an error; changes not reloaded".into(),
                            );
                        }
                        needs_redraw = true;
                    }
                    Err(e) => {
                        editing_child = None;
                        app.editing_file = None;
                        app.transcript.push_block(
                            Kind::Warn,
                            format!("! lost track of the editor process: {e}"),
                        );
                        needs_redraw = true;
                    }
                    Ok(None) => {} // still open
                }
            }
            while let Ok(ev) = ev_rx.try_recv() {
                app.handle_agent_event(ev);
                needs_redraw = true;
            }
            while let Ok(req) = ask_rx.try_recv() {
                app.handle_ask(req);
                needs_redraw = true;
            }
            while let Ok(fx) = fx_rx.try_recv() {
                if let UiEffect::Osc52(text) = fx {
                    // Clipboard escape goes straight to the terminal; it
                    // doesn't move the cursor so the frame stays intact.
                    use std::io::Write;
                    let mut out = stdout();
                    let _ = out.write_all(crate::clipboard::osc52(&text).as_bytes());
                    let _ = out.flush();
                } else if let UiEffect::EditFile(path, after) = fx {
                    let editor = resolve_editor();
                    if editor_is_gui(&editor) {
                        // GUI editor: it opens in its own window, so keep the
                        // TUI up (dimmed behind a modal) and watch the process
                        // instead of blanking the terminal and blocking on it.
                        match spawn_gui_editor(&editor, &path) {
                            Ok(child) => {
                                let label = editor
                                    .split_whitespace()
                                    .next()
                                    .unwrap_or(&editor)
                                    .to_string();
                                app.editing_file = Some((label, path.display().to_string()));
                                editing_child = Some((child, after));
                            }
                            Err(e) => app.transcript.push_block(
                                Kind::Warn,
                                format!("! could not launch editor '{editor}': {e}"),
                            ),
                        }
                    } else {
                        // Terminal editor (vim/nano/…): hand it the whole TTY,
                        // then take it back — it can't share the console.
                        let _ = execute!(stdout(), DisableMouseCapture, DisableBracketedPaste);
                        ratatui::restore();
                        // Direct spawn first: std handles spaced paths (and
                        // .cmd/.bat on Windows) without shell-quoting pitfalls.
                        // Fall back to a shell only when that fails, e.g.
                        // EDITOR embeds flags like "vim -p".
                        let status = std::process::Command::new(&editor)
                            .arg(&path)
                            .status()
                            .or_else(|_| {
                                #[cfg(windows)]
                                {
                                    let shell = std::env::var("COMSPEC")
                                        .unwrap_or_else(|_| "cmd.exe".into());
                                    std::process::Command::new(shell)
                                        .arg("/C")
                                        .arg(format!("{editor} \"{}\"", path.display()))
                                        .status()
                                }
                                #[cfg(not(windows))]
                                {
                                    std::process::Command::new("sh")
                                        .arg("-c")
                                        .arg(format!("{editor} '{}'", path.display()))
                                        .status()
                                }
                            });
                        terminal = ratatui::init();
                        let _ = execute!(stdout(), EnableBracketedPaste);
                        if app.mouse_capture {
                            let _ = execute!(stdout(), EnableMouseCapture);
                        }
                        app.transcript.dirty = true;
                        app.log.dirty = true;
                        app.diff.dirty = true;
                        match status {
                            Ok(s) if s.success() => {
                                let _ =
                                    prompt_tx.send(UiMsg::Command(after, CancellationToken::new()));
                            }
                            _ => app.transcript.push_block(
                                Kind::Warn,
                                "! editor exited with an error; changes not reloaded".into(),
                            ),
                        }
                    }
                } else if let UiEffect::Host(url) = fx {
                    // /host switched servers: keep the restart target current.
                    restart_host = url;
                } else {
                    app.handle_ui_effect(fx);
                }
                needs_redraw = true;
            }
            // Live diff refresh: a write/edit landed (or the view was just
            // opened) — run `git diff` off-thread and feed it back as an
            // effect. Guarded so refreshes never stack.
            if app.diff_stale && !app.diff_refreshing && app.log_view == LogView::Diff {
                app.diff_stale = false;
                app.diff_refreshing = true;
                let fx2 = fx_ui.clone();
                let dir = cwd_ui.clone();
                tokio::spawn(async move {
                    let text = match tokio::process::Command::new("git")
                        .args(["diff"])
                        .current_dir(&dir)
                        .output()
                        .await
                    {
                        Ok(o) if o.status.success() => {
                            String::from_utf8_lossy(&o.stdout).to_string()
                        }
                        Ok(o) => String::from_utf8_lossy(&o.stderr).to_string(),
                        Err(e) => format!("git diff failed: {e}"),
                    };
                    let _ = fx2.send(UiEffect::TurnDiff(text));
                });
            }
            // Defer the (expensive) full redraw while more input is already
            // queued, so a burst of events is consumed in a single frame. This
            // matters most on Windows: crossterm has no bracketed paste there,
            // so a paste arrives as a flood of individual key events. Redrawing
            // between each one lets the app fall behind the finite console input
            // buffer, which then silently drops the tail of long pastes. Drain
            // the queue first, draw once — no more truncated pastes.
            if needs_redraw && !event::poll(Duration::from_millis(0))? {
                let drawing = Instant::now();
                terminal.draw(|f| draw(f, &mut app))?;
                draw_cost += drawing.elapsed();
                needs_redraw = false;
            }
            if app.quit {
                return Ok(());
            }

            if !event::poll(Duration::from_millis(16))? {
                // No input — but while a turn runs, tick the spinner/elapsed
                // display at 4Hz so long model waits visibly aren't a hang.
                if app.busy && last_tick.elapsed() >= Duration::from_millis(250) {
                    last_tick = Instant::now();
                    needs_redraw = true;
                }
                if !app.busy
                    && app.picker.is_none()
                    && app.answering.is_none()
                    && app.editing_file.is_none()
                    && app.notes_popup.is_none()
                {
                    // Messages queued during the last turn that the agent
                    // never reached a tool-call boundary for: they go out
                    // as the next turn, ahead of notifications and loops.
                    if !app.queue.is_empty() {
                        let queued = app.queue.take_all();
                        let mut texts = vec![];
                        let mut images = std::mem::take(&mut app.pending_paste);
                        for q in queued {
                            app.transcript.push_block(Kind::User, q.raw);
                            texts.push(q.text);
                            images.extend(q.images);
                        }
                        let text = texts.join("\n\n");
                        app.transcript.push_block(
                            Kind::Info,
                            "↳ queued while the last turn ran — sent now".into(),
                        );
                        if !images.is_empty() {
                            app.log.push_block(
                                Kind::Info,
                                format!("· attaching {} image(s)", images.len()),
                            );
                        }
                        // Runs ahead of any pending /goal-check continuation, which
                        // must not be judged against this reply.
                        app.side_turn = true;
                        let cancel = app.begin_turn();
                        app.status = "sending queued message…".into();
                        app.last_prompt = Some(text.clone());
                        let _ = prompt_tx.send(app.prompt(text, images, cancel));
                        needs_redraw = true;
                        continue;
                    }
                    // Background tasks finished while the agent was busy (or
                    // idle): feed their reports back as ONE notification turn
                    // so the model can react — the Claude Code-style flow.
                    if app.pending_auto.is_none() && !app.task_notes.is_empty() {
                        let notes = std::mem::take(&mut app.task_notes).join("\n\n");
                        app.transcript.push_block(
                            Kind::Info,
                            "⚙ reporting finished background work to the model".into(),
                        );
                        // /bg-only batches get a closing line that implies
                        // no other work: with nothing else in the history, a
                        // small model told to "act on the ongoing work"
                        // invents some.
                        let close = if std::mem::take(&mut app.task_notes_model) {
                            "If this completes or affects the ongoing work, act on it now; otherwise give \
                             the user a one-line status."
                        } else {
                            "The user has already seen the report. Acknowledge it in one or two sentences and \
                             stop — this message asks for nothing else."
                        };
                        app.pending_auto =
                            Some(format!("[task notification] Background work has finished:\n\n{notes}\n\n{close}"));
                        needs_redraw = true;
                    }
                    // Fire a due /loop round (queued like any auto turn).
                    if app.pending_auto.is_none() {
                        if let Some(ls) = app.loop_state.as_mut() {
                            if Instant::now() >= ls.next_at {
                                if ls.runs >= LOOP_MAX_RUNS {
                                    app.loop_state = None;
                                    app.transcript.push_block(
                                        Kind::Warn,
                                        format!("! loop stopped after {LOOP_MAX_RUNS} runs"),
                                    );
                                } else {
                                    ls.runs += 1;
                                    let n = ls.runs;
                                    // Reschedule from fire time — a slow run
                                    // never causes a burst of catch-up rounds.
                                    ls.next_at =
                                        Instant::now() + ls.every.unwrap_or(Duration::ZERO);
                                    let body = ls.body.clone();
                                    app.transcript
                                        .push_block(Kind::Info, format!("↻ loop run {n}: {body}"));
                                    app.pending_auto = Some(body);
                                }
                                needs_redraw = true;
                            }
                        }
                    }
                    // Submit a queued goal/loop turn now that the agent is idle.
                    if let Some(text) = app.pending_auto.take() {
                        if text.starts_with('/') {
                            let cancel = app.begin_turn();
                            app.status = "running command…".into();
                            let _ = prompt_tx.send(UiMsg::Command(text, cancel));
                        } else {
                            let cancel = app.begin_turn();
                            app.status = "auto turn — sending…".into();
                            let _ = prompt_tx.send(UiMsg::Prompt(text, vec![], cancel, None));
                        }
                        needs_redraw = true;
                    }
                }
                continue;
            }
            // Only state-changing events trigger a redraw — mouse capture
            // floods us with Moved events, and redrawing on each pegs a core.
            let input_event = event::read()?;
            // While a GUI editor holds the config open, the TUI is frozen
            // behind the modal — swallow input, only recentering on resize.
            if app.editing_file.is_some() {
                if matches!(input_event, Event::Resize(..)) {
                    needs_redraw = true;
                }
                continue;
            }
            match input_event {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    needs_redraw = true;
                    // Is this key part of a paste rather than a keystroke?
                    // Windows has no bracketed paste (crossterm reads console
                    // records, not VT sequences), so a pasted block arrives as
                    // ordinary key events and its newlines are indistinguishable
                    // from Enter — which used to send the first line and strand
                    // the rest. A paste arrives far faster than anyone types, so
                    // the gap to the previous key tells them apart; time spent
                    // drawing doesn't count, or a frame mid-paste would look
                    // like a pause.
                    let gap = last_key_at.elapsed().saturating_sub(draw_cost);
                    let paste_burst =
                        is_paste_burst(gap, burst_run, event::poll(Duration::from_millis(0))?);
                    burst_run = if paste_burst { burst_run + 1 } else { 0 };
                    last_key_at = Instant::now();
                    draw_cost = Duration::ZERO;
                    let palette = app.palette();
                    let mention = if palette.is_empty() {
                        app.mention_palette()
                    } else {
                        vec![]
                    };
                    let popup_len = palette.len().max(mention.len());
                    // An open release-notes popup owns the keyboard: scroll or
                    // dismiss, nothing reaches the input line behind it.
                    if let Some(n) = app.notes_popup.as_mut() {
                        match key.code {
                            KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => {
                                app.notes_popup = None;
                                app.status = "release notes closed".into();
                            }
                            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                                app.notes_popup = None;
                                app.status = "release notes closed".into();
                            }
                            KeyCode::Up | KeyCode::Char('k') => {
                                n.scroll = n.scroll.saturating_sub(1)
                            }
                            KeyCode::Down | KeyCode::Char('j') => n.scroll += 1,
                            KeyCode::PageUp => n.scroll = n.scroll.saturating_sub(10),
                            KeyCode::PageDown => n.scroll += 10,
                            KeyCode::Home | KeyCode::Char('g') => n.scroll = 0,
                            KeyCode::End | KeyCode::Char('G') => n.scroll = usize::MAX,
                            _ => {}
                        }
                        continue;
                    }
                    // An open picker owns the keyboard.
                    if app.picker.is_some() {
                        match key.code {
                            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                                // Ctrl+C no longer exits; it just dismisses the picker.
                                if let Some(p) = app.picker.take() {
                                    if matches!(p.kind, PickerKind::Elicit { .. }) {
                                        app.transcript
                                            .push_block(Kind::Info, "(question dismissed)".into());
                                    }
                                }
                                app.status = "picker closed".into();
                            }
                            KeyCode::Up => {
                                if let Some(p) = app.picker.as_mut() {
                                    p.selected = p.selected.saturating_sub(1);
                                }
                            }
                            KeyCode::Down => {
                                if let Some(p) = app.picker.as_mut() {
                                    p.selected =
                                        (p.selected + 1).min(p.items.len().saturating_sub(1));
                                }
                            }
                            KeyCode::Enter => {
                                if let Some(p) = app.picker.take() {
                                    let value = p
                                        .items
                                        .get(p.selected)
                                        .map(|i| i.value.clone())
                                        .unwrap_or_default();
                                    match p.kind {
                                        PickerKind::Command { template } => {
                                            if app.busy {
                                                app.status =
                                                    "agent is running — Esc to cancel first".into();
                                            } else if !value.is_empty() {
                                                let line = template.replace("{}", &value);
                                                app.transcript.push_block(Kind::User, line.clone());
                                                app.history.push(line.clone());
                                                app.history_idx = None;
                                                // UI-side commands are applied right here — the
                                                // agent-task dispatcher doesn't know them and
                                                // would report "unknown command".
                                                if let Some(name) = line.strip_prefix("/theme ") {
                                                    app.apply_theme(name.trim());
                                                } else {
                                                    app.busy = true;
                                                    app.turn_started = Some(Instant::now());
                                                    app.status = "running command…".into();
                                                    let cancel = CancellationToken::new();
                                                    app.cancel = Some(cancel.clone());
                                                    let _ = prompt_tx
                                                        .send(UiMsg::Command(line, cancel));
                                                }
                                            }
                                        }
                                        PickerKind::Elicit { mut reply } => {
                                            app.transcript.push_block(Kind::User, value.clone());
                                            if let Some(tx) = reply.take() {
                                                let _ = tx.send(value);
                                            }
                                            app.status = "answer sent".into();
                                        }
                                    }
                                }
                            }
                            KeyCode::Esc => {
                                if let Some(p) = app.picker.take() {
                                    // Dropping an Elicit reply sender tells the tool
                                    // the user dismissed the question.
                                    if matches!(p.kind, PickerKind::Elicit { .. }) {
                                        app.transcript
                                            .push_block(Kind::Info, "(question dismissed)".into());
                                    }
                                    app.status = "picker closed".into();
                                }
                            }
                            _ => {}
                        }
                        continue;
                    }
                    match key.code {
                        // ── Pasted characters, not keystrokes ──────────────────
                        // Enter and Tab are commands (send, complete) when a human
                        // presses them and plain text when they arrive inside a
                        // paste. Getting this wrong sends the first line of a
                        // stack trace and strands the rest in the box.
                        KeyCode::Enter if paste_burst && app.picker.is_none() => {
                            app.input.insert(app.cursor, '\n');
                            app.cursor += 1;
                            app.palette_off = false;
                            app.palette_idx = 0;
                            app.status = "multi-line paste — Enter sends it".into();
                        }
                        KeyCode::Tab if paste_burst && app.picker.is_none() => {
                            // Indentation from the pasted text. Spaces, not a tab: the
                            // input box measures width in chars, and a tab renders
                            // wider than it counts, desyncing the cursor.
                            app.input.insert_str(app.cursor, "    ");
                            app.cursor += 4;
                            app.palette_off = false;
                            app.palette_idx = 0;
                        }
                        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                            // Ctrl+C no longer exits; that is what /quit is for. If a turn is
                            // running, interrupt it (like Esc); otherwise remind the user.
                            if app.busy {
                                if let Some(cancel) = &app.cancel {
                                    cancel.cancel();
                                }
                                app.status = "cancelling… (type /quit to exit)".into();
                            } else {
                                app.status = "Ctrl+C won't exit; type /quit to quit".into();
                            }
                        }
                        KeyCode::Char('l') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                            app.show_log = !app.show_log;
                            if !app.show_log {
                                app.focus = Focus::Transcript;
                            }
                        }
                        KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                            // Toggle the right-hand pane between activity and the
                            // live working-tree diff.
                            app.log_view = match app.log_view {
                                LogView::Activity => LogView::Diff,
                                LogView::Diff => LogView::Activity,
                            };
                            if app.log_view == LogView::Diff {
                                app.show_log = true;
                                if app.diff.is_empty() {
                                    app.diff_stale = true;
                                }
                                app.status =
                                    "diff view — refreshes as the agent edits · Ctrl+D back".into();
                            }
                        }
                        KeyCode::Char('t') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                            app.mouse_capture = !app.mouse_capture;
                            if app.mouse_capture {
                                let _ = execute!(stdout(), EnableMouseCapture);
                                app.status =
                                    "mouse capture on — drag selects text, wheel scrolls panes"
                                        .into();
                            } else {
                                let _ = execute!(stdout(), DisableMouseCapture);
                                // The terminal can't see the TUI's selection, so
                                // drop it rather than leave a frozen highlight.
                                app.clear_selection();
                                app.status =
                                "mouse capture off — the terminal's own selection is back (it spans both panes) · Ctrl+T to return".into();
                            }
                        }
                        KeyCode::Char('v') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                            // Terminals that claim Ctrl+V for themselves (Windows
                            // Terminal, iTerm) never send this key — they paste as
                            // a bracketed-paste event, handled below. This is for
                            // the ones that pass the keystroke straight through
                            // (conhost, plain xterm), where it used to fall to the
                            // generic Char arm and type a literal "v".
                            app.status = "reading clipboard…".into();
                            paste_clipboard(&fx_ui);
                        }
                        KeyCode::Char('j') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                            app.input.insert(app.cursor, '\n');
                            app.cursor += 1;
                        }
                        KeyCode::Char('a') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                            app.cursor = line_start(&app.input, app.cursor);
                        }
                        KeyCode::Char('e') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                            app.cursor = line_end(&app.input, app.cursor);
                        }
                        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                            app.input.clear();
                            app.cursor = 0;
                            app.palette_off = false;
                            app.palette_idx = 0;
                        }
                        KeyCode::Char('w') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                            let from = prev_word(&app.input, app.cursor);
                            app.input.replace_range(from..app.cursor, "");
                            app.cursor = from;
                        }
                        KeyCode::Tab
                            if app.steering.is_some()
                                && app.answering.is_none()
                                && !app.input.trim().is_empty()
                                && popup_len == 0 =>
                        {
                            app.steer();
                        }
                        KeyCode::Tab => {
                            if let Some((name, args, _)) =
                                palette.get(app.palette_idx.min(palette.len().saturating_sub(1)))
                            {
                                // Complete to the selected command; trailing space
                                // if it takes arguments (which also hides the popup).
                                app.input = if args.is_empty() {
                                    name.clone()
                                } else {
                                    format!("{name} ")
                                };
                                app.cursor = app.input.len();
                            } else if let Some(path) =
                                mention.get(app.palette_idx.min(mention.len().saturating_sub(1)))
                            {
                                let path = path.clone();
                                app.complete_mention(&path);
                            } else {
                                app.focus = match app.focus {
                                    Focus::Transcript if app.show_log => Focus::Log,
                                    _ => Focus::Transcript,
                                };
                            }
                        }
                        KeyCode::Esc => {
                            // A live selection is the most local thing Esc can
                            // dismiss — but never at the cost of interrupting a
                            // running turn, so it yields to the busy path below.
                            let cleared = app.clear_selection();
                            if cleared && popup_len == 0 && app.answering.is_none() && !app.busy {
                                app.status = "selection cleared".into();
                            } else if popup_len > 0 {
                                app.palette_off = true;
                            } else if app.answering.is_some() {
                                // Dropping the sender tells the tool the user skipped.
                                app.answering = None;
                                app.input.clear();
                                app.cursor = 0;
                                app.transcript
                                    .push_block(Kind::Info, "(question dismissed)".into());
                                app.status = "question dismissed — the agent will proceed".into();
                            } else if app.busy {
                                if let Some(cancel) = &app.cancel {
                                    cancel.cancel();
                                    app.status = "cancelling…".into();
                                }
                                // Cancelling drops the queue too — but back into
                                // the input box, so nothing typed is lost and
                                // nothing fires on its own after the cancel.
                                let queued = app.queue.take_all();
                                if !queued.is_empty() {
                                    let mut back = queued
                                        .iter()
                                        .map(|q| q.raw.as_str())
                                        .collect::<Vec<_>>()
                                        .join("\n");
                                    if !app.input.trim().is_empty() {
                                        back.push('\n');
                                        back.push_str(&app.input);
                                    }
                                    app.input = back;
                                    app.cursor = app.input.len();
                                    app.transcript.push_block(
                                        Kind::Info,
                                        format!(
                                            "↩ {} queued message(s) returned to the input",
                                            queued.len()
                                        ),
                                    );
                                }
                            } else if app.goal.is_some() || app.loop_state.is_some() {
                                // Idle between auto turns: Esc stops the automation
                                // (during a turn, the cancel above reaches the same
                                // cleanup via the Done handler).
                                app.pending_auto = None;
                                if let Some(g) = app.goal.take() {
                                    app.transcript.push_block(
                                        Kind::Info,
                                        format!(
                                            "◎ goal cancelled — /goal-check {} resumes it",
                                            g.condition
                                        ),
                                    );
                                }
                                if app.loop_state.take().is_some() {
                                    app.transcript
                                        .push_block(Kind::Info, "↻ loop stopped".into());
                                }
                                app.status = "goal/loop stopped".into();
                            } else {
                                app.focused_pane().scroll_from_bottom = 0;
                            }
                        }
                        KeyCode::Enter if key.modifiers.contains(KeyModifiers::ALT) => {
                            app.input.insert(app.cursor, '\n');
                            app.cursor += 1;
                        }
                        KeyCode::Left
                            if key.modifiers.contains(KeyModifiers::ALT)
                                || key.modifiers.contains(KeyModifiers::CONTROL) =>
                        {
                            app.cursor = prev_word(&app.input, app.cursor);
                        }
                        KeyCode::Right
                            if key.modifiers.contains(KeyModifiers::ALT)
                                || key.modifiers.contains(KeyModifiers::CONTROL) =>
                        {
                            app.cursor = next_word(&app.input, app.cursor);
                        }
                        KeyCode::Left => app.cursor = prev_char(&app.input, app.cursor),
                        KeyCode::Right => app.cursor = next_char(&app.input, app.cursor),
                        KeyCode::Delete => {
                            if app.cursor < app.input.len() {
                                let to = next_char(&app.input, app.cursor);
                                app.input.replace_range(app.cursor..to, "");
                                app.palette_off = false;
                                app.palette_idx = 0;
                            }
                        }
                        KeyCode::Enter => {
                            if app.answering.is_some() {
                                // The input is the answer to a pending ask_user question.
                                if !app.input.trim().is_empty() {
                                    let answer = std::mem::take(&mut app.input);
                                    app.cursor = 0;
                                    app.transcript.push_block(Kind::User, answer.clone());
                                    if let Some(tx) = app.answering.take() {
                                        let _ = tx.send(answer);
                                    }
                                    app.status = "answer sent".into();
                                }
                            } else if app.input.trim() == "/paste" {
                                // Clipboard image → staged attachment. Runs off
                                // the UI thread (the clipboard helper spawns a
                                // process); works while the agent is busy.
                                app.input.clear();
                                app.cursor = 0;
                                app.status = "reading clipboard…".into();
                                let fx2 = fx_ui.clone();
                                tokio::task::spawn_blocking(move || {
                                    let fx = fx2;
                                    match clipboard_image_data_url() {
                                        Ok((url, kb)) => {
                                            let _ = fx.send(UiEffect::Pasted(url, kb));
                                        }
                                        Err(e) => {
                                            let _ = fx.send(UiEffect::Out(
                                                Kind::Warn,
                                                format!("! /paste: {e:#}"),
                                            ));
                                            let _ =
                                                fx.send(UiEffect::Status("paste failed".into()));
                                        }
                                    }
                                });
                            } else if app.input.trim() == "/btw"
                                || app.input.trim().starts_with("/btw ")
                            {
                                // Side question (Claude Code's /btw): sees the
                                // conversation, has no tools, never joins the main
                                // history — and is deliberately handled BEFORE the
                                // busy gate, so it works while the agent is working.
                                let raw = std::mem::take(&mut app.input);
                                app.cursor = 0;
                                app.history.push(raw.clone());
                                app.history_idx = None;
                                let arg = raw
                                    .trim()
                                    .strip_prefix("/btw")
                                    .map(str::trim)
                                    .unwrap_or_default()
                                    .to_string();
                                if arg.is_empty() {
                                    app.transcript.push_block(
                                    Kind::Info,
                                    "usage: /btw <question> — quick side question: sees the conversation, no tools, \
                                     never enters the history, works while the agent is busy · /btw clear resets the side thread"
                                        .into(),
                                );
                                } else if matches!(arg.as_str(), "clear" | "x") {
                                    let n = app.btw_exchanges.len();
                                    app.btw_exchanges.clear();
                                    app.transcript.push_block(
                                        Kind::Info,
                                        format!("(btw) side thread cleared ({n} exchange(s))"),
                                    );
                                } else if app.btw_busy {
                                    app.transcript
                                    .push_block(Kind::Warn, "! a side question is already pending — wait for its answer".into());
                                } else {
                                    app.btw_busy = true;
                                    app.transcript
                                        .push_block(Kind::Thinking, format!("(btw) you: {arg}"));
                                    if !app.busy {
                                        app.status = "btw: asking…".into();
                                    }
                                    spawn_btw(
                                        fx_ui.clone(),
                                        ui_ctx.clone(),
                                        restart_session.clone(),
                                        app.btw_exchanges.clone(),
                                        arg,
                                    );
                                }
                            } else if is_bg_command(&app.input) {
                                // User-launched background sub-agent. Like /btw it
                                // sits before the busy gate: launching never
                                // touches the agent, so it works mid-turn too.
                                let raw = std::mem::take(&mut app.input);
                                app.cursor = 0;
                                app.history.push(raw.clone());
                                app.history_idx = None;
                                let task = raw
                                    .trim()
                                    .strip_prefix("/bg")
                                    .map(str::trim)
                                    .unwrap_or_default()
                                    .to_string();
                                if task.is_empty() {
                                    app.transcript.push_block(
                                    Kind::Info,
                                    "usage: /bg <task> — run a sub-agent in the background with the full tool set; \
                                     it sees none of this conversation (spell the task out); its report shows here \
                                     when done · works while the agent is busy · /tasks lists it"
                                        .into(),
                                );
                                } else {
                                    app.transcript
                                        .push_block(Kind::User, raw.trim().to_string());
                                    // @-mentions expand as for a prompt: the child
                                    // sees none of this conversation, so the file
                                    // outlines are all it gets. It runs text-only.
                                    let (expanded, notes, images) = expand_mentions(&task, &ui_ctx);
                                    for n in notes {
                                        app.log.push_block(Kind::Info, format!("· {n}"));
                                    }
                                    if !images.is_empty() {
                                        app.log.push_block(
                                        Kind::Warn,
                                        format!("! /bg: {} image(s) not attached — background agents take text only", images.len()),
                                    );
                                    }
                                    match rift_core::launch_background(
                                        &ui_ctx,
                                        &bg_label(&task),
                                        &expanded,
                                    ) {
                                        // TaskStarted announces it in the transcript.
                                        Ok(id) => {
                                            app.user_bg.insert(id, task.clone());
                                            app.status = "background agent launched".into();
                                        }
                                        Err(e) => {
                                            app.transcript
                                                .push_block(Kind::Warn, format!("! /bg: {e:#}"));
                                        }
                                    }
                                }
                            } else if app.busy
                                && app.steering.is_some()
                                && matches!(
                                    app.input.trim(),
                                    "/persistent off" | "/goal clear" | "/goal stop"
                                )
                            {
                                app.persistent.enabled = false;
                                app.input.clear();
                                app.cursor = 0;
                                if let Some(cancel) = &app.cancel {
                                    cancel.cancel();
                                }
                            } else if app.busy
                                && !app.input.trim().is_empty()
                                && !app.input.trim_start().starts_with('/')
                            {
                                // Typed mid-turn: queue it. The agent hands it to
                                // the model at the next tool-call boundary; if the
                                // turn ends first, it goes out as the next turn.
                                let raw = std::mem::take(&mut app.input);
                                app.cursor = 0;
                                app.history.push(raw.clone());
                                app.history_idx = None;
                                let (expanded, notes, images) = expand_mentions(&raw, &ui_ctx);
                                for n in notes {
                                    app.log.push_block(Kind::Info, format!("· {n}"));
                                }
                                // @-mentioned images travel with this message.
                                app.queue.push(rift_core::QueuedInput {
                                    text: expanded,
                                    raw: raw.trim_end().to_string(),
                                    images,
                                });
                                app.status = format!(
                                "queued ({}) — delivered at the next tool call · Esc cancels the turn and returns it",
                                app.queue.len()
                            );
                            } else if app.busy {
                                app.status = "agent is running — commands can't run mid-turn (Esc cancels; /bg and /btw work now)".into();
                            } else if !app.input.trim().is_empty() {
                                // With the palette open, Enter runs the selected
                                // command (completing any partial prefix first).
                                if let Some((name, _, _)) = palette
                                    .get(app.palette_idx.min(palette.len().saturating_sub(1)))
                                {
                                    app.input = name.clone();
                                }
                                let raw = std::mem::take(&mut app.input);
                                app.cursor = 0;
                                app.history.push(raw.clone());
                                app.history_idx = None;
                                app.transcript.push_block(Kind::User, raw.clone());
                                let cancel = app.begin_turn();
                                let raw = if let Some((enabled, task)) =
                                    persistent_command(&raw, app.persistent.enabled)
                                {
                                    app.persistent.enabled = enabled;
                                    if task.is_empty() {
                                        app.idle();
                                        app.status = if enabled {
                                            "∞ Persistent on · may use more tokens · /persistent off to disable".into()
                                        } else {
                                            "Persistent off".into()
                                        };
                                        app.transcript.push_block(Kind::Info, app.status.clone());
                                        continue;
                                    }
                                    task.to_owned()
                                } else {
                                    raw
                                };
                                let trimmed = raw.trim().to_string();
                                if app.persistent.enabled
                                    && (trimmed == "/think" || trimmed.starts_with("/think "))
                                {
                                    app.idle();
                                    app.status = "∞ Persistent manages effort · use /persistent off before /think".into();
                                    app.transcript.push_block(Kind::Info, app.status.clone());
                                } else if let Some(q) = trimmed.strip_prefix("/deep-research") {
                                    // Canned research orchestration through the
                                    // normal agent loop (the /init pattern).
                                    let q = q.trim();
                                    if q.is_empty() {
                                        app.idle();
                                        app.transcript.push_block(
                                            Kind::Warn,
                                            "! usage: /deep-research <question>".into(),
                                        );
                                    } else {
                                        app.status = "deep research underway…".into();
                                        let _ = prompt_tx.send(app.prompt(
                                            DEEP_RESEARCH_PROMPT.replace("{q}", q),
                                            vec![],
                                            cancel,
                                        ));
                                    }
                                } else if trimmed == "/release-notes" {
                                    // Pure UI: the changelog is embedded, no agent
                                    // turn — open the closable popup and undo the
                                    // busy flag set for a normal submission.
                                    app.idle();
                                    let (title, body) = crate::release_notes::latest();
                                    app.notes_popup = Some(NotesPopup {
                                        title,
                                        body,
                                        scroll: 0,
                                    });
                                    app.status = "release notes — Esc to close".into();
                                } else if trimmed == "/init" {
                                    // Syntactic sugar: a canned prompt through the normal agent loop.
                                    app.status = "generating RIFT.md…".into();
                                    let _ = prompt_tx.send(app.prompt(
                                        INIT_PROMPT.to_string(),
                                        vec![],
                                        cancel,
                                    ));
                                } else if trimmed
                                    .strip_prefix("/copy")
                                    .is_some_and(|r| r.trim() == "log")
                                {
                                    // Handled UI-side: the activity pane lives here,
                                    // not in the agent's message history.
                                    app.idle();
                                    let text = app.log.raw_text();
                                    if text.trim().is_empty() {
                                        app.transcript.push_block(
                                            Kind::Warn,
                                            "! activity log is empty".into(),
                                        );
                                    } else {
                                        let fx2 = fx_ui.clone();
                                        tokio::spawn(async move {
                                            let chars = text.chars().count();
                                            let msg = match crate::clipboard::copy_via_tool(&text).await {
                                            Some(tool) => format!("copied {chars} chars of activity log (via {tool})"),
                                            None => {
                                                let _ = fx2.send(UiEffect::Osc52(text));
                                                format!("sent {chars} chars to the terminal clipboard (OSC 52)")
                                            }
                                        };
                                            let _ =
                                                fx2.send(UiEffect::Out(Kind::Info, msg.clone()));
                                            // Status only — a Done here would reset the
                                            // busy/cancel state of a turn started meanwhile.
                                            let _ = fx2.send(UiEffect::Status(msg));
                                        });
                                    }
                                } else if let Some(rest) = trimmed.strip_prefix("/skill:") {
                                    // Skill invocation: expand the body into a prompt.
                                    let (name, task) = match rest.split_once(char::is_whitespace) {
                                        Some((n, t)) => (n, t.trim()),
                                        None => (rest, ""),
                                    };
                                    match app.skills.iter().find(|s| s.name == name) {
                                        Some(s) => {
                                            let task = if task.is_empty() {
                                                "Apply this skill to the current project now."
                                            } else {
                                                task
                                            };
                                            let prompt = format!(
                                            "Follow this skill's instructions.\n\n--- SKILL: {} ---\n{}\n--- END SKILL ---\n\nTask: {task}",
                                            s.name, s.body
                                        );
                                            app.status = format!("running skill {name}…");
                                            let _ =
                                                prompt_tx.send(app.prompt(prompt, vec![], cancel));
                                        }
                                        None => {
                                            app.idle();
                                            app.transcript.push_block(
                                            Kind::Warn,
                                            format!("! unknown skill '{name}' — /skills lists what's available"),
                                        );
                                        }
                                    }
                                } else if let Some(rest) = trimmed.strip_prefix("/skills new") {
                                    // Self-extension: the agent writes the skill
                                    // file with its own tools (the /init pattern).
                                    // --global targets ~/.config/rift/skills/
                                    // (every project); default is .rift/skills/
                                    // (this project only).
                                    let (global, desc) = parse_scope_flag(rest);
                                    if desc.is_empty() {
                                        app.idle();
                                        app.transcript.push_block(
                                        Kind::Warn,
                                        "! usage: /skills new [--global] <what the skill should do>".into(),
                                    );
                                    } else {
                                        app.status = "generating skill…".into();
                                        let (dir, scope) = skill_target(global);
                                        let prompt = SKILL_NEW_PROMPT
                                            .replace("{dir}", &dir)
                                            .replace("{scope}", scope)
                                            .replace("{desc}", &desc);
                                        let _ = prompt_tx.send(app.prompt(prompt, vec![], cancel));
                                    }
                                } else if let Some(rest) = trimmed.strip_prefix("/mcp new") {
                                    // Self-extension: the agent writes AND tests a
                                    // stdio MCP server, then registers it. --global
                                    // registers user-wide (absolute paths, loads
                                    // everywhere, no trust prompt — user config is
                                    // the user's own); default is the project
                                    // .rift.json (relative paths, trust-gated).
                                    let (global, desc) = parse_scope_flag(rest);
                                    if desc.is_empty() {
                                        app.idle();
                                        app.transcript.push_block(
                                        Kind::Warn,
                                        "! usage: /mcp new [--global] <what the server's tools should do>".into(),
                                    );
                                    } else {
                                        app.status = "generating MCP server…".into();
                                        let p = mcp_placement(global);
                                        let prompt = MCP_NEW_PROMPT
                                            .replace("{server_dir}", &p.server_dir)
                                            .replace("{config_path}", &p.config_path)
                                            .replace("{args_path}", &p.args_path)
                                            .replace("{trust_note}", p.trust_note)
                                            .replace("{desc}", &desc);
                                        let _ = prompt_tx.send(app.prompt(prompt, vec![], cancel));
                                    }
                                } else if trimmed == "/skills" {
                                    app.idle();
                                    if app.skills.is_empty() {
                                        app.transcript.push_block(
                                        Kind::Info,
                                        "no skills found — add .rift/skills/<name>/SKILL.md (project) or ~/.config/rift/skills/ (user)".into(),
                                    );
                                    } else {
                                        let mut out = String::from(
                                            "skills (run with /skill:<name> [task]):\n",
                                        );
                                        for s in &app.skills {
                                            out.push_str(&format!(
                                                "  {:<18} {}  ({})\n",
                                                s.name,
                                                s.description,
                                                s.source.display()
                                            ));
                                        }
                                        app.transcript
                                            .push_block(Kind::Info, out.trim_end().to_string());
                                    }
                                } else if trimmed == "/theme" || trimmed.starts_with("/theme ") {
                                    // UI-side: the theme is pure presentation state.
                                    app.idle();
                                    let arg =
                                        trimmed.strip_prefix("/theme").unwrap_or_default().trim();
                                    if arg.is_empty() {
                                        // Browse with the picker (like /model);
                                        // Enter re-enters as "/theme <name>".
                                        app.picker = Some(PickerState {
                                            title: format!(
                                                "select theme — current: {}",
                                                app.theme.name
                                            ),
                                            items: theme::THEMES
                                                .iter()
                                                .map(|th| PickerItem {
                                                    value: th.name.to_string(),
                                                    label: th.name.to_string(),
                                                    detail: if th.name == app.theme.name {
                                                        "current".into()
                                                    } else if th.bg.is_some() {
                                                        "truecolor".into()
                                                    } else {
                                                        "terminal-native".into()
                                                    },
                                                })
                                                .collect(),
                                            selected: 0,
                                            kind: PickerKind::Command {
                                                template: "/theme {}".into(),
                                            },
                                        });
                                        app.status =
                                        "themes — ↑↓ select, Enter switch, Esc cancel · persist with \"theme\" in config".into();
                                    } else {
                                        app.apply_theme(arg);
                                    }
                                } else if trimmed == "/goal-check"
                                    || trimmed.starts_with("/goal-check ")
                                {
                                    // Completion-condition mode: the turn starts now
                                    // and auto-continues until the model verifies
                                    // the goal (GOAL MET line) or a stop.
                                    let arg = trimmed
                                        .strip_prefix("/goal-check")
                                        .unwrap_or_default()
                                        .trim()
                                        .to_string();
                                    match arg.as_str() {
                                        "" => {
                                            app.idle();
                                            match &app.goal {
                                            Some(g) => app.transcript.push_block(
                                                Kind::Info,
                                                format!(
                                                    "◎ goal active (turn {}/{GOAL_MAX_RUNS}): {}\nEsc or /goal-check clear stops it",
                                                    g.runs, g.condition
                                                ),
                                            ),
                                            None => app.transcript.push_block(
                                                Kind::Info,
                                                "no active goal — /goal-check <condition> keeps the agent working until the model verifies it's met".into(),
                                            ),
                                        }
                                        }
                                        "clear" | "stop" | "off" => {
                                            app.idle();
                                            app.pending_auto = None;
                                            match app.goal.take() {
                                                Some(g) => app.transcript.push_block(
                                                    Kind::Info,
                                                    format!("◎ goal cleared: {}", g.condition),
                                                ),
                                                None => app.transcript.push_block(
                                                    Kind::Info,
                                                    "no active goal".into(),
                                                ),
                                            }
                                        }
                                        _ => {
                                            app.goal = Some(GoalState {
                                                condition: arg.clone(),
                                                runs: 1,
                                            });
                                            app.status = format!(
                                            "◎ goal set — auto-continues up to {GOAL_MAX_RUNS} turns · Esc or /goal-check clear stops"
                                        );
                                            let _ = prompt_tx.send(UiMsg::Prompt(
                                                goal_initial(&arg),
                                                vec![],
                                                cancel,
                                                None,
                                            ));
                                        }
                                    }
                                } else if trimmed == "/loop" || trimmed.starts_with("/loop ") {
                                    // Recurring prompt: /loop [30s|5m|2h] <prompt or /command>.
                                    // No interval = back-to-back. Fires from the
                                    // idle tick; /loop stop or Esc ends it.
                                    app.idle();
                                    let arg =
                                        trimmed.strip_prefix("/loop").unwrap_or_default().trim();
                                    if arg.is_empty() {
                                        match &app.loop_state {
                                        Some(l) => app.transcript.push_block(
                                            Kind::Info,
                                            format!(
                                                "↻ loop active ({}, run {}/{LOOP_MAX_RUNS}): {}\nEsc or /loop stop ends it",
                                                l.every.map(|d| format!("every {}", fmt_interval(d)))
                                                    .unwrap_or_else(|| "back-to-back".into()),
                                                l.runs,
                                                l.body
                                            ),
                                        ),
                                        None => app.transcript.push_block(
                                            Kind::Info,
                                            "no active loop — usage: /loop [30s|5m|2h] <prompt or /command>".into(),
                                        ),
                                    }
                                    } else if matches!(arg, "stop" | "clear" | "off") {
                                        app.pending_auto = None;
                                        match app.loop_state.take() {
                                            Some(l) => app.transcript.push_block(
                                                Kind::Info,
                                                format!("↻ loop stopped after {} run(s)", l.runs),
                                            ),
                                            None => app
                                                .transcript
                                                .push_block(Kind::Info, "no active loop".into()),
                                        }
                                    } else if parse_interval(arg).is_some() {
                                        // A bare interval with nothing to run.
                                        app.transcript.push_block(
                                            Kind::Warn,
                                            "! usage: /loop [30s|5m|2h] <prompt or /command>"
                                                .into(),
                                        );
                                    } else {
                                        let (every, body) =
                                            match arg.split_once(char::is_whitespace) {
                                                Some((first, rest))
                                                    if parse_interval(first).is_some() =>
                                                {
                                                    (parse_interval(first), rest.trim().to_string())
                                                }
                                                _ => (None, arg.to_string()),
                                            };
                                        app.loop_state = Some(LoopState {
                                            body,
                                            every,
                                            next_at: Instant::now(),
                                            runs: 0,
                                        });
                                        app.transcript.push_block(
                                        Kind::Info,
                                        format!(
                                            "↻ loop armed ({}) — first run starts now · Esc or /loop stop ends it",
                                            every
                                                .map(|d| format!("every {}", fmt_interval(d)))
                                                .unwrap_or_else(|| "back-to-back".into())
                                        ),
                                    );
                                    }
                                } else if trimmed == "/quit" {
                                    app.quit = true;
                                } else if trimmed == "/restart" {
                                    // Relaunch the binary and resume this exact
                                    // session — the post-/update path that keeps
                                    // the chat. Sessions save after every turn, so
                                    // nothing is lost. (A truly running turn never
                                    // reaches this chain — submissions are blocked
                                    // while busy — so no guard is needed; busy was
                                    // just set for THIS submission by the shared
                                    // path above.)
                                    app.idle();
                                    app.restart = true;
                                    app.quit = true;
                                } else if trimmed == "/retry" {
                                    if let Some(p) = app.last_prompt.clone() {
                                        app.status = "retrying…".into();
                                        app.transcript.push_block(
                                            Kind::Info,
                                            format!("↻ {}", p.chars().take(80).collect::<String>()),
                                        );
                                        let _ = prompt_tx.send(app.prompt(p, vec![], cancel));
                                    } else {
                                        app.idle();
                                        app.transcript.push_block(
                                            Kind::Warn,
                                            "! nothing to retry yet".into(),
                                        );
                                    }
                                } else if trimmed == "/stats" {
                                    app.idle();
                                    let f = &app.session_stats.failures;
                                    let mut out = format!(
                                    "session stats:\n  turns:         {}\n  model calls:   {}\n  tool calls:    {}\n  compactions:   {}\n  output tokens: {}\n  prompt tokens: {} (last-of-turn, summed)\n  model time:    {:.1}s\n  recoveries:    {}",
                                    app.session_stats.turns,
                                    app.session_stats.model_calls,
                                    app.session_stats.tool_calls,
                                    app.session_stats.compactions,
                                    app.session_stats.output_tokens,
                                    app.session_stats.prompt_tokens,
                                    app.session_stats.duration_ms as f64 / 1000.0,
                                    f.model_failures(),
                                );
                                    // Metered providers: estimated $ at the current
                                    // model's rates (billed input = per-call sums).
                                    if let Some(rates) =
                                        crate::pricing::lookup(&app.model, &pricing)
                                    {
                                        let s = &app.session_stats;
                                        let usd = crate::pricing::cost(
                                            s.billed_prompt_tokens,
                                            s.output_tokens,
                                            rates,
                                        );
                                        out.push_str(&format!(
                                        "\n  est. cost:     {} ({} billed in @ ${}/MTok, {} out @ ${}/MTok)",
                                        crate::pricing::format_cost(usd),
                                        s.billed_prompt_tokens,
                                        rates.0,
                                        s.output_tokens,
                                        rates.1,
                                    ));
                                    }
                                    if f.model_failures() > 0 {
                                        let detail: Vec<String> = [
                                            ("textual tool calls", f.textual_recoveries),
                                            ("tool aliases", f.alias_hits),
                                            ("doom loops", f.doom_loop_trips),
                                            ("unknown tools", f.unknown_tools),
                                            ("tool errors", f.tool_errors),
                                            ("apply nudges", f.apply_nudges),
                                            ("greedy retries", f.greedy_retries),
                                            ("truncations", f.truncations),
                                            ("template strips", f.template_strips),
                                            ("budget wrap-ups", f.wrap_ups),
                                        ]
                                        .iter()
                                        .filter(|(_, n)| *n > 0)
                                        .map(|(k, n)| format!("{k} {n}"))
                                        .collect();
                                        out.push_str(&format!(" ({})", detail.join(", ")));
                                    }
                                    app.transcript.push_block(Kind::Info, out);
                                } else if trimmed.starts_with('/') {
                                    app.status = "running command…".into();
                                    let _ = prompt_tx.send(UiMsg::Command(trimmed, cancel));
                                } else {
                                    app.status = "sending…".into();
                                    // Expand @-mentions: text files attach as
                                    // outlines (structure without full-read
                                    // tokens); images attach as base64 for
                                    // vision-capable models.
                                    let (expanded, notes, mut images) =
                                        expand_mentions(&raw, &ui_ctx);
                                    for n in notes {
                                        app.log.push_block(Kind::Info, format!("· {n}"));
                                    }
                                    // Staged /paste images ride along with this
                                    // message.
                                    if !app.pending_paste.is_empty() {
                                        app.log.push_block(
                                            Kind::Info,
                                            format!(
                                                "· attaching {} pasted image(s)",
                                                app.pending_paste.len()
                                            ),
                                        );
                                        images.append(&mut app.pending_paste);
                                    }
                                    app.last_prompt = Some(expanded.clone());
                                    let _ = prompt_tx.send(app.prompt(expanded, images, cancel));
                                }
                            }
                        }
                        KeyCode::Backspace => {
                            if app.cursor > 0 {
                                let from = prev_char(&app.input, app.cursor);
                                app.input.replace_range(from..app.cursor, "");
                                app.cursor = from;
                            }
                            app.palette_off = false;
                            app.palette_idx = 0;
                        }
                        KeyCode::Up if key.modifiers.contains(KeyModifiers::ALT) => {
                            if !app.history.is_empty() {
                                let idx = match app.history_idx {
                                    Some(0) => 0,
                                    Some(i) => i - 1,
                                    None => app.history.len() - 1,
                                };
                                app.history_idx = Some(idx);
                                app.input = app.history[idx].clone();
                                app.cursor = app.input.len();
                                app.palette_off = false;
                                app.palette_idx = 0;
                            }
                        }
                        KeyCode::Down if key.modifiers.contains(KeyModifiers::ALT) => {
                            match app.history_idx {
                                Some(i) if i + 1 < app.history.len() => {
                                    app.history_idx = Some(i + 1);
                                    app.input = app.history[i + 1].clone();
                                    app.cursor = app.input.len();
                                }
                                Some(_) => {
                                    app.history_idx = None;
                                    app.input.clear();
                                    app.cursor = 0;
                                }
                                None => {}
                            }
                        }
                        KeyCode::PageUp => {
                            let page = app.focused_pane().view_height.saturating_sub(1).max(1);
                            app.focused_pane().scroll_up(page);
                        }
                        KeyCode::PageDown => {
                            let page = app.focused_pane().view_height.saturating_sub(1).max(1);
                            app.focused_pane().scroll_down(page);
                        }
                        KeyCode::Up => {
                            if popup_len == 0 {
                                app.focused_pane().scroll_up(1);
                            } else {
                                app.palette_idx =
                                    app.palette_idx.min(popup_len - 1).saturating_sub(1);
                            }
                        }
                        KeyCode::Down => {
                            if popup_len == 0 {
                                app.focused_pane().scroll_down(1);
                            } else {
                                app.palette_idx = (app.palette_idx + 1).min(popup_len - 1);
                            }
                        }
                        KeyCode::Home => {
                            // Editing-first: jump to line start when typing,
                            // pane top when the input is empty.
                            if app.input.is_empty() {
                                let max = app.focused_pane().max_scroll();
                                app.focused_pane().scroll_from_bottom = max;
                            } else {
                                app.cursor = line_start(&app.input, app.cursor);
                            }
                        }
                        KeyCode::End => {
                            if app.input.is_empty() {
                                app.focused_pane().scroll_from_bottom = 0;
                            } else {
                                app.cursor = line_end(&app.input, app.cursor);
                            }
                        }
                        KeyCode::Char(c) => {
                            // A pasted newline can also arrive as a character;
                            // normalize CR/CRLF so the prompt never carries a
                            // stray CR into the model's context.
                            let c = if c == '\r' { '\n' } else { c };
                            app.input.insert(app.cursor, c);
                            app.cursor += c.len_utf8();
                            app.palette_off = false;
                            app.palette_idx = 0;
                        }
                        _ => {}
                    }
                }
                Event::Paste(data) => {
                    needs_redraw = true;
                    // Bracketed paste: the whole clipboard arrives as ONE event,
                    // so embedded newlines never act as Enter presses mid-paste.
                    // Terminals encode paste newlines as \r — normalize to \n.
                    let data = data.replace("\r\n", "\n").replace('\r', "\n");
                    app.input_sel = None;
                    app.input.insert_str(app.cursor, &data);
                    app.cursor += data.len();
                    app.palette_off = false;
                    app.palette_idx = 0;
                }
                Event::Mouse(mouse) => {
                    // Route the wheel to the pane under the cursor (the hidden
                    // log-slot pane has a zero area, so at most one matches).
                    // Wheel over an open palette/mention popup moves its
                    // selection instead of scrolling the pane beneath it —
                    // computed before the pane borrow.
                    let popup_len = {
                        let palette = app.palette();
                        if palette.is_empty() {
                            app.mention_palette().len()
                        } else {
                            palette.len()
                        }
                    };
                    match mouse.kind {
                        MouseEventKind::ScrollUp if popup_len > 0 => {
                            app.palette_idx = app.palette_idx.saturating_sub(1);
                            needs_redraw = true;
                        }
                        MouseEventKind::ScrollDown if popup_len > 0 => {
                            app.palette_idx = (app.palette_idx + 1).min(popup_len - 1);
                            needs_redraw = true;
                        }
                        kind @ (MouseEventKind::ScrollUp | MouseEventKind::ScrollDown) => {
                            let pane = if app.log.contains(mouse.column, mouse.row) {
                                &mut app.log
                            } else if app.diff.contains(mouse.column, mouse.row) {
                                &mut app.diff
                            } else if app.transcript.contains(mouse.column, mouse.row) {
                                &mut app.transcript
                            } else {
                                app.focused_pane()
                            };
                            if kind == MouseEventKind::ScrollUp {
                                pane.scroll_up(3);
                            } else {
                                pane.scroll_down(3);
                            }
                            needs_redraw = true;
                        }
                        // Right-click pastes, the way a terminal's own context
                        // menu does. Mouse capture takes the click away from the
                        // terminal, so with capture on (the default) the TUI has
                        // to answer it — otherwise the gesture just dies here.
                        // Right-click copies a live selection (the way a
                        // terminal's context menu does); with nothing
                        // selected it pastes instead.
                        MouseEventKind::Down(MouseButton::Right) => {
                            if let Some(text) = app.selection_text() {
                                copy_selection(&fx_ui, text);
                            } else {
                                app.status = "nothing selected — drag to select, right-click to copy; pasting".into();
                                paste_clipboard(&fx_ui);
                            }
                            needs_redraw = true;
                        }
                        // Drag to select text inside a pane, copied on release
                        // — the panes sit side by side, so the terminal's own
                        // selection would splice both columns of every row
                        // together. Selecting one pane's text needs the TUI's
                        // help; Ctrl+T still hands selection back to the
                        // terminal for anyone who prefers it.
                        MouseEventKind::Down(MouseButton::Left) => {
                            app.clear_selection();
                            let in_input = app.input_box.contains(Position {
                                x: mouse.column,
                                y: mouse.row,
                            });
                            if in_input {
                                app.input_select_from(mouse.column, mouse.row);
                                app.drag = Some(Drag::Input);
                            } else if let Some(id) = app.pane_at(mouse.column, mouse.row) {
                                // Clicking a pane focuses it, so the keyboard
                                // (PageUp, End) follows the mouse.
                                app.focus = match id {
                                    PaneId::Transcript => Focus::Transcript,
                                    PaneId::Log | PaneId::Diff => Focus::Log,
                                };
                                app.pane(id).select_from(mouse.column, mouse.row);
                                app.drag = Some(Drag::Pane(id));
                            }
                            needs_redraw = true;
                        }
                        MouseEventKind::Drag(MouseButton::Left) => {
                            match app.drag {
                                Some(Drag::Pane(id)) => {
                                    let pane = app.pane(id);
                                    // Dragging past an edge scrolls the pane, so a
                                    // selection can run past one screenful.
                                    // `.max(top)` keeps the clamp below well-formed
                                    // if the layout collapsed the pane mid-drag
                                    // (Ctrl+L, a resize) — an inverted range panics.
                                    let top = pane.area.y;
                                    let bottom = pane.area.bottom().saturating_sub(1).max(top);
                                    if mouse.row < top {
                                        pane.scroll_up(1);
                                    } else if mouse.row > bottom {
                                        pane.scroll_down(1);
                                    }
                                    pane.select_to(mouse.column, mouse.row.clamp(top, bottom));
                                    needs_redraw = true;
                                }
                                Some(Drag::Input) => {
                                    let b = app.input_box;
                                    if b.width > 0 && b.height > 0 {
                                        let col =
                                            mouse.column.clamp(b.x, b.right().saturating_sub(1));
                                        let row =
                                            mouse.row.clamp(b.y, b.bottom().saturating_sub(1));
                                        app.input_select_to(col, row);
                                        needs_redraw = true;
                                    }
                                }
                                None => {}
                            }
                        }
                        // Releasing a drag copies it — the drag was deliberate
                        // (the press cleared any old selection), so this can't
                        // fire on a stale highlight. The highlight stays so a
                        // right-click can copy again; Esc drops it.
                        MouseEventKind::Up(MouseButton::Left) => {
                            if app.drag.take().is_some() {
                                if let Some(text) = app.selection_text() {
                                    copy_selection(&fx_ui, text);
                                }
                                needs_redraw = true;
                            }
                        }
                        _ => {}
                    }
                }
                Event::Resize(_, _) => {
                    needs_redraw = true;
                    app.transcript.dirty = true;
                    app.log.dirty = true;
                    app.diff.dirty = true;
                }
                _ => {}
            }
        }
    })();

    let _ = execute!(stdout(), DisableMouseCapture, DisableBracketedPaste);
    ratatui::restore();
    agent_task.abort();
    result.map(|()| {
        app.restart.then(|| RestartSpec {
            model: (model_pinned || app.model != startup_model).then(|| app.model.clone()),
            host: (host_pinned || restart_host != startup_host).then_some(restart_host),
            session: restart_session,
        })
    })
}
