//! Goal/loop mode state, /btw side questions, interval parsing, and
//! skill/MCP placement helpers for slash commands.

use super::*;

/// Below this gap between two key events, the second is treated as pasted
/// text rather than a keystroke — so its Enter inserts a newline instead of
/// sending, and its Tab indents instead of completing. Windows has no
/// bracketed paste, so this heuristic is the only thing separating the two.
/// 15ms is ~4x faster than the fastest sustained human typing and ~100x
/// slower than the back-to-back delivery of a console paste, so both sides
/// have a wide margin; time spent redrawing is discounted from the gap.
pub(super) const PASTE_BURST_GAP: Duration = Duration::from_millis(15);

/// Does the key event that just arrived belong to a paste rather than to a
/// person? `gap` is the time since the previous key event with any redraw
/// time already subtracted, `burst_run` how many keys in a row have already
/// looked pasted, and `more_queued` whether further input is waiting behind
/// this one.
///
/// The queue signal only counts inside an established run: on its own it
/// would fire on any queued mouse-move event and turn a hand-pressed Enter
/// into a newline.
pub(super) fn is_paste_burst(gap: Duration, burst_run: u32, more_queued: bool) -> bool {
    gap < PASTE_BURST_GAP || (burst_run >= 2 && more_queued)
}

/// Bare /persistent toggles. /goal always enables the mode, even if it
/// was already on. An inline task uses the ordinary attachment path.
pub(super) fn persistent_command(raw: &str, enabled: bool) -> Option<(bool, &str)> {
    let raw = raw.trim();
    let (cmd, arg) = raw.split_once(char::is_whitespace).unwrap_or((raw, ""));
    let arg = arg.trim();
    match (cmd, arg) {
        ("/persistent", "") => Some((!enabled, "")),
        ("/persistent" | "/goal", "off" | "stop" | "clear") => Some((false, "")),
        ("/persistent" | "/goal", "on") => Some((true, "")),
        ("/persistent" | "/goal", _) => Some((true, arg)),
        _ => None,
    }
}

/// /goal-check auto-continuation cap — the backstop against a condition the model
/// can never verify. /goal-check again resumes where it stopped.
pub(super) const GOAL_MAX_RUNS: u32 = 25;
/// /loop run cap — a week of half-hourly runs; /loop again re-arms.
pub(super) const LOOP_MAX_RUNS: u32 = 336;
/// Consecutive auto-continue turns ("继续") after a mid-turn compaction or
/// an abnormal ending with the plan unfinished — shared cap for both
/// triggers; any user submission re-arms it.
pub(super) const AUTO_CONTINUE_MAX: u32 = 3;
/// The continuation prompt itself — one place to change it.
pub(super) const AUTO_CONTINUE_PROMPT: &str = "继续";

pub(super) struct GoalState {
    pub(super) condition: String,
    pub(super) runs: u32,
}

pub(super) struct LoopState {
    /// The prompt (or /command) to fire each round.
    pub(super) body: String,
    /// None = back-to-back: the next run fires as soon as one finishes.
    pub(super) every: Option<Duration>,
    pub(super) next_at: Instant,
    pub(super) runs: u32,
}

pub(super) fn goal_initial(condition: &str) -> String {
    format!(
        "GOAL: {condition}\n\nWork toward this goal now. When — and only when — the goal is \
         fully met and you have VERIFIED it, include a line starting with GOAL MET in your \
         reply plus a one-line summary. If you cannot verify it yet, keep working instead of \
         claiming it."
    )
}

pub(super) fn goal_continuation(condition: &str) -> String {
    format!(
        "[goal check] The session goal is not yet confirmed met:\n{condition}\n\nContinue \
         working toward it. When it is fully met and VERIFIED, include a line starting with \
         GOAL MET in your reply. Never write GOAL MET without having verified the condition \
         this turn."
    )
}

/// Did the model declare (line-anchored, to dodge instruction echoes) that
/// the goal is met?
pub(super) fn goal_met(reply: &str) -> bool {
    reply
        .lines()
        .any(|l| l.trim_start().starts_with("GOAL MET"))
}

/// Should the turn auto-continue? Two independent triggers, one shared cap:
/// - the turn compacted mid-flight (either stage — prune or summarize), so
///   its work likely did not finish. The checklist is no gate here: an
///   all-done list is often stale (it predates the turn's own plan edits),
///   and it must not strand a turn that was just disturbed mid-work;
/// - it ended abnormally (stuck, out of iterations, wrap-up, empty reply,
///   provider error, context overflow) while the plan checklist still had
///   unfinished items.
///
/// Never when the user is typing (their next instruction wins), or when the
/// turn never reached the model.
pub(super) fn auto_continue_due(
    compacted: bool,
    ran: bool,
    ending: TurnEnding,
    plan: &[PlanItem],
    runs: u32,
    user_typing: bool,
) -> bool {
    if !ran || user_typing || runs >= AUTO_CONTINUE_MAX {
        return false;
    }
    compacted || (ending.abnormal() && plan.iter().any(|i| !i.done))
}

/// Is this input a /bg launch? "/bg" alone or followed by any whitespace
/// (a space, or a Ctrl+J newline before a multi-line task).
pub(super) fn is_bg_command(input: &str) -> bool {
    input
        .trim_start()
        .strip_prefix("/bg")
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
}

/// Short task label for a /bg agent (status bar, notifications): the
/// task's first few words.
pub(super) fn bg_label(task: &str) -> String {
    let words: Vec<&str> = task.split_whitespace().take(6).collect();
    let mut label = words.join(" ");
    if label.chars().count() > 48 {
        label = label.chars().take(47).collect::<String>() + "…";
    } else if task.split_whitespace().count() > words.len() {
        label.push('…');
    }
    label
}

/// Run one /btw side question on a UI-side task (modeled on Claude Code's
/// /btw): it sees the whole conversation but has no tools, its exchange never
/// enters the main history, and — because it bypasses the agent task entirely
/// — it works while the agent is mid-turn. Conversation context comes from
/// the session autosave (history up to the last completed turn).
pub(super) fn spawn_btw(
    fx: mpsc::UnboundedSender<UiEffect>,
    ctx: rift_core::ToolCtx,
    session: PathBuf,
    prior: Vec<(String, String)>,
    question: String,
) {
    tokio::spawn(async move {
        let Some(handle) = ctx.subagent_handle() else {
            let _ = fx.send(UiEffect::Btw {
                question,
                reply: "no provider is ready yet — send one normal message first".into(),
                ok: false,
            });
            return;
        };
        // Snapshot of the main conversation. Empty (fresh session, no turn
        // saved yet) still works — the question just has no history behind it.
        let mut messages: Vec<Message> = std::fs::read_to_string(&session)
            .ok()
            .and_then(|s| serde_json::from_str::<rift_core::SavedSession>(&s).ok())
            .map(|s| s.messages)
            .unwrap_or_default();
        if messages.first().map(|m| m.role) != Some(Role::System) {
            messages.insert(0, Message::system("You are a helpful, concise assistant."));
        }
        // Old reasoning isn't needed to answer an aside; drop it from the
        // request (same trim the agent applies to its own requests).
        for m in &mut messages {
            m.thinking = None;
        }
        // Prior side exchanges make /btw a small conversation of its own.
        for (q, a) in &prior {
            messages.push(Message::user(format!("[side question] {q}")));
            messages.push(Message {
                role: Role::Assistant,
                content: a.clone(),
                thinking: None,
                tool_calls: vec![],
                tool_name: None,
                tool_call_id: None,
                provider_data: None,
                images: vec![],
            });
        }
        messages.push(Message::user(format!(
            "[side question — an aside from the user, NOT part of the main task; this exchange \
             is not kept in the conversation] {question}\n\nAnswer directly and concisely from \
             what you already know in this conversation. You have NO tools for this answer — \
             never emit tool calls; if you would need to look something up, say what you'd check \
             instead. If the question is unrelated to the project, simply answer it."
        )));
        let req = ChatRequest {
            model: handle.cfg.model.clone(),
            messages,
            tools: vec![],
            stream: true,
            think: handle.cfg.think,
            effort: handle.cfg.effort.clone(),
            keep_alive: Some("10m".into()),
            options: Some(ChatOptions {
                num_ctx: Some(handle.cfg.num_ctx),
                temperature: handle.cfg.temperature,
                num_predict: None,
            }),
        };
        // Buffered, not streamed into the transcript: the main turn may be
        // streaming there at the same time, and two interleaved streams would
        // garble both. The answer lands as one block.
        let mut streamed = String::new();
        let mut on_delta = |d: StreamDelta| {
            if let StreamDelta::Content(c) = d {
                streamed.push_str(&c);
            }
        };
        match handle.client.chat_stream(&req, &mut on_delta).await {
            Ok(out) => {
                let reply = if out.message.content.trim().is_empty() {
                    streamed
                } else {
                    out.message.content
                };
                let reply = if reply.trim().is_empty() {
                    "(the model sent no answer)".to_string()
                } else {
                    reply
                };
                let _ = fx.send(UiEffect::Btw {
                    question,
                    reply,
                    ok: true,
                });
            }
            Err(e) => {
                let _ = fx.send(UiEffect::Btw {
                    question,
                    reply: format!("side question failed: {e:#}"),
                    ok: false,
                });
            }
        }
    });
}

/// `30s` / `5m` / `2h` / bare seconds → Duration.
pub(super) fn parse_interval(tok: &str) -> Option<Duration> {
    let (num, unit) = match tok.chars().last()? {
        c @ ('s' | 'm' | 'h') => (&tok[..tok.len() - 1], c),
        c if c.is_ascii_digit() => (tok, 's'),
        _ => return None,
    };
    let n: u64 = num.parse().ok().filter(|n| *n > 0)?;
    Some(Duration::from_secs(match unit {
        'm' => n * 60,
        'h' => n * 3600,
        _ => n,
    }))
}

pub(super) fn fmt_interval(d: Duration) -> String {
    let s = d.as_secs();
    if s.is_multiple_of(3600) {
        format!("{}h", s / 3600)
    } else if s.is_multiple_of(60) {
        format!("{}m", s / 60)
    } else {
        format!("{s}s")
    }
}

/// `--global` (or `-g`) as the first word of a generator command targets the
/// user-wide config; default is project scope. Returns (global, description).
pub(super) fn parse_scope_flag(rest: &str) -> (bool, String) {
    let rest = rest.trim();
    for flag in ["--global", "-g", "--user"] {
        if let Some(desc) = rest.strip_prefix(flag) {
            // Only when it's a whole word, not a prefix of the description.
            if desc.is_empty() || desc.starts_with(char::is_whitespace) {
                return (true, desc.trim().to_string());
            }
        }
    }
    (false, rest.to_string())
}

/// Where a generated skill lands: (directory for the prompt, scope note).
pub(super) fn skill_target(global: bool) -> (String, &'static str) {
    if global {
        let home =
            rift_core::paths::config_dir().unwrap_or_else(|| std::path::PathBuf::from(".config"));
        (
            home.join("rift/skills").display().to_string(),
            "user-wide: available in every project",
        )
    } else {
        (
            ".rift/skills".into(),
            "project-scoped: sessions in this repo only",
        )
    }
}

pub(super) struct McpPlacement {
    /// Directory the server file goes in.
    pub(super) server_dir: String,
    /// Config file to merge the mcp entry into.
    pub(super) config_path: String,
    /// The args[0] path to register — MUST be absolute for global scope
    /// (relative paths resolve against whatever cwd rift runs from).
    pub(super) args_path: String,
    pub(super) trust_note: &'static str,
}

pub(super) fn mcp_placement(global: bool) -> McpPlacement {
    if global {
        let cfg =
            rift_core::paths::config_dir().unwrap_or_else(|| std::path::PathBuf::from(".config"));
        let dir = cfg.join("rift/mcp");
        McpPlacement {
            server_dir: dir.display().to_string(),
            config_path: cfg.join("rift/config.json").display().to_string(),
            args_path: dir.join("<name>.py").display().to_string(),
            trust_note: "it is registered user-wide, so it loads in every project without a trust prompt (user config is the user's own machine) — mention they can review the server file before restarting",
        }
    } else {
        McpPlacement {
            server_dir: ".rift/mcp".into(),
            config_path: ".rift.json".into(),
            args_path: ".rift/mcp/<name>.py".into(),
            trust_note: "rift will ask once to trust it (project-config MCP entries always are)",
        }
    }
}
