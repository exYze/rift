//! TUI frontend: stable, independently scrollable panes.
//!
//! Layout: transcript pane (conversation) | tool-log pane (tool calls,
//! warnings, step markers), status line, multi-line input. Tab moves focus;
//! each pane keeps its own scroll state.
//!
//! Anti-jank invariants (the fixes for the scrolling bugs endemic to agent
//! TUIs):
//! - every pane's text is pre-wrapped to its current width into a flat line
//!   buffer; the viewport is a pure slice — scroll math is exact, no drift
//! - scroll offsets are measured from the BOTTOM; 0 = follow mode
//! - when tokens stream in while a pane is scrolled up, the offset advances
//!   by the appended line count, so the visible text never moves
//! - only End (or Esc when idle) re-enters follow mode

mod draw;
mod editor;
mod goal;
mod input;
mod mentions;
mod prompts;
mod render;
mod run;

pub(crate) use editor::{resolve_editor_with_source, set_config_editor};
pub(crate) use render::{diff_kind, Kind, Pane};
pub(crate) use run::run_tui;

use input::*;

use std::io::stdout;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::Result;
use rift_core::{
    Agent, AgentEvent, AskRequest, PlanItem, SessionStore, Skill, TurnEnding, TurnStats,
};
use rift_ollama::{ChatOptions, ChatRequest, Message, Role, StreamDelta};
use tokio::sync::oneshot;

use crate::commands::{self, CmdCx, PickerItem, UiEffect};
use crate::theme;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph};
use ratatui::Frame;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use goal::*;
use mentions::*;
use render::*;

#[cfg(test)]
mod tests;

/// What the TUI sends to the agent task: a normal prompt for the model
/// (with any image attachments from @-mentions), or a slash command
/// handled locally.
enum UiMsg {
    Prompt(String, Vec<String>, CancellationToken),
    Command(String, CancellationToken),
}

/// Interactive list overlay: command pickers (/model, /sessions) and
/// elicitation choices share the same widget and key handling.
struct PickerState {
    title: String,
    items: Vec<PickerItem>,
    selected: usize,
    kind: PickerKind,
}

enum PickerKind {
    /// Enter runs `template` with `{}` replaced by the chosen value.
    Command { template: String },
    /// Enter answers a pending ask_user question.
    Elicit {
        reply: Option<oneshot::Sender<String>>,
    },
}

/// The `/release-notes` popup: a heading, the raw markdown body lines, and
/// the current scroll offset (in wrapped display lines).
struct NotesPopup {
    title: String,
    body: Vec<String>,
    scroll: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Focus {
    Transcript,
    Log,
}

/// Which pane a mouse event landed in. Distinct from `Focus`: the right-hand
/// slot holds two panes (log and diff) and only one of them is on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PaneId {
    Transcript,
    Log,
    Diff,
}

/// What the right-hand pane shows: the activity log or the live working-tree
/// diff (Ctrl+D toggles).
/// Where a left-button drag started: a text pane or the input box. The
/// release-copy gesture needs to know which selection it just finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Drag {
    Pane(PaneId),
    Input,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LogView {
    Activity,
    Diff,
}

struct App {
    model: String,
    theme: theme::Theme,
    transcript: Pane,
    log: Pane,
    /// Live working-tree diff, refreshed after each write/edit tool result.
    diff: Pane,
    log_view: LogView,
    /// A write/edit landed since the last diff refresh.
    diff_stale: bool,
    /// A `git diff` task is in flight (don't stack them).
    diff_refreshing: bool,
    show_log: bool,
    focus: Focus,
    /// Project root, for @-mention expansion and file completion.
    cwd: PathBuf,
    /// Lazily built file list backing @-mention completion.
    file_index: Option<Vec<String>>,
    input: String,
    /// Byte offset of the input cursor (always on a char boundary).
    cursor: usize,
    history: Vec<String>,
    history_idx: Option<usize>,
    busy: bool,
    status: String,
    cancel: Option<CancellationToken>,
    quit: bool,
    /// Set by /restart: after teardown, main relaunches the (possibly
    /// updated) binary resuming this session.
    restart: bool,
    /// /goal: completion condition; turns auto-continue until the model
    /// verifies it (GOAL MET line) or the run cap / /goal clear stops it.
    goal: Option<GoalState>,
    /// /loop: recurring prompt/command, fixed interval or back-to-back.
    loop_state: Option<LoopState>,
    /// Auto-submission queued by goal/loop/auto-continue logic; the main
    /// loop (which owns prompt_tx) picks it up when the agent is idle.
    pending_auto: Option<String>,
    /// Consecutive auto-continue turns fired after a mid-turn compaction or
    /// an abnormal ending with the plan unfinished; any user submission
    /// re-arms it (see AUTO_CONTINUE_MAX in goal.rs).
    auto_continue_runs: u32,
    /// Assistant text accumulated over the current turn (goal-met check).
    turn_reply: String,
    /// Selected row in the slash-command palette popup.
    palette_idx: usize,
    /// Popup dismissed with Esc; cleared on the next input change.
    palette_off: bool,
    /// Mouse capture on = wheel scrolls panes and drag selects text; off =
    /// the terminal's own selection works instead (Ctrl+T toggles).
    mouse_capture: bool,
    /// Where a left-button drag started, while the button is still down.
    drag: Option<Drag>,
    /// When the in-flight turn/command started (drives the spinner + elapsed
    /// time so long prompt-processing waits visibly aren't a hang).
    turn_started: Option<Instant>,
    /// Open interactive list (model picker, session picker, elicit choices).
    picker: Option<PickerState>,
    /// Pending free-text ask_user question; Enter sends the input as the answer.
    answering: Option<oneshot::Sender<String>>,
    /// The model's task checklist, pinned at the top of the activity pane.
    plan: Vec<PlanItem>,
    /// Discovered skills — palette entries (/skill:<name>) and prompt bodies.
    skills: Vec<Skill>,
    /// The last prompt actually sent to the agent — re-sent by /retry.
    last_prompt: Option<String>,
    /// Cumulative per-session counters surfaced by /stats.
    session_stats: SessionStats,
    /// Background tasks currently running (id, label) — drives the status
    /// bar count; maintained from TaskStarted/TaskFinished events.
    bg_running: Vec<(u64, String)>,
    /// Context-window occupancy (estimated used tokens, num_ctx) — the
    /// status bar gauge; refreshed by AgentEvent::Context after every
    /// turn/command and at startup.
    ctx_gauge: Option<(u64, u64)>,
    /// While a GUI editor (notepad, VS Code…) holds the config open in its
    /// own window, the TUI stays up but dimmed behind a modal telling the
    /// user to close the file. `Some((editor, path))` = that modal is shown;
    /// the event loop watches the editor process and reloads on close.
    /// Terminal editors (vim/nano) don't set this — they take the whole TTY.
    editing_file: Option<(String, String)>,
    /// `/release-notes` overlay: `Some((title, wrapped-off-by scroll))` when
    /// the closable popup is up. A dimmed modal like `editing_file`, but
    /// scrollable and dismissed with Esc/Enter/q.
    notes_popup: Option<NotesPopup>,
    /// Completed-task reports waiting to be fed back to the model as a
    /// [task notification] turn (fires on the next idle tick).
    task_notes: Vec<String>,
    /// Some pending note is for work the model itself started (not only
    /// /bg agents) — picks the notification's closing instruction.
    task_notes_model: bool,
    /// Clipboard images staged by /paste (data URLs) — attached to the next
    /// prompt that gets sent.
    pending_paste: Vec<String>,
    /// The input pane's inner rect, captured on every draw (mouse mapping).
    input_box: Rect,
    /// First input row shown after the visible-window scroll (drag mapping).
    input_first_row: usize,
    /// Live drag-selection inside the input box: (anchor byte, cursor byte).
    input_sel: Option<(usize, usize)>,
    /// /btw side-question exchanges (question, answer) this session — sent
    /// as context for follow-up side questions, never into the main history.
    btw_exchanges: Vec<(String, String)>,
    /// A side question is in flight (one at a time keeps them coherent).
    btw_busy: bool,
    /// Messages typed while a turn runs. Shared with the agent, which hands
    /// them to the model at the next tool-call boundary; leftovers go out
    /// as the next turn once the agent is idle.
    /// Each entry carries what the user typed, echoed into the transcript
    /// when the model actually receives it (so it never splits a reply
    /// still streaming) and restored verbatim to the input on Esc.
    queue: rift_core::InputQueue,
    /// The in-flight turn is a queued message sent between auto turns, not
    /// part of a /goal run: after_turn leaves the goal (and its pending
    /// continuation) alone instead of judging it against this reply.
    side_turn: bool,
    /// Background task registry — /bg reports are read in full from here
    /// (the TaskFinished preview is only the tail).
    bg_tasks: rift_core::BgTasks,
    /// Background agents the user launched with /bg (task id → task text):
    /// their notification tells the model who started them and what for —
    /// the model has never seen these tasks otherwise.
    user_bg: std::collections::HashMap<u64, String>,
}

/// Running per-session counters surfaced by the `/stats` command.
#[derive(Default)]
struct SessionStats {
    turns: u64,
    model_calls: u64,
    output_tokens: u64,
    prompt_tokens: u64,
    /// Prompt tokens summed across every call — the billable input.
    billed_prompt_tokens: u64,
    tool_calls: u64,
    compactions: u64,
    duration_ms: u128,
    /// Summed hardening interventions across turns (see TurnStats::failures).
    failures: rift_core::FailureCounters,
}

impl App {
    fn new(model: String, skills: Vec<Skill>, theme: theme::Theme, cwd: PathBuf) -> Self {
        let mut transcript = Pane::new();
        transcript.set_syntax(theme.syntax);
        Self {
            model,
            theme,
            transcript,
            log: Pane::new(),
            diff: Pane::new(),
            log_view: LogView::Activity,
            diff_stale: false,
            diff_refreshing: false,
            show_log: true,
            focus: Focus::Transcript,
            cwd,
            file_index: None,
            input: String::new(),
            cursor: 0,
            history: vec![],
            history_idx: None,
            busy: false,
            status: "Enter send · /help commands · drag to select+copy · Ctrl+L log · Esc cancel · /quit exit".into(),
            cancel: None,
            quit: false,
            restart: false,
            goal: None,
            loop_state: None,
            pending_auto: None,
            auto_continue_runs: 0,
            turn_reply: String::new(),
            palette_idx: 0,
            palette_off: false,
            mouse_capture: true,
            drag: None,
            turn_started: None,
            picker: None,
            answering: None,
            plan: vec![],
            skills,
            last_prompt: None,
            session_stats: SessionStats::default(),
            bg_running: vec![],
            ctx_gauge: None,
            editing_file: None,
            notes_popup: None,
            task_notes: vec![],
            task_notes_model: false,
            pending_paste: vec![],
            input_box: Rect::default(),
            input_first_row: 0,
            input_sel: None,
            btw_exchanges: vec![],
            btw_busy: false,
            queue: rift_core::InputQueue::default(),
            side_turn: false,
            bg_tasks: rift_core::BgTasks::default(),
            user_bg: std::collections::HashMap::new(),
        }
    }

    /// Entries currently shown in the palette popup (empty = hidden):
    /// (completion text, argument hint, description). Built-in commands plus
    /// discovered skills as /skill:<name>. Live while the user is typing the
    /// command word itself (whitespace = they've moved on to arguments).
    fn palette(&self) -> Vec<(String, String, String)> {
        if self.palette_off
            || self.picker.is_some()
            || self.answering.is_some()
            || self.notes_popup.is_some()
        {
            return vec![];
        }
        // Argument completion for commands with a small enum of arguments:
        // once the command word is typed, offer its argument values (still
        // prefix-filtered), e.g. "/copy l" → "/copy log".
        if let Some(rest) = self.input.strip_prefix("/copy ") {
            let want = rest.trim_start();
            return [
                ("all", "copy the whole transcript"),
                ("log", "copy the activity log"),
            ]
            .iter()
            .filter(|(arg, _)| arg.starts_with(want) && *arg != want)
            .map(|(arg, d)| (format!("/copy {arg}"), String::new(), d.to_string()))
            .collect();
        }
        if !self.input.starts_with('/') || self.input.contains(char::is_whitespace) {
            return vec![];
        }
        let mut entries: Vec<(String, String, String)> = commands::COMMANDS
            .iter()
            .map(|(n, a, d)| (n.to_string(), a.to_string(), d.to_string()))
            .collect();
        for s in &self.skills {
            entries.push((
                format!("/skill:{}", s.name),
                "[task]".into(),
                s.description.clone(),
            ));
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        entries.retain(|e| e.0.starts_with(&self.input));
        entries
    }

    /// Route an incoming ask_user question to the right surface: choices get
    /// the picker overlay, free-text questions switch the input into answer mode.
    fn handle_ask(&mut self, req: AskRequest) {
        // Approval prompts carry the pending diff — render it diff-colored
        // above the question so the user reviews what they're allowing.
        for line in &req.detail {
            self.transcript.push_line(diff_kind(line), line.clone());
        }
        if !req.detail.is_empty() {
            self.transcript.push_line(Kind::Info, String::new());
        }
        self.transcript
            .push_block(Kind::Warn, format!("? {}", req.question));
        if req.choices.is_empty() {
            self.answering = Some(req.reply);
            self.status =
                "the agent is asking — type your answer, Enter to send, Esc to skip".into();
        } else {
            self.picker = Some(PickerState {
                title: req.question,
                items: req
                    .choices
                    .into_iter()
                    .map(|c| PickerItem {
                        value: c.clone(),
                        label: c,
                        detail: String::new(),
                    })
                    .collect(),
                selected: 0,
                kind: PickerKind::Elicit {
                    reply: Some(req.reply),
                },
            });
        }
    }

    /// RIFT banner at the top of the transcript, shown once at startup. The
    /// block is a placeholder — Pane::rebuild draws it sized to the pane, so
    /// the text here is just the tagline rendered under the art.
    fn push_logo(&mut self) {
        self.transcript.push_block(
            Kind::Logo,
            format!("v{} · {}", env!("CARGO_PKG_VERSION"), self.model),
        );
    }

    /// One-time "Tips for getting started" note under the banner — only on a
    /// fresh session (resumed ones already have history to scroll). Points at
    /// the couple of commands a first-time user most wants.
    fn push_getting_started(&mut self) {
        self.transcript.push_block(
            Kind::Info,
            "Tips for getting started\n\
             • Run /init to generate a RIFT.md with instructions for rift\n\
             • Run /release-notes to see what's new in this version\n\
             • Run /help for all commands and keyboard shortcuts"
                .into(),
        );
    }

    /// Rebuild the transcript from a resumed session's message history.
    fn seed_from_messages(&mut self, messages: &[Message]) {
        let blocks_before = self.transcript.blocks.len();
        for msg in messages {
            match msg.role {
                Role::System => {}
                Role::User => {
                    if !msg.content.starts_with("[system]") {
                        self.transcript
                            .push_block(Kind::User, seed_user_preview(&msg.content));
                    }
                }
                Role::Assistant => {
                    if !msg.content.is_empty() {
                        self.transcript
                            .push_block(Kind::Assistant, msg.content.clone());
                    }
                    for tc in &msg.tool_calls {
                        let args =
                            serde_json::to_string(&tc.function.arguments).unwrap_or_default();
                        self.log
                            .push_block(Kind::Tool, tool_call_summary(&tc.function.name, &args));
                    }
                }
                Role::Tool => {
                    let name = msg.tool_name.as_deref().unwrap_or("?");
                    let ok = !msg.content.starts_with("ERROR:");
                    let preview: String = msg
                        .content
                        .chars()
                        .take(120)
                        .collect::<String>()
                        .replace('\n', " ");
                    self.log.push_block(
                        if ok { Kind::Tool } else { Kind::ToolErr },
                        format!("{} {}: {}", if ok { '✓' } else { '✗' }, name, preview),
                    );
                }
            }
        }
        if self.transcript.blocks.len() > blocks_before {
            self.transcript
                .push_block(Kind::Info, "── session resumed ──".into());
        }
    }

    fn focused_pane(&mut self) -> &mut Pane {
        match self.focus {
            Focus::Transcript => &mut self.transcript,
            Focus::Log => self.log_like_pane(),
        }
    }

    /// The pane under a screen cell, if any — hidden panes render at a zero
    /// area, so at most one can match.
    fn pane_at(&self, col: u16, row: u16) -> Option<PaneId> {
        if self.log.contains(col, row) {
            Some(PaneId::Log)
        } else if self.diff.contains(col, row) {
            Some(PaneId::Diff)
        } else if self.transcript.contains(col, row) {
            Some(PaneId::Transcript)
        } else {
            None
        }
    }

    fn pane(&mut self, id: PaneId) -> &mut Pane {
        match id {
            PaneId::Transcript => &mut self.transcript,
            PaneId::Log => &mut self.log,
            PaneId::Diff => &mut self.diff,
        }
    }

    /// Drop any live text selection; true when there was one to drop.
    fn clear_selection(&mut self) -> bool {
        let had = self.transcript.sel.is_some()
            || self.log.sel.is_some()
            || self.diff.sel.is_some()
            || self.input_sel.is_some();
        self.transcript.sel = None;
        self.log.sel = None;
        self.diff.sel = None;
        self.input_sel = None;
        self.drag = None;
        had
    }

    /// The byte offset in `input` under a screen cell of the input pane.
    fn input_offset_at(&self, col: u16, row: u16) -> usize {
        let inner = self.input_box;
        if inner.width == 0 || inner.height == 0 {
            return self.input.len();
        }
        let w = (inner.width as usize).saturating_sub(2).max(1);
        let rows = input_rows(&self.input, w);
        let vis = row
            .saturating_sub(inner.y)
            .min(inner.height.saturating_sub(1)) as usize;
        let Some((text, start, end)) = rows.get(self.input_first_row + vis) else {
            return self.input.len();
        };
        // The row renders as `❯ text` / `… text`: drop the 2-cell prefix.
        let x = (col.saturating_sub(inner.x) as usize).saturating_sub(2);
        let mut used = 0usize;
        for (bi, ch) in text.char_indices() {
            let cw = char_cells(ch);
            if used + cw > x {
                return start + bi;
            }
            used += cw;
        }
        *end
    }

    fn input_select_from(&mut self, col: u16, row: u16) {
        let at = self.input_offset_at(col, row);
        self.input_sel = Some((at, at));
    }

    fn input_select_to(&mut self, col: u16, row: u16) {
        let at = self.input_offset_at(col, row);
        if let Some(sel) = &mut self.input_sel {
            sel.1 = at;
        }
    }

    fn input_selected_text(&self) -> Option<String> {
        let (x, y) = self.input_sel?;
        let (a, b) = (x.min(y), x.max(y));
        let (a, b) = (a.min(self.input.len()), b.min(self.input.len()));
        if a >= b || !self.input.is_char_boundary(a) || !self.input.is_char_boundary(b) {
            return None;
        }
        Some(self.input[a..b].to_string())
    }

    /// Whatever a copy gesture should take: the pane selection if there is
    /// one, else the input selection.
    fn selection_text(&self) -> Option<String> {
        self.transcript
            .selected_text()
            .or_else(|| self.log.selected_text())
            .or_else(|| self.diff.selected_text())
            .or_else(|| self.input_selected_text())
    }

    /// Whichever pane the right-hand slot currently displays.
    fn log_like_pane(&mut self) -> &mut Pane {
        match self.log_view {
            LogView::Activity => &mut self.log,
            LogView::Diff => &mut self.diff,
        }
    }

    /// File list for @-mention completion: workspace files (ignore-aware),
    /// relative forward-slash paths. Built once per session on first use;
    /// the walk is capped so a giant repo can't wedge the UI thread.
    fn file_index(&mut self) -> &[String] {
        if self.file_index.is_none() {
            let mut v: Vec<String> = ignore::WalkBuilder::new(&self.cwd)
                .build()
                .take(10_000)
                .flatten()
                .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
                .filter_map(|e| {
                    e.path()
                        .strip_prefix(&self.cwd)
                        .ok()
                        .map(|p| p.display().to_string().replace('\\', "/"))
                })
                .collect();
            v.sort();
            self.file_index = Some(v);
        }
        self.file_index.as_deref().unwrap_or_default()
    }

    /// The @-token containing the cursor, if any: (byte start, query).
    fn mention_token(&self) -> Option<(usize, String)> {
        let start = self.input[..self.cursor]
            .rfind(char::is_whitespace)
            .map(|i| i + self.input[i..].chars().next().map_or(1, char::len_utf8))
            .unwrap_or(0);
        let token = &self.input[start..self.cursor];
        let q = token.strip_prefix('@')?;
        (!q.contains('@')).then(|| (start, q.to_string()))
    }

    /// Completion candidates for the @-token under the cursor.
    fn mention_palette(&mut self) -> Vec<String> {
        if self.palette_off
            || self.picker.is_some()
            || self.answering.is_some()
            || self.notes_popup.is_some()
        {
            return vec![];
        }
        let Some((_, q)) = self.mention_token() else {
            return vec![];
        };
        let q = q.to_lowercase();
        let mut hits: Vec<String> = self
            .file_index()
            .iter()
            .filter(|p| p.to_lowercase().contains(&q))
            .take(50)
            .cloned()
            .collect();
        // Filename-prefix matches read as the intended target — surface them.
        hits.sort_by_key(|p| {
            let name = p.rsplit('/').next().unwrap_or(p).to_lowercase();
            (!name.starts_with(&q), p.len())
        });
        hits.truncate(8);
        hits
    }

    /// Replace the @-token under the cursor with the chosen path.
    fn complete_mention(&mut self, path: &str) {
        if let Some((start, _)) = self.mention_token() {
            let replacement = format!("@{path} ");
            self.input.replace_range(start..self.cursor, &replacement);
            self.cursor = start + replacement.len();
            self.palette_idx = 0;
        }
    }

    /// Switch the color theme by name (typed `/theme <name>` and the picker
    /// share this — the theme is pure UI state, never routed to the agent).
    /// Built-ins first, then custom JSON themes (user dir + plugins).
    fn apply_theme(&mut self, name: &str) {
        match theme::resolve(name, &self.cwd) {
            Some(th) => {
                self.theme = th;
                // Cached code spans hold the old syntect colors.
                self.transcript.set_syntax(th.syntax);
                self.transcript.dirty = true;
                self.log.dirty = true;
                self.diff.dirty = true;
                self.status = format!("theme: {}", th.name);
            }
            None => {
                self.transcript.push_block(
                    Kind::Warn,
                    format!(
                        "! unknown theme '{name}' — available: {}",
                        theme::names().join(", ")
                    ),
                );
            }
        }
    }

    /// Enter the turn-in-flight state (busy flag, spinner clock, panes back
    /// to the bottom, fresh cancel token) — every path that starts a turn or
    /// command goes through here, then sets its status and sends on
    /// prompt_tx.
    fn begin_turn(&mut self) -> CancellationToken {
        self.busy = true;
        self.turn_started = Some(Instant::now());
        self.transcript.scroll_from_bottom = 0;
        self.log.scroll_from_bottom = 0;
        let cancel = CancellationToken::new();
        self.cancel = Some(cancel.clone());
        cancel
    }

    /// Clear the turn-in-flight state (busy flag, cancel token, spinner clock).
    fn idle(&mut self) {
        self.busy = false;
        self.cancel = None;
        self.turn_started = None;
    }

    fn handle_agent_event(&mut self, ev: AgentEvent) {
        match ev {
            AgentEvent::Iteration(i) => {
                if i == 1 {
                    self.turn_reply.clear();
                }
                self.log.push_block(Kind::Info, format!("· step {i}"));
                self.status = format!("step {i} — waiting for {}…", self.model);
            }
            AgentEvent::Thinking(t) => self.transcript.append_stream(Kind::Thinking, &t),
            AgentEvent::Content(c) => {
                self.turn_reply.push_str(&c);
                self.transcript.append_stream(Kind::Assistant, &c);
            }
            AgentEvent::ToolStart { name, args } => {
                self.session_stats.tool_calls += 1;
                self.log
                    .push_block(Kind::Tool, tool_call_summary(&name, &args));
                self.status = format!("running {name}…");
            }
            AgentEvent::ToolResult { name, ok, preview } => {
                if ok && matches!(name.as_str(), "write" | "edit") {
                    self.diff_stale = true;
                }
                self.log.push_block(
                    if ok { Kind::Tool } else { Kind::ToolErr },
                    format!("{} {name}: {preview}", if ok { '✓' } else { '✗' }),
                );
            }
            // The TUI's diff pane (Tab) already shows the working-tree diff;
            // the per-edit preview marks the applied change in the log, with
            // real ± coloring line by line.
            AgentEvent::EditDiff { path, diff } => {
                self.log.push_line(Kind::Tool, format!("✎ {path}"));
                for l in &diff {
                    self.log.push_line(diff_kind(l), l.clone());
                }
                self.log.push_line(Kind::Info, String::new());
            }
            AgentEvent::Info(i) => {
                if i.starts_with("compacted") {
                    self.session_stats.compactions += 1;
                }
                self.log.push_block(Kind::Info, format!("· {i}"));
            }
            // Sub-agent activity renders as the same tagged activity-log
            // lines it always has; the structure exists for --serve.
            AgentEvent::SubAgentStarted { tag, model, label } => {
                self.log
                    .push_block(Kind::Info, format!("· ⧉ {tag} started ({model}): {label}"));
            }
            AgentEvent::SubAgentActivity { tag, text, .. } => {
                self.log.push_block(Kind::Info, format!("· [{tag}] {text}"));
            }
            AgentEvent::SubAgentFinished { tag, steps } => {
                self.log
                    .push_block(Kind::Info, format!("· [{tag}] finished — {steps} step(s)"));
            }
            AgentEvent::QueuedDelivered { raw } => {
                let count = raw.len();
                for r in raw {
                    self.transcript.push_block(Kind::User, r);
                }
                let what = if count == 1 {
                    "queued message".to_string()
                } else {
                    format!("{count} queued messages")
                };
                self.transcript.push_block(
                    Kind::Info,
                    format!("↳ {what} delivered to the model mid-turn"),
                );
                self.log
                    .push_block(Kind::Info, format!("· {what} delivered mid-turn"));
            }
            AgentEvent::Plan(items) => self.plan = items,
            AgentEvent::Context { used, limit } => {
                self.ctx_gauge = (limit > 0).then_some((used, limit));
            }
            AgentEvent::TaskStarted { id, label } => {
                self.bg_running.push((id, label.clone()));
                self.transcript.push_block(
                    Kind::Info,
                    format!("⚙ background task #{id} started: {label}"),
                );
                self.log
                    .push_block(Kind::Info, format!("⚙ bg #{id} started: {label}"));
            }
            AgentEvent::TaskFinished {
                id,
                label,
                ok,
                preview,
            } => {
                self.bg_running.retain(|(tid, _)| *tid != id);
                let mark = if ok { '✓' } else { '✗' };
                self.transcript.push_block(
                    if ok { Kind::Info } else { Kind::Warn },
                    format!("⚙ background task #{id} {mark} finished: {label}"),
                );
                self.log
                    .push_block(Kind::Info, format!("⚙ bg #{id} {mark} finished: {label}"));
                // Queue the model-facing notification; the idle tick turns
                // pending notes into one auto turn (never mid-turn).
                let outcome = if ok {
                    "completed successfully"
                } else {
                    "FAILED"
                };
                let tail = if preview.trim().is_empty() {
                    String::new()
                } else {
                    format!("\noutput tail:\n{}", preview.trim())
                };
                let note = match self.user_bg.remove(&id) {
                    Some(task) => {
                        // The user asked for this one: show its whole report
                        // as-is rather than only through the model's
                        // paraphrase (the preview is just the tail). Sealed,
                        // so a reply still streaming doesn't run into it.
                        let report = self
                            .bg_tasks
                            .output_of(id)
                            .map(|(_, out)| out)
                            .unwrap_or(preview.clone());
                        if !report.trim().is_empty() {
                            self.transcript.push_sealed(
                                Kind::Assistant,
                                format!("/bg #{id} report:\n{}", report.trim()),
                            );
                        }
                        format!(
                            "Task #{id} is a background agent the user launched themselves with /bg — you did \
                             not start it. Its task was: {task}\nIt {outcome}.{tail}"
                        )
                    }
                    None => {
                        self.task_notes_model = true;
                        format!("Task #{id} ({label}) {outcome}.{tail}")
                    }
                };
                self.task_notes.push(note);
            }
            AgentEvent::Warning(w) => {
                self.log.push_block(Kind::Warn, format!("! {w}"));
                self.transcript.push_block(Kind::Warn, format!("! {w}"));
            }
            AgentEvent::Done(stats) => {
                // idle() clears the cancel token — read it first.
                let cancelled = self.cancel.as_ref().is_some_and(|c| c.is_cancelled());
                self.idle();
                // Catch changes made via bash (git checkout, formatters…) too.
                self.diff_stale = true;
                if stats.iterations > 0 {
                    self.session_stats.turns += 1;
                    self.session_stats.model_calls += stats.iterations as u64;
                    self.session_stats.output_tokens += stats.output_tokens;
                    self.session_stats.prompt_tokens += stats.prompt_tokens;
                    self.session_stats.billed_prompt_tokens += stats.billed_prompt_tokens;
                    self.session_stats.duration_ms += stats.duration_ms;
                    self.session_stats.failures.add(&stats.failures);
                }
                self.status = format!(
                    "done — {} steps · {} prompt tok · {} out tok · {:.1} tok/s",
                    stats.iterations,
                    stats.prompt_tokens,
                    stats.output_tokens,
                    stats.tokens_per_sec
                );
                self.after_turn(
                    cancelled,
                    stats.iterations > 0,
                    stats.failures.compact_prunes > 0 || stats.failures.compact_summaries > 0,
                    stats.ending,
                );
            }
        }
    }

    /// Post-turn /goal, /loop and auto-continue bookkeeping. `ran` is false
    /// when the turn errored out before a single model step (don't
    /// auto-continue into a tight error loop). `compacted` is true when any
    /// compaction stage ran mid-turn (prune or summarize); `ending` comes
    /// from the turn's stats; see [`auto_continue_due`] for the triggers.
    fn after_turn(&mut self, cancelled: bool, ran: bool, compacted: bool, ending: TurnEnding) {
        let side_turn = std::mem::take(&mut self.side_turn);
        if cancelled {
            // Esc is the escape hatch from auto-continuation — always honor it.
            self.pending_auto = None;
            self.auto_continue_runs = 0;
            // Don't fire a surprise notification turn right after a cancel;
            // the completions already showed in the transcript.
            self.task_notes.clear();
            self.task_notes_model = false;
            if let Some(g) = self.goal.take() {
                self.transcript.push_block(
                    Kind::Info,
                    format!("◎ goal cancelled — /goal {} resumes it", g.condition),
                );
            }
            if self.loop_state.take().is_some() {
                self.transcript
                    .push_block(Kind::Info, "↻ loop stopped".into());
            }
            return;
        }
        // A queued side message's reply says nothing about the goal; its
        // continuation is still in pending_auto and runs next.
        if let Some(mut goal) = if side_turn { None } else { self.goal.take() } {
            if goal_met(&self.turn_reply) {
                self.transcript.push_block(
                    Kind::Info,
                    format!("◎ goal met after {} turn(s): {}", goal.runs, goal.condition),
                );
                self.status = "◎ goal met".into();
            } else if !ran {
                self.transcript.push_block(
                    Kind::Warn,
                    format!(
                        "! goal paused — the turn failed; /goal {} resumes it",
                        goal.condition
                    ),
                );
            } else if goal.runs >= GOAL_MAX_RUNS {
                self.transcript.push_block(
                    Kind::Warn,
                    format!(
                        "! goal not met after {GOAL_MAX_RUNS} turns — stopping; /goal {} resumes it",
                        goal.condition
                    ),
                );
            } else {
                goal.runs += 1;
                self.transcript.push_block(
                    Kind::Info,
                    format!("◎ goal not met — continuing (turn {}/{GOAL_MAX_RUNS}) · Esc or /goal clear stops", goal.runs),
                );
                self.pending_auto = Some(goal_continuation(&goal.condition));
                self.goal = Some(goal);
            }
        }
        // A failing back-to-back loop would spin on the error; interval
        // loops ride out one bad run.
        if !ran && self.loop_state.as_ref().is_some_and(|l| l.every.is_none()) {
            self.loop_state = None;
            self.transcript
                .push_block(Kind::Warn, "! loop stopped — the last run failed".into());
        }
        // Keep a turn alive across a mid-turn compaction, or when it ended
        // abnormally with plan items still open. A goal/loop/notification
        // continuation queued above wins; this only fills an empty slot.
        if self.pending_auto.is_none()
            && auto_continue_due(
                compacted,
                ran,
                ending,
                &self.plan,
                self.auto_continue_runs,
                !self.input.trim().is_empty(),
            )
        {
            self.auto_continue_runs += 1;
            let why = if compacted {
                "context compacted mid-turn".to_string()
            } else {
                format!(
                    "plan unfinished and the turn ended abnormally ({})",
                    ending.as_str()
                )
            };
            self.transcript.push_block(
                Kind::Info,
                format!(
                    "◎ {why} — auto-continuing ({}/{AUTO_CONTINUE_MAX}) · Esc or a new instruction stops",
                    self.auto_continue_runs
                ),
            );
            self.pending_auto = Some(AUTO_CONTINUE_PROMPT.into());
        }
    }

    fn handle_ui_effect(&mut self, fx: UiEffect) {
        match fx {
            UiEffect::Picker {
                title,
                items,
                template,
            } => {
                self.picker = Some(PickerState {
                    title,
                    items,
                    selected: 0,
                    kind: PickerKind::Command { template },
                });
            }
            UiEffect::Out(kind, text) => self.transcript.push_block(kind, text),
            UiEffect::Log(kind, text) => self.log.push_block(kind, text),
            UiEffect::Restart => {
                self.restart = true;
                self.quit = true;
            }
            UiEffect::Diff(text) => {
                for line in text.lines() {
                    self.transcript.push_line(diff_kind(line), line.to_string());
                }
                self.transcript.push_line(Kind::Info, String::new());
            }
            UiEffect::Clear => {
                self.transcript = Pane::new();
                self.transcript.set_syntax(self.theme.syntax);
                self.log = Pane::new();
                self.diff = Pane::new();
            }
            UiEffect::Seed(messages) => {
                self.transcript = Pane::new();
                self.transcript.set_syntax(self.theme.syntax);
                self.log = Pane::new();
                self.seed_from_messages(&messages);
            }
            UiEffect::TurnDiff(text) => {
                self.diff_refreshing = false;
                let scroll = self.diff.scroll_from_bottom;
                self.diff = Pane::new();
                if text.trim().is_empty() {
                    self.diff.push_line(
                        Kind::Info,
                        "working tree clean — no uncommitted changes".into(),
                    );
                } else {
                    for line in text.lines().take(4000) {
                        self.diff.push_line(diff_kind(line), line.to_string());
                    }
                }
                // Keep the user's reading position across refreshes; a fresh
                // pane anchors to the top (usize::MAX clamps to max_scroll).
                self.diff.scroll_from_bottom = if scroll == 0 { usize::MAX } else { scroll };
            }
            UiEffect::Model(name) => self.model = name,
            UiEffect::Plan(items) => self.plan = items,
            UiEffect::Pasted(url, kb) => {
                self.pending_paste.push(url);
                self.transcript.push_block(
                    Kind::Info,
                    format!(
                        "📋 clipboard image attached ({kb} KB, {} staged) — it goes with your next message (vision models)",
                        self.pending_paste.len()
                    ),
                );
                self.status = "image staged — type your message".into();
            }
            UiEffect::InsertInput(text) => {
                // One insert for the whole clipboard, exactly like bracketed
                // paste: embedded newlines must not act as Enter presses.
                let text = text.replace("\r\n", "\n").replace('\r', "\n");
                // Clipboard text that is just an image path (copied in a file
                // manager) stages as an attachment rather than a dead path.
                let staged = staged_image_path(&text, &self.cwd).and_then(|path| {
                    image_media_type(&path)
                        .and_then(|mime| read_image_data_url(&path, mime).ok())
                        .map(|(url, kb)| (path, url, kb))
                });
                if let Some((path, url, kb)) = staged {
                    self.pending_paste.push(url);
                    self.transcript.push_block(
                        Kind::Info,
                        format!(
                            "📋 image attached from pasted path ({}, {kb} KB, {} staged) — it goes with your next message",
                            path.display(),
                            self.pending_paste.len()
                        ),
                    );
                    self.status = "image staged — type your message".into();
                    return;
                }
                let chars = text.chars().count();
                self.input.insert_str(self.cursor, &text);
                self.cursor += text.len();
                self.palette_off = false;
                self.palette_idx = 0;
                // Status only (not Done) — a paste can land mid-turn, and
                // resetting busy there would strand the running turn.
                self.status = format!("pasted {chars} chars");
            }
            UiEffect::Btw {
                question,
                reply,
                ok,
            } => {
                self.btw_busy = false;
                if ok {
                    self.transcript
                        .push_block(Kind::Thinking, format!("(btw) {}", reply.trim()));
                    self.btw_exchanges.push((question, reply));
                    // Keep the side thread bounded — it rides along on every
                    // follow-up side question.
                    const BTW_KEEP: usize = 10;
                    if self.btw_exchanges.len() > BTW_KEEP {
                        let excess = self.btw_exchanges.len() - BTW_KEEP;
                        self.btw_exchanges.drain(..excess);
                    }
                    if !self.busy {
                        self.status = "btw: answered — /btw continues the side thread".into();
                    }
                } else {
                    self.transcript
                        .push_block(Kind::Warn, format!("! (btw) {reply}"));
                }
            }
            // Handled by the event loop (need stdout/terminal/restart state);
            // never reach here.
            UiEffect::Osc52(_) => {}
            UiEffect::EditFile(..) => {}
            UiEffect::Host(_) => {}
            UiEffect::Status(status) => self.status = status,
            UiEffect::Done(status) => {
                self.idle();
                self.status = status;
            }
        }
    }
}

/// Ctrl+V / right-click: pull the system clipboard into the input box.
///
/// Text lands at the cursor; if the clipboard holds no text but does hold an
/// image, it is staged as an attachment instead — the same thing `/paste`
/// does, so one gesture covers both kinds of "copy this in".
///
/// Runs off the UI thread: the clipboard helpers shell out, and PowerShell
/// takes the better part of a second to start. The effect that comes back
/// re-reads the cursor, so typing during the wait is not lost.
fn paste_clipboard(fx: &mpsc::UnboundedSender<UiEffect>) {
    let fx = fx.clone();
    tokio::task::spawn_blocking(move || {
        let text = crate::clipboard::paste_via_tool();
        if let Some(text) = &text {
            if !text.is_empty() {
                let _ = fx.send(UiEffect::InsertInput(text.clone()));
                return;
            }
        }
        // No text — a copied screenshot is the other thing people mean.
        if let Ok((url, kb)) = clipboard_image_data_url() {
            let _ = fx.send(UiEffect::Pasted(url, kb));
            return;
        }
        let _ = fx.send(UiEffect::Status(if text.is_some() {
            "nothing on the clipboard".to_string()
        } else if cfg!(target_os = "macos") {
            "no clipboard tool — pbpaste is missing from PATH".to_string()
        } else if cfg!(windows) {
            "no clipboard tool — powershell is missing from PATH".to_string()
        } else {
            "no clipboard tool — install wl-clipboard, xclip, or xsel".to_string()
        }));
    });
}

/// Grab an image from the system clipboard into a temp PNG and return it as
/// a data URL (for /paste). Best-effort per platform: PowerShell on Windows,
/// pngpaste on macOS, wl-paste/xclip on Linux.
pub(crate) fn clipboard_image_data_url() -> anyhow::Result<(String, u64)> {
    let out = std::env::temp_dir().join(format!("rift-paste-{}.png", std::process::id()));
    let path_str = out.display().to_string();
    // Every branch below MUST silence stdout and stderr. The TUI owns the
    // screen: a helper that writes so much as "xclip: not found" scribbles
    // over the rendered frame. That used to be rare (only /paste reached
    // here), but Ctrl+V and right-click land here on any machine without a
    // clipboard tool — which is precisely the machine that prints the error.
    #[cfg(windows)]
    let status = std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-STA",
            "-Command",
            &format!(
                "Add-Type -AssemblyName System.Windows.Forms,System.Drawing; \
                 $img = [System.Windows.Forms.Clipboard]::GetImage(); \
                 if ($img -eq $null) {{ exit 2 }}; \
                 $img.Save('{path_str}', [System.Drawing.Imaging.ImageFormat]::Png)"
            ),
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    #[cfg(target_os = "macos")]
    let status = std::process::Command::new("pngpaste")
        .arg(&path_str)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    // The redirect inside the script covered wl-paste only; xclip's "not
    // found" sailed past the `||` and onto the screen. Belt and braces:
    // silence both commands in the script AND the shell itself.
    #[cfg(all(unix, not(target_os = "macos")))]
    let status = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!(
            "wl-paste --type image/png > '{path_str}' 2>/dev/null || \
             xclip -selection clipboard -t image/png -o > '{path_str}' 2>/dev/null"
        ))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    match status {
        Ok(s)
            if s.success()
                && out.is_file()
                && std::fs::metadata(&out)
                    .map(|m| m.len() > 0)
                    .unwrap_or(false) => {}
        Ok(_) => anyhow::bail!("no image on the clipboard (copy a screenshot first)"),
        Err(e) => anyhow::bail!("clipboard tool unavailable: {e}"),
    }
    let result = read_image_data_url(&out, "image/png");
    let _ = std::fs::remove_file(&out);
    result
}

/// Image media type by extension; None = not an image we attach.
pub(crate) fn image_media_type(path: &std::path::Path) -> Option<&'static str> {
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "bmp" => Some("image/bmp"),
        _ => None,
    }
}

/// Read an image file into a data URL, capped so a stray screenshot dump
/// can't blow up the request. Returns (data URL, size in KB).
pub(crate) fn read_image_data_url(
    path: &std::path::Path,
    mime: &str,
) -> anyhow::Result<(String, u64)> {
    use base64::Engine;
    const IMAGE_MAX_BYTES: u64 = 10 * 1024 * 1024;
    let meta = std::fs::metadata(path)?;
    if meta.len() > IMAGE_MAX_BYTES {
        anyhow::bail!("image is {} MB (max 10 MB)", meta.len() / (1024 * 1024));
    }
    let bytes = std::fs::read(path)?;
    let kb = (bytes.len() as u64) / 1024;
    let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Ok((format!("data:{mime};base64,{encoded}"), kb))
}

/// Everything run_tui needs beyond the agent itself.
pub struct TuiOptions {
    pub model: String,
    pub store: SessionStore,
    pub resumed: Vec<Message>,
    pub mcp: Vec<(String, usize)>,
    pub config_path: Option<PathBuf>,
    pub ask_rx: mpsc::UnboundedReceiver<AskRequest>,
    pub skills: Vec<Skill>,
    pub host: String,
    /// The host/model came from a CLI flag or env var (not config), so a
    /// /restart must pin it again — config alone must not override it.
    pub host_pinned: bool,
    pub model_pinned: bool,
    pub providers: std::collections::HashMap<String, rift_core::ProviderConfig>,
    /// Config `pricing` map for the cost display (built-ins live in
    /// crate::pricing).
    pub pricing: std::collections::HashMap<String, rift_core::config::Pricing>,
    pub theme: theme::Theme,
}

/// How to relaunch after /restart: the exact session file to resume, plus
/// the host/model to pin via CLI flags — but ONLY when they were pinned at
/// launch (a --host/--model flag) or switched mid-session (/host, /model).
/// None = omit the flag so the relaunch re-reads config: "edit config, then
/// /restart" must pick up the edit instead of silently re-pinning the old
/// value (the flag outranks the file).
pub struct RestartSpec {
    pub model: Option<String>,
    pub host: Option<String>,
    pub session: std::path::PathBuf,
}
