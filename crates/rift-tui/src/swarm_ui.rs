//! WarpDrive swarm TUI: live candidate tabs, per-candidate activity log,
//! colored diff pane, one-key merge of the winner.
//!
//! Keys: ←/→ (or 1-9) select candidate · Tab focus log/diff · m merge
//! selected · Esc cancel race · q/Ctrl+C quit. Worktrees are left in place
//! on exit so nothing is ever lost silently.

use std::io::stdout;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use ratatui::crossterm::event::{
    self, DisableFocusChange, DisableMouseCapture, EnableFocusChange, EnableMouseCapture, Event,
    KeyCode, KeyEventKind, KeyModifiers, MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};
use ratatui::Frame;
use rift_core::{
    run_swarm, AgentConfig, AgentEvent, Candidate, CandidateOutcome, JudgeVerdict, ProviderFactory,
    Swarm, TurnStats,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::app::{diff_kind, Kind, Pane};
use crate::notify::{Notifier, NotifyHandle, NotifyMode, Reason};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Running,
    Done,
    Failed,
}

struct CandView {
    name: String,
    model: String,
    status: Status,
    log: Pane,
    diff: Pane,
    has_patch: bool,
    merged: bool,
    stats: Option<TurnStats>,
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Focus {
    Log,
    Diff,
}

struct SwarmApp {
    cands: Vec<CandView>,
    selected: usize,
    focus: Focus,
    race_done: bool,
    message: String,
    quit: bool,
}

impl SwarmApp {
    fn handle_event(&mut self, idx: usize, ev: AgentEvent) {
        let Some(c) = self.cands.get_mut(idx) else {
            return;
        };
        match ev {
            AgentEvent::Iteration(i) => c.log.push_line(Kind::Info, format!("· step {i}")),
            AgentEvent::Thinking(t) => c.log.append_stream(Kind::Thinking, &t),
            AgentEvent::Content(t) => c.log.append_stream(Kind::Assistant, &t),
            AgentEvent::ToolStart { name, args } => {
                let args: String = args.chars().take(120).collect();
                c.log.push_line(Kind::Tool, format!("→ {name} {args}"));
            }
            AgentEvent::EditDiff { path, diff } => {
                c.log
                    .push_line(Kind::Tool, format!("✎ {path} ({} diff lines)", diff.len()));
            }
            AgentEvent::ToolResult { name, ok, preview } => {
                let preview: String = preview.chars().take(120).collect();
                c.log.push_line(
                    if ok { Kind::Tool } else { Kind::ToolErr },
                    format!("{} {name}: {preview}", if ok { '✓' } else { '✗' }),
                );
            }
            AgentEvent::Info(i) => c.log.push_line(Kind::Info, format!("· {i}")),
            AgentEvent::SubAgentStarted { tag, model, label } => {
                c.log
                    .push_line(Kind::Info, format!("· ⧉ {tag} started ({model}): {label}"));
            }
            AgentEvent::SubAgentActivity { tag, text, .. } => {
                c.log.push_line(Kind::Info, format!("· [{tag}] {text}"));
            }
            AgentEvent::SubAgentFinished { tag, steps } => {
                c.log
                    .push_line(Kind::Info, format!("· [{tag}] finished — {steps} step(s)"));
            }
            AgentEvent::Plan(items) => {
                let done = items.iter().filter(|p| p.done).count();
                c.log.push_line(
                    Kind::Info,
                    format!("· plan updated ({done}/{} done)", items.len()),
                );
            }
            AgentEvent::Warning(w) => c.log.push_line(Kind::Warn, format!("! {w}")),
            AgentEvent::TaskStarted { id, label } => {
                c.log
                    .push_line(Kind::Info, format!("· bg #{id} started: {label}"));
            }
            AgentEvent::TaskFinished { id, label, ok, .. } => {
                c.log.push_line(
                    Kind::Info,
                    format!(
                        "· bg #{id} {}: {label}",
                        if ok { "finished" } else { "failed" }
                    ),
                );
            }
            AgentEvent::Done(stats) => {
                c.status = Status::Done;
                c.stats = Some(stats);
                c.log
                    .push_line(Kind::Info, "· finished — capturing diff…".into());
            }
            // Candidates run one turn from empty history; a fill gauge says
            // nothing useful in the race view, and nobody queues input.
            AgentEvent::Context { .. } | AgentEvent::QueuedDelivered { .. } => {}
        }
    }

    fn load_outcomes(&mut self, outcomes: &[CandidateOutcome]) {
        for (i, o) in outcomes.iter().enumerate() {
            let Some(c) = self.cands.get_mut(i) else {
                continue;
            };
            c.status = if o.error.is_some() {
                Status::Failed
            } else {
                Status::Done
            };
            c.has_patch = o.patch_path.is_some();
            if let Some(err) = &o.error {
                c.log.push_block(Kind::Warn, format!("! {err}"));
            }
            if !o.summary.is_empty() {
                c.log.push_block(Kind::Assistant, o.summary.clone());
            }
            if o.patch_path.is_some() {
                // Show the stat header, then the patch body with diff colors.
                for line in o.diff_stat.lines() {
                    c.diff.push_line(Kind::DiffMeta, line.to_string());
                }
                c.diff.push_line(Kind::Info, String::new());
                if let Some(p) = &o.patch_path {
                    if let Ok(patch) = std::fs::read_to_string(p) {
                        for line in patch.lines() {
                            let kind = diff_kind(line);
                            c.diff.push_line(kind, line.to_string());
                        }
                    }
                }
                // Diffs read top-down: start scrolled to the top.
                c.diff.scroll_from_bottom = usize::MAX;
            } else {
                c.diff.push_line(Kind::Info, o.diff_stat.clone());
            }
        }
        self.race_done = true;
        self.message = "race finished — m merges the selected candidate".into();
    }

    /// Surface the judge's verdict: full scoring text into the picked
    /// winner's log (or the selected one if no winner), tab auto-selected.
    fn load_verdict(&mut self, v: &JudgeVerdict) {
        let target = v
            .winner
            .as_ref()
            .and_then(|w| self.cands.iter().position(|c| &c.name == w))
            .unwrap_or(self.selected);
        if v.winner.is_some() {
            self.selected = target;
        }
        if let Some(c) = self.cands.get_mut(target) {
            c.log
                .push_block(Kind::Info, format!("── judge verdict ──\n{}", v.text));
        }
        self.message = match &v.winner {
            Some(w) => format!("judge recommends {w} — m merges it"),
            None => "judge: no winner (verdict in the log pane)".into(),
        };
    }
}

fn draw(frame: &mut Frame, app: &mut SwarmApp, task: &str) {
    let [tabs_area, main_area, status_area] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(1),
    ])
    .areas(frame.area());

    // Tab bar.
    let mut spans: Vec<Span> = vec![Span::styled(
        " WarpDrive ",
        Style::default().fg(Color::Black).bg(Color::Magenta),
    )];
    for (i, c) in app.cands.iter().enumerate() {
        let icon = match (c.status, c.merged) {
            (_, true) => "⇣",
            (Status::Running, _) => "◐",
            (Status::Done, _) => "✓",
            (Status::Failed, _) => "✗",
        };
        let label = format!("  {} {} {}  ", i + 1, c.name, icon);
        let style = if i == app.selected {
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        spans.push(Span::styled(label, style));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), tabs_area);

    // Main: activity log | diff.
    let [log_area, diff_area] =
        Layout::horizontal([Constraint::Percentage(42), Constraint::Percentage(58)])
            .areas(main_area);
    let focused = Style::default().fg(Color::Cyan);
    let unfocused = Style::default().fg(Color::DarkGray);
    let c = &mut app.cands[app.selected];

    let log_block = Block::bordered()
        .title(format!(" activity — {} ", c.model))
        .border_style(if app.focus == Focus::Log {
            focused
        } else {
            unfocused
        });
    let inner = log_block.inner(log_area);
    c.log.area = inner;
    c.log.rebuild(inner.width, &crate::theme::DARK);
    c.log.view_height = inner.height as usize;
    let lines = c.log.visible_lines(&crate::theme::DARK);
    frame.render_widget(log_block, log_area);
    frame.render_widget(Paragraph::new(lines), inner);

    let diff_title = if c.merged {
        " diff (merged ⇣) "
    } else if c.has_patch {
        " diff — m to merge "
    } else {
        " diff "
    };
    let diff_block =
        Block::bordered()
            .title(diff_title)
            .border_style(if app.focus == Focus::Diff {
                focused
            } else {
                unfocused
            });
    let inner = diff_block.inner(diff_area);
    c.diff.area = inner;
    c.diff.rebuild(inner.width, &crate::theme::DARK);
    c.diff.view_height = inner.height as usize;
    let lines = if c.diff.is_empty() {
        vec![Line::from(Span::styled(
            if c.status == Status::Running {
                "…running…"
            } else {
                "(no diff)"
            },
            Style::default().fg(Color::DarkGray),
        ))]
    } else {
        c.diff.visible_lines(&crate::theme::DARK)
    };
    frame.render_widget(diff_block, diff_area);
    frame.render_widget(Paragraph::new(lines), inner);

    // Status line.
    let task_short: String = task.chars().take(60).collect();
    let status = Line::from(vec![
        Span::styled(
            format!(" {task_short} "),
            Style::default().fg(Color::DarkGray),
        ),
        Span::styled(
            " ←/→ candidate · Tab focus · ↑/↓ scroll · m merge · Esc cancel · q quit ",
            Style::default().fg(Color::DarkGray),
        ),
        Span::styled(app.message.clone(), Style::default().fg(Color::Yellow)),
    ]);
    frame.render_widget(Paragraph::new(status), status_area);
}

/// How a race gets refereed: which judge model was asked for (if any) and
/// the System One client available to it. Grouped so the two travel
/// together — a judge spec naming `jev` is meaningless without the client.
pub struct JudgeSetup {
    pub model: Option<String>,
    pub typesafe: Option<Arc<rift_typesafe::TypeSafeClient>>,
}

pub async fn run_swarm_tui(
    factory: ProviderFactory,
    cfg: AgentConfig,
    swarm: Swarm,
    candidates: Vec<Candidate>,
    task: String,
    judge: JudgeSetup,
    notify: NotifyMode,
) -> Result<()> {
    let JudgeSetup {
        model: judge,
        typesafe,
    } = judge;
    // A race is the longest wait rift has: signal its end the same way the
    // chat TUI signals a finished turn (see crate::notify).
    let mut notifier = Notifier::new(NotifyHandle::new(notify), swarm.root());
    let swarm = Arc::new(swarm);
    let (tx, mut rx) = mpsc::unbounded_channel::<(usize, AgentEvent)>();
    let cancel = CancellationToken::new();

    let mut app = SwarmApp {
        cands: candidates
            .iter()
            .map(|c| CandView {
                name: c.name.clone(),
                model: c.model.clone(),
                status: Status::Running,
                log: Pane::new(),
                diff: Pane::new(),
                has_patch: false,
                merged: false,
                stats: None,
            })
            .collect(),
        selected: 0,
        focus: Focus::Diff,
        race_done: false,
        message: String::new(),
        quit: false,
    };

    let num_ctx = cfg.num_ctx;
    let race = {
        let factory = factory.clone();
        let swarm = swarm.clone();
        let cancel = cancel.clone();
        let task = task.clone();
        tokio::spawn(async move {
            run_swarm(&factory, &cfg, &swarm, candidates, &task, tx, &cancel).await
        })
    };
    let mut race_handle = Some(race);
    let mut judge_handle: Option<tokio::task::JoinHandle<Result<JudgeVerdict>>> = None;

    let mut terminal = ratatui::init();
    let _ = execute!(stdout(), EnableMouseCapture);
    // Focus reports tell the notifier whether anyone is looking; not asked
    // for when notifications are off.
    if notifier.wants_focus_reports() {
        let _ = execute!(stdout(), EnableFocusChange);
    }
    // ratatui's panic hook restores raw mode/alt screen only; also turn off
    // mouse capture and focus reporting so a panic doesn't leave the shell
    // spewing mouse escapes or ^[[I / ^[[O on every window switch.
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = execute!(std::io::stdout(), DisableMouseCapture, DisableFocusChange);
        prev_hook(info);
    }));

    let mut needs_redraw = true;
    let result: Result<()> = loop {
        // Drain agent events.
        while let Ok((idx, ev)) = rx.try_recv() {
            app.handle_event(idx, ev);
            needs_redraw = true;
        }
        // Race finished? Load outcomes exactly once; hand them to the judge
        // if one was requested (the TUI stays interactive while it thinks).
        if let Some(handle) = race_handle.take_if(|h| h.is_finished()) {
            match handle.await {
                Ok(outcomes) => {
                    app.load_outcomes(&outcomes);
                    if let Some(judge_model) = judge.clone() {
                        app.message = format!("judge ({judge_model}) is scoring the candidates…");
                        let factory = factory.clone();
                        let task = task.clone();
                        let typesafe = typesafe.clone();
                        judge_handle = Some(tokio::spawn(async move {
                            rift_core::judge_race(
                                typesafe.as_deref(),
                                &factory,
                                &judge_model,
                                num_ctx,
                                &task,
                                &outcomes,
                            )
                            .await
                        }));
                    }
                }
                Err(e) => app.message = format!("race task failed: {e}"),
            }
            // With a judge still to come, the verdict is the moment worth
            // a notification; without one, this is.
            if judge_handle.is_none() {
                notifier.request(Reason::RaceDone);
            }
            needs_redraw = true;
        }
        // Judge finished? Surface the verdict once.
        if let Some(handle) = judge_handle.take_if(|h| h.is_finished()) {
            match handle.await {
                Ok(Ok(v)) => app.load_verdict(&v),
                Ok(Err(e)) => app.message = format!("judge failed: {e:#}"),
                Err(e) => app.message = format!("judge task failed: {e}"),
            }
            notifier.request(Reason::RaceDone);
            needs_redraw = true;
        }

        // While the race runs, keep the timed cadence (streaming logs +
        // running markers); once finished, redraw only on actual changes.
        if needs_redraw || !app.race_done {
            terminal.draw(|f| draw(f, &mut app, &task))?;
            needs_redraw = false;
        }
        if app.quit {
            break Ok(());
        }
        // Bell + desktop notification for a finished race, if the mode and
        // the terminal's focus say the user isn't looking.
        if let Some(reason) = notifier.poll(std::time::Instant::now()) {
            use std::io::Write;
            let mut out = stdout();
            let _ = out.write_all(notifier.render(reason).as_bytes());
            let _ = out.flush();
        }

        if !event::poll(Duration::from_millis(33))? {
            continue;
        }
        match event::read()? {
            Event::FocusGained => notifier.focus_changed(true),
            Event::FocusLost => notifier.focus_changed(false),
            Event::Key(key) if key.kind == KeyEventKind::Press => {
                notifier.user_input(std::time::Instant::now());
                needs_redraw = true;
                match key.code {
                    KeyCode::Char('q') => app.quit = true,
                    KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        cancel.cancel();
                        app.quit = true;
                    }
                    KeyCode::Esc => {
                        if !app.race_done {
                            cancel.cancel();
                            app.message = "cancelling all candidates…".into();
                        }
                    }
                    KeyCode::Left => app.selected = app.selected.saturating_sub(1),
                    KeyCode::Right => app.selected = (app.selected + 1).min(app.cands.len() - 1),
                    KeyCode::Char(d @ '1'..='9') => {
                        let i = (d as usize - '1' as usize).min(app.cands.len() - 1);
                        app.selected = i;
                    }
                    KeyCode::Tab => {
                        app.focus = if app.focus == Focus::Log {
                            Focus::Diff
                        } else {
                            Focus::Log
                        };
                    }
                    KeyCode::Char('m') => {
                        let c = &mut app.cands[app.selected];
                        if !app.race_done {
                            app.message = "wait for the race to finish".into();
                        } else if c.merged {
                            app.message = format!("{} already merged", c.name);
                        } else if !c.has_patch {
                            app.message = format!("{} has no changes to merge", c.name);
                        } else {
                            match swarm.apply_patch(&c.name).await {
                                Ok(()) => {
                                    c.merged = true;
                                    app.message =
                                        format!("merged {} into your working tree ⇣", c.name);
                                }
                                Err(e) => app.message = format!("merge failed: {e:#}"),
                            }
                        }
                    }
                    KeyCode::PageUp
                    | KeyCode::PageDown
                    | KeyCode::Up
                    | KeyCode::Down
                    | KeyCode::Home
                    | KeyCode::End => {
                        let c = &mut app.cands[app.selected];
                        let pane = if app.focus == Focus::Log {
                            &mut c.log
                        } else {
                            &mut c.diff
                        };
                        let page = pane.view_height.saturating_sub(1).max(1);
                        match key.code {
                            KeyCode::PageUp => pane.scroll_up(page),
                            KeyCode::PageDown => pane.scroll_down(page),
                            KeyCode::Up => pane.scroll_up(1),
                            KeyCode::Down => pane.scroll_down(1),
                            KeyCode::Home => pane.scroll_from_bottom = pane.max_scroll(),
                            KeyCode::End => pane.scroll_from_bottom = 0,
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }
            Event::Mouse(mouse) => {
                let c = &mut app.cands[app.selected];
                let over_log = c.log.contains(mouse.column, mouse.row);
                let over_diff = c.diff.contains(mouse.column, mouse.row);
                let pane = if over_diff || (!over_log && app.focus == Focus::Diff) {
                    &mut c.diff
                } else {
                    &mut c.log
                };
                match mouse.kind {
                    MouseEventKind::ScrollUp => {
                        pane.scroll_up(3);
                        needs_redraw = true;
                    }
                    MouseEventKind::ScrollDown => {
                        pane.scroll_down(3);
                        needs_redraw = true;
                    }
                    _ => {}
                }
            }
            Event::Resize(_, _) => {
                needs_redraw = true;
                for c in &mut app.cands {
                    c.log.dirty = true;
                    c.diff.dirty = true;
                }
            }
            _ => {}
        }
    };

    let _ = execute!(stdout(), DisableMouseCapture, DisableFocusChange);
    ratatui::restore();
    cancel.cancel();
    if let Some(handle) = race_handle {
        handle.abort();
    }

    // Post-exit summary on the plain terminal.
    println!("WarpDrive: worktrees kept under .rift/worktrees/ — `rift merge <name> [--cleanup]` still works.");
    for c in &app.cands {
        let state = if c.merged {
            "merged"
        } else if c.has_patch {
            "patch saved"
        } else {
            "no changes"
        };
        let stats = c
            .stats
            .as_ref()
            .map(|s| format!(" ({} steps, {} out tok)", s.iterations, s.output_tokens))
            .unwrap_or_default();
        println!("  {} [{}] — {state}{stats}", c.name, c.model);
    }
    result
}
