//! Slash commands: lines starting with `/` are intercepted by the TUI and
//! handled here instead of being sent to the model. Commands run inside the
//! agent task (which owns the `Agent`); output flows back to the UI as
//! `UiEffect`s. Esc cancels long-running commands (`/compact`, `/swarm`)
//! through the same CancellationToken as normal turns.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use rift_core::{
    builtin_bash_deny, compact, run_swarm, Agent, AgentEvent, Candidate, McpClient, McpTool,
    SessionStore, Swarm,
};
use rift_ollama::{ChatOptions, ChatRequest, Message, OllamaClient, Provider, Role, StreamDelta};
use rift_openai::OpenAiClient;
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

use crate::app::Kind;

/// One row of an interactive picker: `value` is substituted into the
/// command template; `label`/`detail` are what the user sees.
pub struct PickerItem {
    pub value: String,
    pub label: String,
    pub detail: String,
}

/// UI mutations a command can request; drained by the TUI event loop.
pub enum UiEffect {
    /// Open an interactive list; Enter runs `template` with `{}` replaced by
    /// the chosen item's value (e.g. "/model {}").
    Picker {
        title: String,
        items: Vec<PickerItem>,
        template: String,
    },
    /// Styled block appended to the transcript pane.
    Out(Kind, String),
    /// Styled block appended to the activity-log pane.
    Log(Kind, String),
    /// Raw unified diff — the UI classifies and colors each line.
    Diff(String),
    /// Wipe both panes (e.g. `/clear`).
    Clear,
    /// Wipe both panes and rebuild the transcript from message history.
    Seed(Vec<Message>),
    /// Model name changed; update the status bar.
    Model(String),
    /// Default host changed (/host); tracked so /restart relaunches
    /// against the CURRENT server, not the startup one.
    Host(String),
    /// /restart: tear down the TUI and relaunch resuming this session.
    Restart,
    /// Replace the pinned plan checklist (e.g. /plan clear).
    Plan(Vec<rift_core::PlanItem>),
    /// Suspend the TUI, open the file in $EDITOR, then dispatch the carried
    /// slash command (e.g. "/config reload") to hot-apply the result.
    EditFile(PathBuf, String),
    /// Ask the terminal to set the clipboard (OSC 52) — emitted by the UI
    /// loop, which owns stdout.
    Osc52(String),
    /// Update the status line only — for UI-side async tasks whose late
    /// completion must not reset a newer turn's busy/cancel state.
    Status(String),
    /// Fresh `git diff` output for the live diff pane (UI-side refresh task).
    TurnDiff(String),
    /// A /btw side question finished (UI-side task): render the answer and,
    /// on success, remember the exchange for follow-up side questions.
    Btw {
        question: String,
        reply: String,
        ok: bool,
    },
    /// /paste grabbed a clipboard image (data URL, size KB): stage it for
    /// the next prompt.
    Pasted(String, u64),
    /// Ctrl+V / right-click pulled TEXT off the clipboard: drop it into the
    /// input box at the cursor. (Images take the `Pasted` path above.)
    InsertInput(String),
    /// Command finished; status-line text. Always the final effect.
    Done(String),
}

/// State owned by the agent task that commands need beyond the Agent itself.
pub struct CmdCx {
    pub store: SessionStore,
    pub cwd: PathBuf,
    /// (server name, registered tool count) for each configured MCP server.
    pub mcp: Vec<(String, usize)>,
    pub config_path: Option<PathBuf>,
    /// Default Ollama host + configured providers, for provider-aware `/model`.
    pub host: String,
    pub providers: std::collections::HashMap<String, rift_core::ProviderConfig>,
    /// The ADDRESSABLE model name (provider prefix intact) — what /fork
    /// relaunches with; updated on /model switches.
    pub model_addr: String,
}

/// (name, argument hint, one-line description) — the single source of truth
/// driving both `/help` and the input popup palette.
pub const COMMANDS: &[(&str, &str, &str)] = &[
    ("/approve", "[on|off]", "toggle approval mode for write/edit/bash"),
    ("/bg", "<task>", "run a sub-agent in the background (full tools, no conversation context); reports back when done; works while the agent is busy"),
    ("/btw", "<question>|clear", "quick side question — sees the conversation, no tools, never joins the history; works while the agent is busy"),
    ("/clear", "", "wipe the conversation (keeps the session file)"),
    ("/config", "[edit]", "show or edit .rift.json (hot-reloads permissions)"),
    ("/compact", "", "force history compaction now"),
    ("/copy", "[all|log]", "copy last reply / whole transcript / activity log"),
    ("/diff", "", "git diff of the working tree"),
    ("/export", "", "save the transcript as markdown"),
    ("/goal", "[task]|clear", "enable Persistent mode, optionally starting a task"),
    ("/goal-check", "<condition>|clear", "classic goal checks between turns (up to 25 turns)"),
    ("/help", "", "list commands and keys"),
    ("/host", "[url]", "show or switch the model server (saved as the default) — Ollama or OpenAI-compatible, auto-detected"),
    ("/init", "", "generate a RIFT.md project guide"),
    ("/loop", "[30s|5m|2h] <prompt>|stop", "re-run a prompt or /command on an interval (or back-to-back)"),
    ("/persistent", "[on|off|task]", "toggle extended work and verification · Tab steers · Esc cancels"),
    ("/lsp", "", "LSP diagnostics servers: detected languages and status"),
    ("/modulator", "[on|off|review on|review off] [--save|--project]", "completion checks, runtime rules and independent review: show, or switch for this session (--save: always, --project: in this project)"),
    ("/mcp", "[add [--global] <name> <cmd> [args…]|new [--global] <desc>|trust <name>]", "list MCP servers, connect an existing one, generate one, manage trust"),
    ("/merge", "<name> [--cleanup]", "apply a swarm candidate's patch"),
    ("/model", "[name]", "list models on the server, or switch model (saved as the default)"),
    ("/paste", "", "attach a clipboard image to your next message (vision models) — Ctrl+V does this too"),
    ("/permissions", "[add|remove <allow|ask|deny> <rule>]", "show or edit permission rules — Bash(git push *), Edit(src/**), Read(~/.ssh/**)"),
    ("/plan", "[clear]", "show or clear the agent's task checklist"),
    ("/sessions", "[n]", "list saved sessions, or resume the nth"),
    ("/save", "<name>", "name this session (keeps autosaving to it)"),
    ("/search", "[url|off]", "show or set the SearXNG endpoint powering web_search and /deep-research"),
    ("/share", "", "export the transcript as one self-contained HTML page (gist-ready)"),
    ("/deep-research", "<question>", "fan out web searches, fetch and cross-check sources, synthesize a cited report"),
    ("/skills", "[new [--global] <desc>]", "list skills, or generate one (project or user-wide)"),
    ("/swarm", "<task> [--models a,b] [--judge m]", "WarpDrive race in isolated worktrees"),
    ("/tasks", "[send <id> <text>|kill <id>]", "background tasks: list, write to one's stdin, or kill one"),
    ("/worktrees", "", "list swarm worktrees + patches"),
    ("/think", "[on|off|auto|minimal|low|medium|high|xhigh|max]", "thinking mode and reasoning effort (capability-checked)"),
    ("/tokens", "", "context budget, usage estimate, calibration"),
    ("/yolo", "[off]", "stop asking before write/edit/bash (deny list still applies); /yolo off restores prompts"),
    ("/stats", "", "session totals: turns, tokens, tools, compactions"),
    ("/system", "[text|save [text]|edit|reset]", "show or override the system prompt; save/edit/reset manage your own persistent one"),
    ("/temp", "<0.0-2.0>", "set sampling temperature"),
    ("/theme", "[name]", "browse/switch color themes (13 built-in: dark, light, mono, dracula, nord, gruvbox, …)"),
    ("/ctx", "<n>", "set context window (num_ctx) — saved as the default"),
    ("/recap", "", "40-word recap: what the session is working on, where it stands, next step"),
    ("/remember", "[fact]", "save a durable fact to project memory (.rift/memory.md); bare = show memory"),
    ("/release-notes", "", "show what's new in this version (closable popup)"),
    ("/retry", "", "re-run the last prompt"),
    ("/fork", "", "open a second rift window continuing a COPY of this conversation"),
    ("/rewind", "[n]", "rewind n turns (default 1): restore write/edit changes AND the conversation"),
    ("/quit", "", "exit rift"),
    ("/tools", "", "tools the model can call (builtin + MCP)"),
    ("/undo", "", "revert last turn's write/edit changes"),
    ("/restart", "", "relaunch rift and resume this session (loads updates)"),
    ("/update", "", "update rift to the latest release"),
];

fn help_text() -> String {
    let mut out = String::from("commands:\n");
    for (name, args, desc) in COMMANDS {
        let left = if args.is_empty() {
            (*name).to_string()
        } else {
            format!("{name} {args}")
        };
        out.push_str(&format!("  {left:<30}{desc}\n"));
    }
    out.push_str(
        "\nkeys: Enter send · Ctrl+J newline · Ctrl+V paste · Tab focus · Ctrl+L log · Ctrl+D live diff · Esc cancel · /quit exit\n\
         copy: drag the mouse inside either pane — the selection is copied on release, Esc clears it; \
         /copy [all|log] grabs a whole pane; Ctrl+T toggles mouse capture (off = the terminal's own selection)\n\
         mid-turn: Enter queues the message — the model gets it at its next tool call, or as the \
         next turn if it finishes first; Esc cancels the turn and returns queued text to the input\n\
         paste: Ctrl+V or right-click drops the clipboard into the input — text at the cursor, an image \
         staged as an attachment\n\
         @path in a prompt attaches a file outline; @photo.png attaches the image itself \
         (vision models) — Tab completes either",
    );
    out
}

/// Execute one slash-command line. Always emits `UiEffect::Done` last.
pub async fn run_command(
    line: &str,
    agent: &mut Agent,
    cx: &mut CmdCx,
    fx: &UnboundedSender<UiEffect>,
    cancel: &CancellationToken,
) {
    let line = line.trim();
    let (cmd, rest) = match line.split_once(char::is_whitespace) {
        Some((c, r)) => (c, r.trim()),
        None => (line, ""),
    };
    let result = match cmd {
        "/help" => {
            let _ = fx.send(UiEffect::Out(Kind::Info, help_text()));
            Ok("ready".into())
        }
        "/approve" => cmd_approve(rest, agent, fx),
        "/yolo" => cmd_yolo(rest, agent, fx),
        "/config" => cmd_config(rest, agent, cx, fx),
        "/model" => cmd_model(rest, agent, cx, fx).await,
        "/clear" => cmd_clear(agent, cx, fx),
        "/compact" => cmd_compact(agent, cx, fx, cancel).await,
        "/recap" => cmd_recap(agent, fx, cancel).await,
        "/copy" => cmd_copy(rest, agent, fx).await,
        "/tokens" => cmd_tokens(agent, fx),
        "/sessions" => cmd_sessions(rest, agent, cx, fx),
        "/tools" => cmd_tools(agent, fx),
        "/lsp" => cmd_lsp(agent, fx).await,
        "/modulator" => cmd_modulator(rest, agent, cx, fx),
        "/mcp" => cmd_mcp(rest, agent, cx, fx).await,
        "/permissions" => cmd_permissions(rest, agent, cx, fx),
        "/plan" => cmd_plan(rest, agent, fx),
        "/swarm" => cmd_swarm(rest, agent, cx, fx, cancel).await,
        "/merge" => cmd_merge(rest, cx, fx).await,
        "/undo" => cmd_undo(agent, fx),
        "/update" => cmd_update(fx, cancel).await,
        "/restart" => {
            let _ = fx.send(UiEffect::Restart);
            Ok("restarting…".into())
        }
        "/diff" => cmd_diff(cx, fx).await,
        "/host" => cmd_host(rest, agent, cx, fx, cancel).await,
        "/think" => cmd_think(rest, agent, fx).await,
        "/export" => cmd_export(agent, cx, fx),
        "/share" => cmd_share(agent, cx, fx),
        "/system" => cmd_system(rest, agent, cx, fx),
        "/temp" => cmd_temp(rest, agent, fx),
        "/ctx" => cmd_ctx(rest, agent, cx, fx),
        "/save" => cmd_save(rest, agent, cx, fx),
        "/tasks" => cmd_tasks(rest, agent, fx),
        "/search" => cmd_search(rest, agent, fx).await,
        "/rewind" => cmd_rewind(rest, agent, cx, fx),
        "/remember" => cmd_remember(rest, cx, fx),
        "/fork" => cmd_fork(agent, cx, fx),
        "/worktrees" => cmd_worktrees(cx, fx).await,
        // Handled in the chat input (they drive UI state directly);
        // reachable here only via odd nesting like a /loop body.
        "/persistent" | "/goal" | "/goal-check" | "/loop" | "/btw" | "/bg" | "/theme"
        | "/deep-research" => Err(anyhow!("{cmd} runs from the chat input directly")),
        other => Err(anyhow!(
            "unknown command '{other}' — /help lists available commands"
        )),
    };
    let status = match result {
        Ok(s) => s,
        Err(e) => {
            let _ = fx.send(UiEffect::Out(Kind::Warn, format!("! {e:#}")));
            "command failed".into()
        }
    };
    let _ = fx.send(UiEffect::Done(status));
}

/// /tasks — the user-facing view of the background task table (the model
/// uses the `task` tool for the same registry).
fn cmd_tasks(arg: &str, agent: &Agent, fx: &UnboundedSender<UiEffect>) -> Result<String> {
    if let Some(rest) = arg.strip_prefix("kill") {
        let id: u64 = rest
            .trim()
            .parse()
            .map_err(|_| anyhow!("usage: /tasks kill <id> (bare /tasks lists ids)"))?;
        let view = agent.ctx().bg().kill(id)?;
        let _ = fx.send(UiEffect::Out(
            Kind::Info,
            format!("⚙ killed task #{id} ({})", view.label),
        ));
        return Ok(format!("task #{id} killed"));
    }
    if let Some(rest) = arg.strip_prefix("send") {
        let (id, line) = rest
            .trim()
            .split_once(char::is_whitespace)
            .ok_or_else(|| anyhow!("usage: /tasks send <id> <text>"))?;
        let id: u64 = id
            .parse()
            .map_err(|_| anyhow!("usage: /tasks send <id> <text>"))?;
        agent.ctx().bg().send_input(id, line.trim())?;
        let _ = fx.send(UiEffect::Out(
            Kind::Info,
            format!("⚙ sent to task #{id} stdin: {}", line.trim()),
        ));
        return Ok(format!("input sent to task #{id}"));
    }
    if let Some(rest) = arg.strip_prefix("eof") {
        let id: u64 = rest
            .trim()
            .parse()
            .map_err(|_| anyhow!("usage: /tasks eof <id>"))?;
        agent.ctx().bg().close_input(id)?;
        let _ = fx.send(UiEffect::Out(
            Kind::Info,
            format!("⚙ closed task #{id}'s stdin (EOF)"),
        ));
        return Ok(format!("stdin closed for task #{id}"));
    }
    if !arg.is_empty() {
        bail!(
            "usage: /tasks — list · /tasks send <id> <text> — write to stdin · /tasks eof <id> — close stdin · \
             /tasks kill <id> — terminate"
        );
    }
    let tasks = agent.ctx().bg().list();
    if tasks.is_empty() {
        let _ = fx.send(UiEffect::Out(
            Kind::Info,
            "no background tasks this session — the model starts them with bash \
             run_in_background=true or agent background=true"
                .into(),
        ));
        return Ok("no background tasks".into());
    }
    let running = tasks
        .iter()
        .filter(|t| t.status == rift_core::TaskStatus::Running)
        .count();
    let mut out = String::from("background tasks:\n");
    for t in &tasks {
        out.push_str(&format!(
            "  #{} [{}] {} ({}, {}s, {} bytes of output)\n",
            t.id,
            t.status.describe(),
            t.label,
            t.kind.label(),
            t.elapsed_secs,
            t.output_bytes
        ));
    }
    out.push_str("kill one with /tasks kill <id>");
    let _ = fx.send(UiEffect::Out(Kind::Info, out));
    Ok(format!("{running} running / {} total", tasks.len()))
}

/// Write a startup default (`host`/`model`/`num_ctx`) back to config so the
/// next session opens with it — the whole point of switching in the TUI is
/// that it sticks. Never fails the switch itself: an unwritable config is a
/// warning, not a reason to un-switch. If the matching env var is set it
/// outranks the file at launch, so say so rather than let the save look like
/// it did nothing.
fn persist_default(
    cx: &CmdCx,
    key: &str,
    value: serde_json::Value,
    fx: &UnboundedSender<UiEffect>,
) {
    match rift_core::config::set_startup_default(&cx.cwd, key, value) {
        Ok(path) => {
            let mut msg = format!("saved as the default {key} in {}", path.display());
            let env = match key {
                "host" => Some("RIFT_HOST"),
                "model" => Some("RIFT_MODEL"),
                _ => None,
            };
            if let Some(var) = env.filter(|v| std::env::var_os(v).is_some()) {
                msg.push_str(&format!(
                    "\n! {var} is set in this environment and overrides the config at launch — \
                     unset it for the saved {key} to take effect"
                ));
            }
            let _ = fx.send(UiEffect::Out(Kind::Info, msg));
        }
        Err(e) => {
            let _ = fx.send(UiEffect::Out(
                Kind::Warn,
                format!("switched, but could not save {key} for future sessions: {e:#}"),
            ));
        }
    }
}

async fn cmd_model(
    arg: &str,
    agent: &mut Agent,
    cx: &mut CmdCx,
    fx: &UnboundedSender<UiEffect>,
) -> Result<String> {
    // The provider the session is currently routed through, if any. Models it
    // serves are addressed as `<prefix>/<name>`; a BARE name builds against the
    // default host instead — a different server (often the unused localhost
    // Ollama). Used to keep picker values round-trippable, and to recover a
    // bare name typed from that list.
    let prefix: Option<String> = cx
        .model_addr
        .split_once('/')
        .map(|(p, _)| p.to_string())
        .filter(|p| cx.providers.contains_key(p) || crate::builtin_provider_config(p).is_some());
    if arg.is_empty() {
        let models = agent.client().tags().await.context("listing models")?;
        if models.is_empty() {
            bail!("no models installed on {}", agent.client().base_url());
        }
        let count = models.len();
        // Configured roles first — the named tiers of a multi-model setup —
        // but only roles whose model is actually served RIGHT NOW. A role
        // pointing at an offline server, or at a model the current server
        // doesn't have, is a guaranteed-broken pick (the config can lag
        // reality); verify each role against its own provider's live list.
        let current_names: Vec<String> = models.iter().map(|m| m.name.clone()).collect();
        let mut served_by: std::collections::HashMap<String, Option<Vec<String>>> =
            std::collections::HashMap::from([(
                agent.client().base_url().to_string(),
                Some(current_names),
            )]);
        let mut items: Vec<PickerItem> = vec![];
        let mut hidden_roles = 0usize;
        if let Some(h) = agent.ctx().subagent_handle() {
            let mut roles: Vec<(String, String)> = h.roles.into_iter().collect();
            roles.sort();
            for (role, model) in roles {
                let (client, actual) = crate::build_provider(&model, &cx.host, &cx.providers);
                let base = client.base_url().to_string();
                if !served_by.contains_key(&base) {
                    // Short timeout: an offline role server must not wedge
                    // the picker; unreachable = its roles are hidden.
                    let fetched =
                        tokio::time::timeout(std::time::Duration::from_millis(2500), client.tags())
                            .await;
                    let names = match fetched {
                        Ok(Ok(list)) => Some(list.into_iter().map(|m| m.name).collect::<Vec<_>>()),
                        _ => None,
                    };
                    served_by.insert(base.clone(), names);
                }
                match &served_by[&base] {
                    Some(names) if names.iter().any(|n| n == &actual) => items.push(PickerItem {
                        value: model.clone(),
                        label: format!("{role} → {model}"),
                        detail: "configured role".into(),
                    }),
                    _ => hidden_roles += 1,
                }
            }
        }
        items.extend(models.into_iter().map(|m| {
            let detail = if m.name == agent.cfg.model {
                "current".to_string()
            } else {
                m.capabilities.join(", ")
            };
            let value = match &prefix {
                Some(p) => format!("{p}/{}", m.name),
                None => m.name.clone(),
            };
            PickerItem {
                value,
                label: m.name,
                detail,
            }
        }));
        let _ = fx.send(UiEffect::Picker {
            title: format!("select model — {}", agent.client().base_url()),
            items,
            template: "/model {}".into(),
        });
        let mut status = format!("{count} model(s) — ↑↓ select, Enter switch, Esc cancel");
        if hidden_roles > 0 {
            status.push_str(&format!(
                " · {hidden_roles} configured role(s) hidden — model not served by a reachable server"
            ));
        }
        return Ok(status);
    }

    // Route `provider/model` through a configured provider; a bare name uses
    // the default Ollama host. Preflight the *target* client, then swap it in
    // so the rest of the session talks to the right endpoint.
    let mut switched = crate::switch_model(agent, arg, &cx.host, &cx.providers).await;
    let mut addr = arg.to_string();
    // A bare name the default host can't serve, while the session is routed
    // through a provider: the user means that provider's model — the /model
    // list shows exactly those names. Retry prefixed rather than failing with
    // a default-host error that names a server they never configured.
    if switched.is_err() && !arg.contains('/') {
        if let Some(p) = &prefix {
            let prefixed = format!("{p}/{arg}");
            if let Ok(n) = crate::switch_model(agent, &prefixed, &cx.host, &cx.providers).await {
                addr = prefixed;
                switched = Ok(n);
            }
        }
    }
    let note = switched?;
    let arg = addr.as_str();
    // Keep the addressable name current so /fork relaunches with it.
    cx.model_addr = arg.to_string();
    // The UI carries the ADDRESSABLE name (provider prefix intact) — it's
    // what /restart relaunches with and what the status line shows.
    let _ = fx.send(UiEffect::Model(arg.to_string()));
    let _ = fx.send(UiEffect::Out(
        Kind::Info,
        format!("switched to {arg}{note}"),
    ));
    // Save the addressable name: config `model` feeds the same resolver as
    // `--model`, so `provider/model` round-trips.
    persist_default(cx, "model", serde_json::Value::String(arg.to_string()), fx);
    Ok(format!("model: {arg}"))
}

fn cmd_clear(agent: &mut Agent, cx: &mut CmdCx, fx: &UnboundedSender<UiEffect>) -> Result<String> {
    agent.messages.truncate(1); // keep the system prompt
    agent.ctx().clear_plan();
    let _ = fx.send(UiEffect::Plan(vec![]));
    let cwd = cx.cwd.display().to_string();
    cx.store
        .save(&agent.cfg.model, &cwd, &agent.messages, &[])?;
    let _ = fx.send(UiEffect::Clear);
    Ok("conversation cleared".into())
}

fn cmd_temp(arg: &str, agent: &mut Agent, fx: &UnboundedSender<UiEffect>) -> Result<String> {
    if arg.is_empty() {
        let cur = agent
            .cfg
            .temperature
            .map_or("model default".into(), |t| t.to_string());
        let _ = fx.send(UiEffect::Out(
            Kind::Info,
            format!("temperature: {cur}  (set with /temp <0.0-2.0>)"),
        ));
        return Ok("temperature shown".into());
    }
    let t: f64 = arg
        .parse()
        .map_err(|_| anyhow!("not a number: '{arg}' — usage: /temp <0.0-2.0>"))?;
    if !(0.0..=2.0).contains(&t) {
        bail!("temperature must be between 0.0 and 2.0 (low = more reliable tool calling)");
    }
    agent.cfg.temperature = Some(t);
    let _ = fx.send(UiEffect::Out(Kind::Info, format!("temperature set to {t}")));
    Ok(format!("temperature: {t}"))
}

fn cmd_ctx(
    arg: &str,
    agent: &mut Agent,
    cx: &CmdCx,
    fx: &UnboundedSender<UiEffect>,
) -> Result<String> {
    if arg.is_empty() {
        let _ = fx.send(UiEffect::Out(
            Kind::Info,
            format!("num_ctx: {}  (set with /ctx <n>)", agent.cfg.num_ctx),
        ));
        return Ok("num_ctx shown".into());
    }
    let n: u64 = arg
        .parse()
        .map_err(|_| anyhow!("not an integer: '{arg}' — usage: /ctx <n>"))?;
    if n < 512 {
        bail!("num_ctx too small (minimum 512)");
    }
    agent.cfg.num_ctx = n;
    let _ = fx.send(UiEffect::Out(
        Kind::Info,
        format!("num_ctx set to {n} (effective next turn; /model re-clamps to the model's max)"),
    ));
    // Persist the REQUESTED value, not a clamped one — startup re-clamps
    // against whatever model is loaded then.
    persist_default(cx, "num_ctx", serde_json::Value::from(n), fx);
    Ok(format!("num_ctx: {n}"))
}

/// /system — show the prompt; /system <text> — session-only override;
/// /system save|edit|reset — manage the user's persistent custom prompt
/// (~/.config/rift/prompts/custom.md — a `match: *` target that replaces
/// the built-in prompt for every model, every session).
fn cmd_system(
    arg: &str,
    agent: &mut Agent,
    cx: &mut CmdCx,
    fx: &UnboundedSender<UiEffect>,
) -> Result<String> {
    use rift_core::prompts;
    let (sub, rest) = match arg.split_once(char::is_whitespace) {
        Some((s, r)) => (s, r.trim()),
        None => (arg, ""),
    };
    match sub {
        "" => {
            let current = agent
                .messages
                .first()
                .map_or_else(String::new, |m| m.content.clone());
            let note = match prompts::custom_prompt_path() {
                Some(p) if p.exists() => format!(
                    "custom prompt active: {} — /system edit changes it, /system reset restores the built-in",
                    p.display()
                ),
                _ => "no custom prompt saved — /system save <text> persists your own for all models \
                      and sessions (/system <text> is this-session-only)"
                    .into(),
            };
            let _ = fx.send(UiEffect::Out(
                Kind::Info,
                format!("system prompt:\n{current}\n\n{note}"),
            ));
            Ok("system prompt shown".into())
        }
        // Persist: the given text, or the session override set earlier with
        // /system <text>. The composed startup prompt (built-in + project
        // guide) is refused as a source — saving it would bake this repo's
        // RIFT.md into a global prompt.
        "save" => {
            let body = if rest.is_empty() {
                let current = agent
                    .messages
                    .first()
                    .map_or_else(String::new, |m| m.content.clone());
                let (composed, _) = rift_core::system_prompt_with_guide(&agent.cfg.model, &cx.cwd);
                if current.trim().is_empty() || current == composed {
                    bail!(
                        "nothing custom to save — set one first with /system <text>, or pass it \
                         directly: /system save <text>"
                    );
                }
                current
            } else {
                rest.to_string()
            };
            let path = prompts::save_custom_prompt(&body)?;
            recompose_system_prompt(agent, cx);
            let _ = fx.send(UiEffect::Out(
                Kind::Info,
                format!(
                    "custom system prompt saved to {} — replaces the built-in prompt for every \
                     model and session ({{cwd}} and {{shell}} placeholders are filled at startup); \
                     /system reset removes it",
                    path.display()
                ),
            ));
            Ok("custom system prompt saved".into())
        }
        // Open custom.md in the editor; applied on close via /system reload.
        "edit" => {
            let path = prompts::custom_prompt_path()
                .ok_or_else(|| anyhow!("no home directory for the custom prompt"))?;
            if !path.exists() {
                // Seed with the current model's template (placeholders
                // intact) so editing starts from the shipped prompt.
                let mut targets = prompts::override_targets();
                targets.extend(prompts::embedded_targets());
                let seed = prompts::select(&agent.cfg.model, &targets)
                    .map(|t| t.template.clone())
                    .unwrap_or_default();
                prompts::save_custom_prompt(&seed)?;
                let _ = fx.send(UiEffect::Out(
                    Kind::Info,
                    format!(
                        "created {} from the current model's prompt — quit without saving? \
                         /system reset removes it",
                        path.display()
                    ),
                ));
            }
            let _ = fx.send(UiEffect::EditFile(path, "/system reload".into()));
            let (editor, _) = crate::app::resolve_editor_with_source();
            Ok(format!("opening custom prompt in {editor}…"))
        }
        // Internal: dispatched by the UI after $EDITOR exits.
        "reload" => {
            recompose_system_prompt(agent, cx);
            let _ = fx.send(UiEffect::Out(
                Kind::Info,
                "system prompt reloaded from disk and applied to this session".into(),
            ));
            Ok("system prompt reloaded".into())
        }
        "reset" => {
            let removed = prompts::delete_custom_prompt()?;
            recompose_system_prompt(agent, cx);
            let msg = if removed {
                "custom prompt removed — built-in prompt restored (and applied to this session)"
            } else {
                "no custom prompt file to remove — session prompt recomposed from the built-ins"
            };
            let _ = fx.send(UiEffect::Out(Kind::Info, msg.into()));
            Ok("system prompt reset".into())
        }
        // Anything else is override text for this session only.
        _ => {
            let has_system = agent
                .messages
                .first()
                .is_some_and(|m| m.role == Role::System);
            let sys = Message::system(arg.to_string());
            if has_system {
                agent.messages[0] = sys;
            } else {
                agent.messages.insert(0, sys);
            }
            let _ = fx.send(UiEffect::Out(
                Kind::Info,
                "system prompt overridden for this session (kept across /clear; restart to reset; \
                 /system save persists it for all sessions)"
                    .into(),
            ));
            Ok("system prompt set".into())
        }
    }
}

/// Rebuild message[0] from disk: prompt targets (custom/overrides/embedded)
/// for the current model plus the project guide files — the same composition
/// as startup, so save/reset/edit apply live instead of "after restart".
fn recompose_system_prompt(agent: &mut Agent, cx: &CmdCx) {
    let (prompt, _) = rift_core::system_prompt_with_guide(&agent.cfg.model, &cx.cwd);
    let sys = Message::system(prompt);
    if agent
        .messages
        .first()
        .is_some_and(|m| m.role == Role::System)
    {
        agent.messages[0] = sys;
    } else {
        agent.messages.insert(0, sys);
    }
}

fn cmd_save(
    arg: &str,
    agent: &Agent,
    cx: &mut CmdCx,
    fx: &UnboundedSender<UiEffect>,
) -> Result<String> {
    if arg.is_empty() {
        bail!("usage: /save <name>");
    }
    let cwd = cx.cwd.display().to_string();
    let path = cx.store.save_as(
        arg,
        &agent.cfg.model,
        &cwd,
        &agent.messages,
        &agent.ctx().plan_snapshot(),
    )?;
    let name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(arg)
        .to_string();
    let _ = fx.send(UiEffect::Out(
        Kind::Info,
        format!("session named '{name}' — autosaving to {}", path.display()),
    ));
    Ok(format!("saved as {name}"))
}

async fn cmd_worktrees(cx: &CmdCx, fx: &UnboundedSender<UiEffect>) -> Result<String> {
    let swarm = Swarm::discover(&cx.cwd).await?;
    let worktrees = swarm.list_worktrees();
    let patches = swarm.list_patches();
    if worktrees.is_empty() && patches.is_empty() {
        let _ = fx.send(UiEffect::Out(
            Kind::Info,
            "no swarm worktrees or patches — start a race with /swarm <task>".into(),
        ));
        return Ok("no worktrees".into());
    }
    let mut out = String::new();
    if !worktrees.is_empty() {
        out.push_str(&format!(
            "worktrees ({}) under .rift/worktrees/:\n",
            worktrees.len()
        ));
        for w in &worktrees {
            out.push_str(&format!("  {w}\n"));
        }
    }
    if !patches.is_empty() {
        out.push_str(&format!("patches ({}):\n", patches.len()));
        for (name, _) in &patches {
            out.push_str(&format!("  {name}\n"));
        }
    }
    out.push_str(
        "\napply a winner: /merge <name>   ·   add --cleanup to also remove all worktrees",
    );
    let _ = fx.send(UiEffect::Out(Kind::Info, out.trim_end().to_string()));
    Ok(format!(
        "{} worktree(s), {} patch(es)",
        worktrees.len(),
        patches.len()
    ))
}

async fn cmd_compact(
    agent: &mut Agent,
    cx: &CmdCx,
    fx: &UnboundedSender<UiEffect>,
    cancel: &CancellationToken,
) -> Result<String> {
    if agent.messages.len() <= 2 {
        bail!("nothing to compact yet");
    }
    let plan = agent.ctx().plan_snapshot();
    // Record the complete session before this rewrites it — best-effort: a
    // save failure must not block the compaction the user asked for.
    let cwd = cx.cwd.display().to_string();
    if let Err(e) = cx
        .store
        .save(&agent.cfg.model, &cwd, &agent.messages, &plan)
    {
        let _ = fx.send(UiEffect::Out(
            Kind::Warn,
            format!("pre-compaction save failed: {e:#}"),
        ));
    }
    let overhead = compact::estimate_tokens(
        &serde_json::to_string(&agent.registry().tool_defs()).unwrap_or_default(),
    );
    let cal = agent.calibration();
    let before = compact::estimate_prompt_tokens(&agent.messages, overhead, cal);
    let touched = compact::prune_old_turns(&mut agent.messages);
    let after_prune = compact::estimate_prompt_tokens(&agent.messages, overhead, cal);
    let _ = fx.send(UiEffect::Out(
        Kind::Info,
        format!("pruned {touched} old output(s): ~{before} → ~{after_prune} tok\nsummarizing earlier history…"),
    ));
    let rebuilt = tokio::select! {
        biased;
        _ = cancel.cancelled() => bail!("cancelled"),
        r = compact::summarize_history(&**agent.client(), &agent.cfg.model, agent.cfg.num_ctx, &agent.messages, &plan) => r?,
    };
    agent.messages = rebuilt;
    // The rebuild invalidated the rewind checkpoints' message indices.
    agent.clear_turn_marks();
    // A manual /compact re-arms automatic summarization after a failure run.
    agent.note_compact_success();
    let after = compact::estimate_prompt_tokens(&agent.messages, overhead, cal);
    let _ = fx.send(UiEffect::Out(
        Kind::Info,
        format!(
            "compacted: ~{before} → ~{after} tok ({} messages)",
            agent.messages.len()
        ),
    ));
    Ok(format!("compacted to ~{after} tok"))
}

/// /recap — where does this session stand? A ≤40-word side query that sees
/// the whole conversation but has no tools, and whose exchange never joins
/// the history (a one-shot /btw). It runs inside the agent task, so unlike
/// /btw it sees the live context, not the last autosave.
async fn cmd_recap(
    agent: &Agent,
    fx: &UnboundedSender<UiEffect>,
    cancel: &CancellationToken,
) -> Result<String> {
    let has_history = agent
        .messages
        .iter()
        .any(|m| m.role != Role::System && !compact::is_context_note(m));
    if !has_history {
        bail!("nothing to recap yet — send the first message");
    }
    let mut messages = agent.messages.clone();
    // Old reasoning is dead weight for an aside (and the biggest single
    // contributor to a full window), so drop it before estimating.
    for m in &mut messages {
        m.thinking = None;
    }
    // A near-full window is exactly when a recap is wanted: keep the side
    // request inside it with the ladder's cheap first stage — on the copy,
    // the live history stays untouched.
    if compact::compact_due(
        compact::estimate_prompt_tokens(&messages, 0, agent.calibration()),
        agent.cfg.num_ctx,
    ) {
        compact::prune_old_turns(&mut messages);
    }
    messages.push(Message::user(
        "[side request — an aside from the user, NOT part of the main task; this exchange is not \
         kept in the conversation] In at most 40 words, state where this session stands: what is \
         being worked on, what was last done, and the natural next step. Plain text, no tools, \
         no lists — one or two sentences.",
    ));
    let req = ChatRequest {
        model: agent.cfg.model.clone(),
        messages,
        tools: vec![],
        stream: false,
        think: Some(false),
        effort: None,
        keep_alive: Some("10m".into()),
        options: Some(ChatOptions {
            num_ctx: Some(agent.cfg.num_ctx),
            temperature: Some(0.0),
            num_predict: Some(200),
        }),
    };
    let mut noop = |_: StreamDelta| {};
    let outcome = tokio::select! {
        biased;
        _ = cancel.cancelled() => bail!("cancelled"),
        r = agent.client().chat_stream(&req, &mut noop) => r?,
    };
    if outcome.truncation_suspected {
        bail!("the session is too large to recap as-is — /compact first, then retry");
    }
    let mut text = outcome.message.content.trim().to_string();
    if text.is_empty() {
        bail!("the model sent an empty recap — try again, or /compact first");
    }
    if outcome.done_reason.as_deref() == Some("length") {
        text.push('…');
    }
    let _ = fx.send(UiEffect::Out(Kind::Info, format!("◎ recap: {text}")));
    Ok("recap shown".into())
}

fn cmd_tokens(agent: &Agent, fx: &UnboundedSender<UiEffect>) -> Result<String> {
    let overhead = compact::estimate_tokens(
        &serde_json::to_string(&agent.registry().tool_defs()).unwrap_or_default(),
    );
    let cal = agent.calibration();
    let est = compact::estimate_prompt_tokens(&agent.messages, overhead, cal);
    let line = compact::compact_at(agent.cfg.num_ctx);
    let _ = fx.send(UiEffect::Out(
        Kind::Info,
        format!(
            "model:       {} @ {}\n\
             num_ctx:     {} (auto-compacts at {}% ≈ {} tok)\n\
             history:     {} messages, ~{est} tok estimated ({}% full, ~{overhead} tok of tool schemas)\n\
             headroom:    ~{} tok to the auto-compact line\n\
             calibration: {cal:.2}× (actual/estimated, learned from prompt_eval_count)",
            agent.cfg.model,
            agent.client().base_url(),
            agent.cfg.num_ctx,
            compact::COMPACT_AT_PCT,
            line,
            agent.messages.len(),
            compact::usage_pct(est, agent.cfg.num_ctx),
            line.saturating_sub(est),
        ),
    ));
    Ok(format!("~{est}/{line} tok"))
}

fn fmt_age(saved_at: u64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(saved_at);
    let secs = now.saturating_sub(saved_at);
    match secs {
        0..=59 => format!("{secs}s ago"),
        60..=3599 => format!("{}m ago", secs / 60),
        3600..=86_399 => format!("{}h ago", secs / 3600),
        _ => format!("{}d ago", secs / 86_400),
    }
}

fn cmd_sessions(
    arg: &str,
    agent: &mut Agent,
    cx: &mut CmdCx,
    fx: &UnboundedSender<UiEffect>,
) -> Result<String> {
    let paths = SessionStore::list()?;
    if paths.is_empty() {
        bail!("no saved sessions");
    }

    if arg.is_empty() {
        let items: Vec<PickerItem> = paths
            .iter()
            .take(20)
            .enumerate()
            .map(|(i, path)| match SessionStore::load(path) {
                Ok(s) => {
                    let stem = path.file_stem().and_then(|p| p.to_str()).unwrap_or("");
                    // Named sessions (from /save) show their name; timestamped ones don't.
                    let name = if stem.chars().all(|c| c.is_ascii_digit() || c == '-') {
                        String::new()
                    } else {
                        stem.to_string()
                    };
                    PickerItem {
                        value: (i + 1).to_string(),
                        label: format!(
                            "{name:<14} {:<9} {:<16} {:>3} msgs",
                            fmt_age(s.saved_at),
                            s.model,
                            s.messages.len()
                        ),
                        detail: if path == cx.store.path() {
                            "current".into()
                        } else {
                            String::new()
                        },
                    }
                }
                Err(_) => PickerItem {
                    value: (i + 1).to_string(),
                    label: format!("(unreadable) {}", path.display()),
                    detail: String::new(),
                },
            })
            .collect();
        let count = paths.len();
        let _ = fx.send(UiEffect::Picker {
            title: "resume session".into(),
            items,
            template: "/sessions {}".into(),
        });
        return Ok(format!(
            "{count} session(s) — ↑↓ select, Enter resume, Esc cancel"
        ));
    }

    let n: usize = arg.parse().context("usage: /sessions <number>")?;
    let path = paths
        .get(n.saturating_sub(1))
        .ok_or_else(|| anyhow!("no session #{n}"))?;
    let saved = SessionStore::load(path)?;
    let mut messages = saved.messages;
    // Keep the freshly composed system prompt (cwd may differ from then).
    if messages.first().is_some_and(|m| m.role == Role::System) {
        messages[0] = agent.messages[0].clone();
    }
    // Same hidden note startup resume appends: index the prior exploration
    // so the model doesn't re-explore the project to reorient itself.
    if let Some(brief) = rift_core::session::resume_brief(&messages) {
        messages.push(Message::user(brief));
    }
    agent.messages = messages.clone();
    agent.ctx().set_plan(saved.plan.clone());
    let _ = fx.send(UiEffect::Plan(saved.plan));
    cx.store = SessionStore::at(path.clone());
    let count = messages.len();
    let _ = fx.send(UiEffect::Seed(messages));
    Ok(format!("resumed session #{n} ({count} messages)"))
}

fn cmd_tools(agent: &Agent, fx: &UnboundedSender<UiEffect>) -> Result<String> {
    let defs = agent.registry().tool_defs();
    let mut out = String::from("tools the model can call:\n");
    for def in &defs {
        let desc: String = def.function.description.chars().take(70).collect();
        out.push_str(&format!("  {:<14} {desc}\n", def.function.name));
    }
    let _ = fx.send(UiEffect::Out(Kind::Info, out.trim_end().into()));
    Ok(format!("{} tool(s)", defs.len()))
}

/// /lsp — the /mcp mirror for diagnostics servers: which languages the
/// registry covers and whether each server is running/available/missing.
async fn cmd_lsp(agent: &Agent, fx: &UnboundedSender<UiEffect>) -> Result<String> {
    let Some(mgr) = agent.ctx().lsp() else {
        let _ = fx.send(UiEffect::Out(
            Kind::Info,
            "lsp disabled (\"lsp\": false in config)".into(),
        ));
        return Ok("lsp disabled".into());
    };
    let rows = mgr.status().await;
    let mut out = String::from("LSP servers (spawn on the first edit of a matching file):\n");
    for (lang, cmd, state) in &rows {
        out.push_str(&format!("  {lang:<12} {state:<10} {cmd}\n"));
    }
    out.push_str("(diagnostics append to write/edit results; \"lsp\" in config overrides)");
    let running = rows.iter().filter(|(_, _, s)| *s == "running").count();
    let _ = fx.send(UiEffect::Out(Kind::Info, out.trim_end().into()));
    Ok(format!("{running} server(s) running"))
}

/// /modulator — show what is on, or switch it. The plain form lasts for this
/// session; --save and --project also write it to a config file.
fn cmd_modulator(
    arg: &str,
    agent: &mut Agent,
    cx: &CmdCx,
    fx: &UnboundedSender<UiEffect>,
) -> Result<String> {
    const USAGE: &str = "usage: /modulator [on|off|review on|review off] [--save|--project]";
    let (flags, words): (Vec<&str>, Vec<&str>) =
        arg.split_whitespace().partition(|w| w.starts_with("--"));
    let target = match flags.as_slice() {
        [] => None,
        ["--save"] => Some(None),
        ["--project"] => Some(Some(cx.cwd.as_path())),
        _ => bail!("{USAGE}"),
    };
    let (key, on) = match words.as_slice() {
        [] if target.is_none() => {
            let text = rift_core::modulator::describe(&agent.cfg.modulator, &agent.cfg.model);
            let status = text.lines().next().unwrap_or_default().to_string();
            let _ = fx.send(UiEffect::Out(Kind::Info, text));
            return Ok(status);
        }
        ["on"] => ("enabled", true),
        ["off"] => ("enabled", false),
        ["review", "on"] => ("review", true),
        ["review", "off"] => ("review", false),
        _ => bail!("{USAGE}"),
    };
    let saved = match target {
        Some(project) => Some(rift_core::config::set_modulator_switch(project, key, on)?),
        None => None,
    };
    let m = &mut agent.cfg.modulator;
    match key {
        "enabled" => m.enabled = on,
        _ => m.review = on,
    }
    crate::set_modulator_override(match (m.enabled, m.review) {
        (false, _) => rift_core::ModulatorMode::Off,
        (true, true) => rift_core::ModulatorMode::On,
        (true, false) => rift_core::ModulatorMode::NoReview,
    });
    let state = match (m.enabled, m.review) {
        (false, _) => "off",
        (true, true) => "on",
        (true, false) => "on, without the independent review",
    };
    let scope = match saved {
        Some(p) => format!(" (saved to {})", p.display()),
        None => " for this session (--save keeps it, --project keeps it for this project)".into(),
    };
    let _ = fx.send(UiEffect::Out(
        Kind::Info,
        format!("modulator: {state}{scope}"),
    ));
    Ok(format!("modulator: {state}"))
}

async fn cmd_mcp(
    arg: &str,
    agent: &mut Agent,
    cx: &mut CmdCx,
    fx: &UnboundedSender<UiEffect>,
) -> Result<String> {
    // Re-read the config so trust operations see current file contents, not
    // the startup snapshot.
    let config = rift_core::Config::load(&cx.cwd)?.config;
    let (sub, name) = match arg.split_once(char::is_whitespace) {
        Some((s, n)) => (s, n.trim()),
        None => (arg, ""),
    };
    match (sub, name) {
        ("", _) => {
            let mut out = String::new();
            match &cx.config_path {
                Some(p) => out.push_str(&format!("config: {}\n", p.display())),
                None => out.push_str("config: none found (.rift.json or ~/.config/rift/config.json)\n"),
            }
            if config.mcp.is_empty() && config.project_mcp.is_empty() {
                out.push_str("no MCP servers configured");
            } else {
                let active = |n: &str| {
                    cx.mcp
                        .iter()
                        .find(|(an, _)| an == n)
                        .map(|(_, c)| format!("running, {c} tool(s) as {n}_<tool>"))
                        .unwrap_or_else(|| "not running".into())
                };
                out.push_str("MCP servers:\n");
                for (n, s) in &config.mcp {
                    out.push_str(&format!("  {n}: {} — user config, {}\n", s.target(), active(n)));
                }
                for (n, s) in &config.project_mcp {
                    let trust = if rift_core::mcp_entry_trusted(n, s) { "trusted" } else { "NOT trusted" };
                    out.push_str(&format!("  {n}: {} — project config, {trust}, {}\n", s.target(), active(n)));
                }
                out.push_str("(/mcp trust <name> starts an untrusted project server; /mcp untrust <name> revokes)");
            }
            let _ = fx.send(UiEffect::Out(Kind::Info, out.trim_end().into()));
            Ok(format!("{} server(s) running", cx.mcp.len()))
        }
        ("trust", "") | ("untrust", "") => bail!("usage: /mcp {sub} <name>"),
        ("trust", n) => {
            let server = config
                .project_mcp
                .get(n)
                .ok_or_else(|| anyhow!("no MCP server '{n}' in the project config (only project entries need trusting)"))?;
            rift_core::trust_mcp_entry(n, server)?;
            if cx.mcp.iter().any(|(an, _)| an == n) {
                let msg = format!("mcp '{n}' already running; trust recorded");
                let _ = fx.send(UiEffect::Out(Kind::Info, msg.clone()));
                return Ok(msg);
            }
            // Spawn live — tool defs rebuild per request, so it's usable now.
            let mcp = McpClient::spawn(n, server).await?;
            let tools = mcp.list_tools().await?;
            let count = tools.len();
            for info in tools {
                agent.register_tool(Box::new(McpTool::new(mcp.clone(), info)));
            }
            cx.mcp.push((n.to_string(), count));
            let msg = format!("mcp '{n}' trusted and started: {count} tool(s) registered as {n}_<tool>");
            let _ = fx.send(UiEffect::Out(Kind::Info, msg.clone()));
            Ok(msg)
        }
        ("untrust", n) => {
            let server = config
                .project_mcp
                .get(n)
                .ok_or_else(|| anyhow!("no MCP server '{n}' in the project config"))?;
            rift_core::untrust_mcp_entry(n, server)?;
            let running = cx.mcp.iter().any(|(an, _)| an == n);
            let msg = format!(
                "mcp '{n}' untrusted — it won't start next session{}",
                if running { " (still running in this one)" } else { "" }
            );
            let _ = fx.send(UiEffect::Out(Kind::Info, msg.clone()));
            Ok(msg)
        }
        // Connect a preconfigured/off-the-shelf stdio MCP server and persist
        // it: /mcp add [--global] <name> <command> [args…]. Registered live
        // (no restart) and written to the project .rift.json (default) or
        // the user config (--global).
        ("add", rest) => {
            let (global, rest) = match rest.strip_prefix("--global").or_else(|| rest.strip_prefix("-g")) {
                Some(r) if r.is_empty() || r.starts_with(char::is_whitespace) => (true, r.trim()),
                _ => (false, rest),
            };
            let mut words = rest.split_whitespace();
            let (Some(name), Some(command)) = (words.next(), words.next()) else {
                bail!(
                    "usage: /mcp add [--global] <name> <command|url> [args…] — e.g. /mcp add fetch uvx \
                     mcp-server-fetch, or /mcp add docs https://host/mcp"
                );
            };
            if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
                bail!("server name '{name}' must be alphanumeric/dash/underscore (tools register as {name}_<tool>)");
            }
            if cx.mcp.iter().any(|(an, _)| an == name)
                || config.mcp.contains_key(name)
                || config.project_mcp.contains_key(name)
            {
                bail!("MCP server '{name}' already exists — /mcp lists servers, /config edit changes them");
            }
            // An http(s) target is a remote (streamable-HTTP) server; anything
            // else spawns as a stdio command. Auth headers go in the config
            // file ({"headers": {"Authorization": "Bearer …"}}).
            let entry = if command.starts_with("http://") || command.starts_with("https://") {
                rift_core::mcp::McpServerConfig {
                    command: String::new(),
                    args: vec![],
                    env: Default::default(),
                    url: Some(command.to_string()),
                    headers: Default::default(),
                }
            } else {
                rift_core::mcp::McpServerConfig {
                    command: command.to_string(),
                    args: words.map(str::to_string).collect(),
                    env: Default::default(),
                    url: None,
                    headers: Default::default(),
                }
            };
            // Prove it works BEFORE persisting anything: spawn, handshake,
            // and list tools, bounded so a wedged command can't hang the TUI.
            let connect = async {
                let mcp = McpClient::spawn(name, &entry).await?;
                let tools = mcp.list_tools().await?;
                anyhow::Ok((mcp, tools))
            };
            let (mcp, tools) = tokio::time::timeout(std::time::Duration::from_secs(30), connect)
                .await
                .map_err(|_| anyhow!("MCP server '{name}' did not answer within 30s — is `{command}` right?"))??;
            if tools.is_empty() {
                bail!("MCP server '{name}' started but exposes no tools — not saving it");
            }
            let count = tools.len();
            let names: Vec<String> = tools.iter().map(|t| format!("{name}_{}", t.name)).collect();
            for info in tools {
                agent.register_tool(Box::new(McpTool::new(mcp.clone(), info)));
            }
            cx.mcp.push((name.to_string(), count));
            let path = rift_core::config::append_mcp_entry(global, &cx.cwd, name, &entry)?;
            if !global {
                // The user typed this entry themselves — that IS the consent
                // the project-config trust gate exists to collect.
                rift_core::trust_mcp_entry(name, &entry)?;
            }
            let msg = format!(
                "mcp '{name}' connected: {count} tool(s) — {}\nsaved to {} ({})",
                names.join(", "),
                path.display(),
                if global { "user-wide" } else { "this project, pre-trusted" }
            );
            let _ = fx.send(UiEffect::Out(Kind::Info, msg.clone()));
            Ok(format!("mcp '{name}': {count} tool(s) registered"))
        }
        (other, _) => bail!("usage: /mcp [add [--global] <name> <cmd> [args…] | trust|untrust <name>] — got '{other}'"),
    }
}

fn cmd_permissions(
    rest: &str,
    agent: &Agent,
    cx: &CmdCx,
    fx: &UnboundedSender<UiEffect>,
) -> Result<String> {
    // /permissions add|remove <allow|ask|deny> <rule> — persisted to the
    // USER config (rules can only loosen from the user's own machine),
    // applied live by recompiling the rule set from disk.
    if !rest.is_empty() {
        let mut parts = rest.splitn(3, char::is_whitespace);
        let (op, list, rule) = (
            parts.next().unwrap_or(""),
            parts.next().unwrap_or("").to_ascii_lowercase(),
            parts.next().unwrap_or("").trim(),
        );
        if rule.is_empty() || !matches!(list.as_str(), "allow" | "ask" | "deny") {
            bail!("usage: /permissions [add|remove <allow|ask|deny> <Tool(pattern)>] — e.g. /permissions add deny Read(~/.ssh/**)");
        }
        if rift_core::permissions::Rule::parse(rule).is_none() {
            bail!("malformed rule '{rule}' — expected Tool or Tool(pattern), e.g. Bash(git push *), Edit(src/**)");
        }
        let path = match op {
            "add" => rift_core::config::append_user_permission_rule(&list, rule)?,
            "remove" => {
                let (path, mut removed) =
                    rift_core::config::remove_user_permission_rule(&list, rule)?;
                if !removed {
                    // Legacy bash_allow/bash_deny entries display as
                    // Bash(...) rules — removing that form should reach them.
                    let legacy = match list.as_str() {
                        "allow" => Some("bash_allow"),
                        "deny" => Some("bash_deny"),
                        _ => None,
                    };
                    if let (Some(legacy), Some(inner)) = (
                        legacy,
                        rule.strip_prefix("Bash(").and_then(|r| r.strip_suffix(')')),
                    ) {
                        removed = rift_core::config::remove_user_permission_rule(legacy, inner)?.1;
                    }
                }
                if !removed {
                    bail!("rule '{rule}' not found in the user config's permissions.{list}");
                }
                path
            }
            other => {
                bail!("usage: /permissions [add|remove <allow|ask|deny> <rule>] — got '{other}'")
            }
        };
        // Recompile from disk so the change (and any project tightening)
        // applies immediately.
        let loaded = rift_core::Config::load(&cx.cwd)?;
        for w in agent.ctx().set_permissions(&loaded.config.permissions) {
            let _ = fx.send(UiEffect::Out(Kind::Warn, format!("! {w}")));
        }
        let msg = format!(
            "{list} rule {op}{}: {rule} (saved to {})",
            if op == "add" { "ed" } else { "d" },
            path.display()
        );
        let _ = fx.send(UiEffect::Out(Kind::Info, msg.clone()));
        return Ok(msg);
    }
    let (allow, ask, deny) = agent.ctx().permission_rules();
    let mut out = format!(
        "approval mode: {}\n\n",
        if agent.ctx().approval_enabled() {
            "ON — write/edit/bash ask first (/yolo stops asking)"
        } else {
            "off (YOLO) — write/edit/bash run without asking (/yolo off restores prompts)"
        },
    );
    match agent.ctx().bash_wrapper() {
        Some(w) => out.push_str(&format!("sandbox wrapper (permissions.bash_wrapper): {w}\n\n")),
        None => out.push_str(
            "sandbox wrapper: none — bash runs directly (set permissions.bash_wrapper to route through WSL/Docker/firejail)\n\n",
        ),
    }
    out.push_str("allow (skip the approval prompt; user config only, grown by 'always allow'):\n");
    if allow.is_empty() {
        out.push_str("  none yet — choose \"always allow '<rule>'\" on an approval prompt, or /permissions add allow Bash(cargo *)\n");
    } else {
        for rule in &allow {
            out.push_str(&format!("  {rule}\n"));
        }
    }
    out.push_str("\nask (always prompt while approval is on; YOLO suppresses these — use deny to gate regardless):\n");
    if ask.is_empty() {
        out.push_str("  none — /permissions add ask Bash(git push *)\n");
    } else {
        for rule in &ask {
            out.push_str(&format!("  {rule}\n"));
        }
    }
    out.push_str("\ndeny (always refused, even in YOLO mode):\n\nbuilt-in:\n");
    for pat in builtin_bash_deny() {
        out.push_str(&format!("  Bash({pat})\n"));
    }
    if deny.is_empty() {
        out.push_str("\nuser/project: none — /permissions add deny Read(~/.ssh/**)");
    } else {
        out.push_str("\nuser/project:\n");
        for rule in &deny {
            out.push_str(&format!("  {rule}\n"));
        }
    }
    if let Some(p) = &cx.config_path {
        out.push_str(&format!("\nconfig: {}", p.display()));
    }
    let _ = fx.send(UiEffect::Out(Kind::Info, out.trim_end().into()));
    Ok(format!(
        "{} allow · {} ask · {} builtin + {} user deny rule(s)",
        allow.len(),
        ask.len(),
        builtin_bash_deny().len(),
        deny.len()
    ))
}

async fn cmd_swarm(
    rest: &str,
    agent: &Agent,
    cx: &CmdCx,
    fx: &UnboundedSender<UiEffect>,
    cancel: &CancellationToken,
) -> Result<String> {
    // Parse: task words, optional `--models a,b` / `--judge model` / `--explore`.
    let mut task_words: Vec<&str> = vec![];
    let mut models = agent.cfg.model.clone();
    let mut explore = false;
    let mut judge: Option<String> = None;
    let mut words = rest.split_whitespace().peekable();
    while let Some(w) = words.next() {
        match w {
            "--models" => {
                models = words
                    .next()
                    .ok_or_else(|| anyhow!("--models needs a value"))?
                    .to_string();
            }
            "--judge" => {
                judge = Some(
                    words
                        .next()
                        .ok_or_else(|| anyhow!("--judge needs a model"))?
                        .to_string(),
                );
            }
            "--explore" => explore = true,
            _ => task_words.push(w),
        }
    }
    let task = task_words.join(" ");
    if task.is_empty() {
        bail!("usage: /swarm <task> [--models a,b] [--judge model] [--explore]");
    }

    let swarm = Swarm::discover(&cx.cwd).await?;
    let mut candidates: Vec<Candidate> = models
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .enumerate()
        .map(|(i, m)| Candidate::from_model(m, i))
        .collect();
    if explore {
        let extra: Vec<Candidate> = candidates
            .iter()
            .map(|c| Candidate {
                name: format!("{}-hot", c.name),
                model: c.model.clone(),
                temperature: Some(0.8),
            })
            .collect();
        candidates.extend(extra);
    }
    let names: Vec<String> = candidates.iter().map(|c| c.name.clone()).collect();
    let _ = fx.send(UiEffect::Out(
        Kind::Info,
        format!(
            "WarpDrive: racing {} candidate(s) in isolated worktrees — Esc cancels\n  {}",
            names.len(),
            names.join("\n  ")
        ),
    ));

    // Forward race progress (not content streams) into the activity log.
    let (etx, mut erx) = tokio::sync::mpsc::unbounded_channel::<(usize, AgentEvent)>();
    let fx2 = fx.clone();
    let forwarder = tokio::spawn(async move {
        while let Some((idx, ev)) = erx.recv().await {
            let effect = match ev {
                AgentEvent::Iteration(i) => Some((Kind::Info, format!("[{idx}] step {i}"))),
                AgentEvent::ToolStart { name, .. } => {
                    Some((Kind::Tool, format!("[{idx}] → {name}")))
                }
                AgentEvent::ToolResult { name, ok, .. } => Some((
                    if ok { Kind::Tool } else { Kind::ToolErr },
                    format!("[{idx}] {} {name}", if ok { '✓' } else { '✗' }),
                )),
                AgentEvent::Warning(w) => Some((Kind::Warn, format!("[{idx}] ! {w}"))),
                AgentEvent::Done(s) => Some((
                    Kind::Info,
                    format!("[{idx}] finished — {} steps", s.iterations),
                )),
                _ => None,
            };
            if let Some((kind, text)) = effect {
                let _ = fx2.send(UiEffect::Log(kind, text));
            }
        }
    });

    let base_cfg = agent.cfg.clone();
    let factory = crate::provider_factory(&cx.host, &cx.providers);
    let outcomes = run_swarm(&factory, &base_cfg, &swarm, candidates, &task, etx, cancel).await;
    let _ = forwarder.await;

    let mut out = String::from("race results:\n");
    let mut mergeable = 0;
    for o in &outcomes {
        out.push_str(&format!(
            "\n● {} ({})\n",
            o.candidate.name, o.candidate.model
        ));
        if let Some(e) = &o.error {
            out.push_str(&format!("  failed: {e}\n"));
            continue;
        }
        if o.patch_path.is_some() {
            mergeable += 1;
            out.push_str(&format!(
                "  changes: {}\n",
                o.diff_stat.trim().replace('\n', "\n  ")
            ));
        } else {
            out.push_str(&format!("  {}\n", o.diff_stat.trim()));
        }
        let summary: String = o.summary.chars().take(300).collect();
        if !summary.is_empty() {
            out.push_str(&format!("  says: {}\n", summary.replace('\n', " ")));
        }
    }
    let mut verdict_note = String::new();
    if let Some(judge_model) = judge {
        let typesafe = agent.ctx().typesafe();
        match rift_core::judge_race(
            typesafe.as_deref(),
            &factory,
            &judge_model,
            base_cfg.num_ctx,
            &task,
            &outcomes,
        )
        .await
        {
            Ok(v) => {
                out.push_str(&format!("\njudge ({judge_model}):\n{}\n", v.text.trim()));
                if let Some(w) = &v.winner {
                    verdict_note = format!(" — judge recommends {w}");
                }
            }
            Err(e) => out.push_str(&format!("\njudge failed: {e:#}\n")),
        }
    }
    if mergeable > 0 {
        out.push_str("\napply a winner with /merge <name> [--cleanup]");
    }
    let _ = fx.send(UiEffect::Out(Kind::Info, out.trim_end().into()));
    Ok(format!(
        "race done — {mergeable} candidate(s) produced changes{verdict_note}"
    ))
}

async fn cmd_merge(rest: &str, cx: &CmdCx, fx: &UnboundedSender<UiEffect>) -> Result<String> {
    let mut name = None;
    let mut cleanup = false;
    for w in rest.split_whitespace() {
        match w {
            "--cleanup" => cleanup = true,
            other => name = Some(other.to_string()),
        }
    }
    let name = name.ok_or_else(|| anyhow!("usage: /merge <candidate-name> [--cleanup]"))?;
    let swarm = Swarm::discover(&cx.cwd).await?;
    swarm.apply_patch(&name).await?;
    let mut msg = format!("applied patch '{name}' to {}", swarm.root().display());
    if cleanup {
        let n = swarm.cleanup_all().await?;
        msg.push_str(&format!(", removed {n} worktree(s)"));
    }
    let _ = fx.send(UiEffect::Out(Kind::Info, msg.clone()));
    Ok(msg)
}

/// /rewind [n] — the checkpoint restore: files (via the edit journal) and
/// conversation truncate together, then the transcript reseeds and the
/// session file is rewritten so the rewind survives a /restart.
fn cmd_rewind(
    arg: &str,
    agent: &mut Agent,
    cx: &mut CmdCx,
    fx: &UnboundedSender<UiEffect>,
) -> Result<String> {
    let n: usize = match arg.trim() {
        "" => 1,
        s => s
            .parse()
            .map_err(|_| anyhow!("usage: /rewind [n] — got '{s}'"))?,
    };
    let restored = agent.rewind(n)?;
    let cwd = cx.cwd.display().to_string();
    let plan = agent.ctx().plan_snapshot();
    cx.store
        .save(&agent.cfg.model, &cwd, &agent.messages, &plan)?;
    let _ = fx.send(UiEffect::Seed(agent.messages.clone()));
    let mut msg = format!("⏪ rewound {n} turn(s)");
    if restored.is_empty() {
        msg.push_str(" — no write/edit changes to restore");
    } else {
        msg.push_str(&format!(" — restored {} file(s):", restored.len()));
        for p in &restored {
            msg.push_str(&format!("\n  {}", p.display()));
        }
    }
    msg.push_str(
        "\n(bash-made changes are outside the journal — check /diff if the turn ran scripts)",
    );
    let _ = fx.send(UiEffect::Out(Kind::Info, msg.clone()));
    Ok(format!(
        "rewound {n} turn(s), {} file(s) restored",
        restored.len()
    ))
}

/// /remember — append a fact to project memory; bare shows the memory file.
fn cmd_remember(arg: &str, cx: &CmdCx, fx: &UnboundedSender<UiEffect>) -> Result<String> {
    if arg.trim().is_empty() {
        match rift_core::memory::load_memory(&cx.cwd) {
            Some(mem) => {
                let _ = fx.send(UiEffect::Out(Kind::Info, mem));
                Ok("memory shown".into())
            }
            None => {
                let _ = fx.send(UiEffect::Out(
                    Kind::Info,
                    "no project memory yet — /remember <fact> starts one (.rift/memory.md, loaded every session; \
                     the model saves its own learnings with its remember tool)"
                        .into(),
                ));
                Ok("no memory yet".into())
            }
        }
    } else {
        let path = rift_core::memory::append_memory(&cx.cwd, arg)?;
        let msg = format!(
            "🧠 remembered → {} (loads into the system prompt next session)",
            path.display()
        );
        let _ = fx.send(UiEffect::Out(Kind::Info, msg));
        Ok("remembered".into())
    }
}

/// /fork — duplicate this conversation into a NEW session file and open a
/// second rift window resuming the copy. Both windows then autosave to
/// their own files; the original is untouched.
fn cmd_fork(agent: &Agent, cx: &CmdCx, fx: &UnboundedSender<UiEffect>) -> Result<String> {
    let fork_store = SessionStore::create()?;
    let cwd_str = cx.cwd.display().to_string();
    let plan = agent.ctx().plan_snapshot();
    fork_store.save(&agent.cfg.model, &cwd_str, &agent.messages, &plan)?;
    let exe = std::env::current_exe().context("cannot locate the rift binary")?;
    let session = fork_store.path().to_path_buf();
    spawn_fork_window(&exe, &cx.model_addr, &cx.host, &session, &cx.cwd)?;
    let msg = format!(
        "🍴 forked — a new window is opening with a copy of this conversation\n  session copy: {}\n\
         Each window keeps its own history from here.",
        session.display()
    );
    let _ = fx.send(UiEffect::Out(Kind::Info, msg));
    Ok("forked".into())
}

/// Open a new terminal window running `exe --resume <session>`, best-effort
/// per platform. rift is a TUI — it needs a real terminal, so a plain spawn
/// isn't enough.
fn spawn_fork_window(
    exe: &std::path::Path,
    model: &str,
    host: &str,
    session: &std::path::Path,
    cwd: &std::path::Path,
) -> Result<()> {
    #[cfg(windows)]
    {
        // `start` opens a fresh console window; the empty string is its
        // window-title slot.
        std::process::Command::new("cmd")
            .args(["/C", "start", ""])
            .arg(exe)
            .arg("--model")
            .arg(model)
            .arg("--host")
            .arg(host)
            .arg("--resume")
            .arg(session)
            .current_dir(cwd)
            .spawn()
            .context("opening a new console window")?;
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        let script = format!(
            "tell application \"Terminal\" to do script \"cd '{}' && '{}' --model '{}' --host '{}' --resume '{}'\"",
            cwd.display(),
            exe.display(),
            model,
            host,
            session.display()
        );
        std::process::Command::new("osascript")
            .args(["-e", &script])
            .spawn()
            .context("opening a Terminal window via osascript")?;
        Ok(())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let inner = format!(
            "cd '{}' && '{}' --model '{}' --host '{}' --resume '{}'",
            cwd.display(),
            exe.display(),
            model,
            host,
            session.display()
        );
        let candidates: Vec<(String, Vec<String>)> = std::env::var("TERMINAL")
            .ok()
            .into_iter()
            .map(|t| {
                (
                    t,
                    vec!["-e".into(), "sh".into(), "-c".into(), inner.clone()],
                )
            })
            .chain(
                [
                    ("x-terminal-emulator", vec!["-e", "sh", "-c"]),
                    ("gnome-terminal", vec!["--", "sh", "-c"]),
                    ("konsole", vec!["-e", "sh", "-c"]),
                    ("xterm", vec!["-e", "sh", "-c"]),
                ]
                .into_iter()
                .map(|(t, args)| {
                    let mut a: Vec<String> = args.into_iter().map(String::from).collect();
                    a.push(inner.clone());
                    (t.to_string(), a)
                }),
            )
            .collect();
        for (term, args) in candidates {
            if std::process::Command::new(&term)
                .args(&args)
                .spawn()
                .is_ok()
            {
                return Ok(());
            }
        }
        anyhow::bail!("no terminal emulator found (set $TERMINAL) — resume the copy manually: rift --resume <session>")
    }
}

/// /search — show, set (probed + persisted to the user config), or clear
/// the SearXNG endpoint behind web_search and /deep-research.
async fn cmd_search(arg: &str, agent: &Agent, fx: &UnboundedSender<UiEffect>) -> Result<String> {
    match arg.trim() {
        "" => {
            let msg = match agent.ctx().search_url() {
                Some(u) => format!("search endpoint: {u}
change with /search <url>, disable with /search off"),
                None => "web search is not configured — /search <searxng-url> enables it (e.g. /search http://192.168.1.153:8888)".into(),
            };
            let _ = fx.send(UiEffect::Out(Kind::Info, msg));
            Ok("search shown".into())
        }
        "off" => {
            agent.ctx().set_search_url(None);
            let path = rift_core::config::set_user_search_url(None)?;
            let _ = fx.send(UiEffect::Out(
                Kind::Info,
                format!("web search disabled (removed from {})", path.display()),
            ));
            Ok("search off".into())
        }
        url => {
            if !url.starts_with("http://") && !url.starts_with("https://") {
                bail!("that doesn't look like a URL — /search <searxng-url>");
            }
            // Probe before adopting: a real query through the JSON API.
            let base = url.trim_end_matches('/');
            let client = reqwest::Client::new();
            let resp = tokio::time::timeout(
                std::time::Duration::from_secs(15),
                client
                    .get(format!("{base}/search"))
                    .query(&[("q", "test"), ("format", "json")])
                    .send(),
            )
            .await
            .map_err(|_| anyhow!("{base} did not answer within 15s"))?
            .map_err(|e| anyhow!("cannot reach {base}: {e}"))?;
            if !resp.status().is_success() {
                bail!(
                    "{base} answered {} — a SearXNG instance with format=json enabled is required (settings.yml: search.formats include json)",
                    resp.status()
                );
            }
            let count = resp
                .json::<serde_json::Value>()
                .await
                .ok()
                .and_then(|v| v.get("results").and_then(|r| r.as_array()).map(|a| a.len()))
                .unwrap_or(0);
            agent.ctx().set_search_url(Some(base.to_string()));
            let path = rift_core::config::set_user_search_url(Some(base))?;
            let _ = fx.send(UiEffect::Out(
                Kind::Info,
                format!(
                    "🔎 search endpoint set: {base} (probe returned {count} results) — saved to {}",
                    path.display()
                ),
            ));
            Ok(format!("search: {base}"))
        }
    }
}

fn cmd_approve(arg: &str, agent: &Agent, fx: &UnboundedSender<UiEffect>) -> Result<String> {
    match arg {
        "on" => agent.ctx().set_approval(true),
        "off" => agent.ctx().set_approval(false),
        "" => {}
        other => bail!("usage: /approve [on|off] — got '{other}'"),
    }
    let state = if agent.ctx().approval_enabled() {
        "ON — write/edit/bash ask first"
    } else {
        "off"
    };
    let _ = fx.send(UiEffect::Out(Kind::Info, format!("approval mode: {state}")));
    Ok(format!("approval: {state}"))
}

/// /yolo — approval prompts off; /yolo off — back to asking (with the
/// allow-list tracking). Sugar over the same switch /approve flips, named
/// for what it means.
fn cmd_yolo(arg: &str, agent: &Agent, fx: &UnboundedSender<UiEffect>) -> Result<String> {
    match arg {
        "" | "on" => {
            if agent.ctx().approval_enabled() {
                agent.ctx().set_approval(false);
                let _ = fx.send(UiEffect::Out(
                    Kind::Warn,
                    "YOLO mode ON — write/edit/bash run with no prompts at all (ask rules included). \
                     The deny list still applies. /yolo off restores approval prompts."
                        .into(),
                ));
            } else {
                let _ = fx.send(UiEffect::Out(
                    Kind::Info,
                    "already in YOLO mode — /yolo off restores approval prompts".into(),
                ));
            }
            Ok("YOLO: on".into())
        }
        "off" => {
            agent.ctx().set_approval(true);
            let _ = fx.send(UiEffect::Out(
                Kind::Info,
                format!(
                    "YOLO mode off — write/edit/bash ask first again ({} allowed pattern(s) skip the prompt)",
                    agent.ctx().user_allow_patterns().len()
                ),
            ));
            Ok("YOLO: off".into())
        }
        other => bail!("usage: /yolo [off] — got '{other}'"),
    }
}

const CONFIG_TEMPLATE: &str = "{\n  \"host\": \"http://localhost:11434\",\n  \"model\": \"gemma4:26b\",\n  \"mcp\": {},\n  \"permissions\": {\"allow\": [], \"ask\": [], \"deny\": []}\n}\n";

fn cmd_config(
    arg: &str,
    agent: &mut Agent,
    cx: &mut CmdCx,
    fx: &UnboundedSender<UiEffect>,
) -> Result<String> {
    match arg {
        "" => {
            let mut out = String::new();
            match &cx.config_path {
                Some(p) => {
                    out.push_str(&format!("config: {}\n\n", p.display()));
                    let body = std::fs::read_to_string(p).unwrap_or_else(|e| format!("(unreadable: {e})"));
                    let capped: String = body.chars().take(1500).collect();
                    out.push_str(capped.trim_end());
                    if capped.len() < body.len() {
                        out.push_str("\n[truncated]");
                    }
                }
                None => out.push_str(
                    "no config file found — checked .rift.json (project) and ~/.config/rift/config.json (user)\ncreate one with /config edit",
                ),
            }
            out.push_str(&format!(
                "\n\nruntime: approval {}, {} user deny pattern(s)\nedit with /config edit (permissions hot-reload; MCP changes need a restart)",
                if agent.ctx().approval_enabled() { "ON" } else { "off" },
                agent.ctx().user_deny_patterns().len(),
            ));
            let _ = fx.send(UiEffect::Out(Kind::Info, out.trim().into()));
            Ok("config shown".into())
        }
        "edit" => {
            let path = cx
                .config_path
                .clone()
                .unwrap_or_else(|| cx.cwd.join(".rift.json"));
            if !path.exists() {
                std::fs::write(&path, CONFIG_TEMPLATE)
                    .with_context(|| format!("creating {}", path.display()))?;
                let _ = fx.send(UiEffect::Out(
                    Kind::Info,
                    format!("created {}", path.display()),
                ));
            }
            let _ = fx.send(UiEffect::EditFile(path, "/config reload".into()));
            // Say what will actually open — the resolved editor is a
            // surprise otherwise, especially when the PATH probe picked it.
            let (editor, source) = crate::app::resolve_editor_with_source();
            Ok(if source == "default" {
                format!(
                    "opening config in {editor}… (default — set \"editor\" in the user config or $EDITOR to change)"
                )
            } else {
                format!("opening config in {editor}… (from {source})")
            })
        }
        // Internal: dispatched by the UI after $EDITOR exits.
        "reload" => {
            // A hand-edited config that no longer parses must not surface as
            // a bare error with the settings in limbo: the previous config
            // stays live, and the message points at the exact JSON error
            // (serde includes line and column) plus the way back in.
            let loaded = match rift_core::Config::load(&cx.cwd) {
                Ok(l) => l,
                Err(e) => {
                    let _ = fx.send(UiEffect::Out(
                        Kind::Warn,
                        format!(
                            "! config not reloaded — {e:#}\n  previous settings still active; run /config edit to fix it"
                        ),
                    ));
                    return Ok("config reload failed; previous settings kept".into());
                }
            };
            for w in &loaded.warnings {
                let _ = fx.send(UiEffect::Out(Kind::Warn, format!("! {w}")));
            }
            let config = loaded.config;
            for w in agent.ctx().set_permissions(&config.permissions) {
                let _ = fx.send(UiEffect::Out(Kind::Warn, format!("! {w}")));
            }
            agent
                .ctx()
                .set_bash_wrapper(config.permissions.bash_wrapper.clone());
            agent.ctx().set_search_url(config.search_url.clone());
            let (mut modulator, warnings) =
                rift_core::ModulatorConfig::resolve(config.modulator.as_ref());
            for w in warnings {
                let _ = fx.send(UiEffect::Out(Kind::Warn, format!("! {w}")));
            }
            if let Some(mode) = crate::modulator_override() {
                modulator.apply(mode);
            }
            agent.cfg.modulator = modulator;
            crate::app::set_config_editor(config.editor.clone());
            agent
                .ctx()
                .set_approval(config.permissions.approve_effective());
            // Hooks: only already-trusted project entries reload here (the
            // trust prompt is a startup interaction); new ones need /restart.
            let mut post_edit = config.hooks.post_edit.clone();
            post_edit.extend(
                config
                    .project_hooks
                    .post_edit
                    .iter()
                    .filter(|h| rift_core::config::hook_trusted(h))
                    .cloned(),
            );
            agent.ctx().set_post_edit_hooks(&post_edit);
            cx.config_path = loaded.paths.last().cloned();
            let (allow_n, ask_n, deny_n) = {
                let (a, k, d) = agent.ctx().permission_rules();
                (a.len(), k.len(), d.len())
            };
            let msg = format!(
                "config reloaded — approval {}, {} allow / {} ask / {} deny rule(s) (host/model/MCP changes need a restart)",
                if config.permissions.approve_effective() { "ON" } else { "off" },
                allow_n, ask_n, deny_n,
            );
            let _ = fx.send(UiEffect::Out(Kind::Info, msg.clone()));
            Ok(msg)
        }
        other => bail!("usage: /config [edit] — got '{other}'"),
    }
}

fn cmd_plan(arg: &str, agent: &Agent, fx: &UnboundedSender<UiEffect>) -> Result<String> {
    match arg {
        "clear" => {
            agent.ctx().clear_plan();
            let _ = fx.send(UiEffect::Plan(vec![]));
            let _ = fx.send(UiEffect::Out(Kind::Info, "plan cleared".into()));
            Ok("plan cleared".into())
        }
        "" => {
            let items = agent.ctx().plan_snapshot();
            if items.is_empty() {
                bail!("no plan yet — the agent sets one with its plan tool on multi-step tasks");
            }
            let done = items.iter().filter(|i| i.done).count();
            let mut out = format!("plan ({done}/{} done):\n", items.len());
            for item in &items {
                out.push_str(&format!(
                    "  {} {}\n",
                    if item.done { "☑" } else { "☐" },
                    item.text
                ));
            }
            let _ = fx.send(UiEffect::Out(Kind::Info, out.trim_end().into()));
            Ok(format!("{done}/{} done", items.len()))
        }
        other => bail!("usage: /plan [clear] — got '{other}'"),
    }
}

async fn cmd_copy(arg: &str, agent: &Agent, fx: &UnboundedSender<UiEffect>) -> Result<String> {
    let text = match arg {
        "" => agent
            .messages
            .iter()
            .rev()
            .find(|m| m.role == Role::Assistant && !m.content.trim().is_empty())
            .map(|m| m.content.clone())
            .ok_or_else(|| anyhow!("nothing to copy yet — no assistant reply in this session"))?,
        "all" => {
            let mut out = String::new();
            for m in &agent.messages {
                match m.role {
                    Role::User if !compact::is_context_note(m) => {
                        out.push_str(&format!("USER: {}\n\n", m.content));
                    }
                    Role::Assistant if !m.content.is_empty() => {
                        out.push_str(&format!("ASSISTANT: {}\n\n", m.content));
                    }
                    _ => {}
                }
            }
            if out.is_empty() {
                bail!("nothing to copy yet");
            }
            out
        }
        other => bail!("usage: /copy [all|log] — got '{other}'"),
    };
    let chars = text.chars().count();
    let status = match crate::clipboard::copy_via_tool(&text).await {
        Some(tool) => format!("copied {chars} chars to the clipboard (via {tool})"),
        None => {
            // No clipboard tool — ask the terminal itself (OSC 52).
            let _ = fx.send(UiEffect::Osc52(text));
            format!("sent {chars} chars to the terminal clipboard (OSC 52)")
        }
    };
    let _ = fx.send(UiEffect::Out(Kind::Info, status.clone()));
    Ok(status)
}

async fn cmd_update(fx: &UnboundedSender<UiEffect>, cancel: &CancellationToken) -> Result<String> {
    let _ = fx.send(UiEffect::Out(
        Kind::Info,
        "checking for the latest release…".into(),
    ));
    let outcome = tokio::select! {
        biased;
        _ = cancel.cancelled() => bail!("cancelled"),
        r = crate::update::self_update(env!("CARGO_PKG_VERSION")) => r?,
    };
    let msg = outcome.plain();
    let note = if outcome.did_update() {
        "\nrun /restart to load the new version — your chat resumes automatically"
    } else {
        ""
    };
    let _ = fx.send(UiEffect::Out(Kind::Info, format!("{msg}{note}")));
    Ok(msg)
}

fn cmd_undo(agent: &Agent, fx: &UnboundedSender<UiEffect>) -> Result<String> {
    let restored = agent.ctx().undo_last_turn()?;
    if restored.is_empty() {
        bail!("nothing to undo (only write/edit tool changes are tracked)");
    }
    let mut out = String::from("restored to pre-turn state:\n");
    for p in &restored {
        out.push_str(&format!("  {}\n", p.display()));
    }
    out.push_str("(note: changes made via bash are not tracked)");
    let _ = fx.send(UiEffect::Out(Kind::Info, out.trim_end().into()));
    Ok(format!("undid {} file(s)", restored.len()))
}

async fn cmd_diff(cx: &CmdCx, fx: &UnboundedSender<UiEffect>) -> Result<String> {
    let run = |args: &'static [&'static str]| {
        let cwd = cx.cwd.clone();
        async move {
            let out = tokio::process::Command::new("git")
                .args(args)
                .current_dir(&cwd)
                .output()
                .await?;
            anyhow::Ok((
                out.status.success(),
                String::from_utf8_lossy(&out.stdout).to_string(),
            ))
        }
    };
    // HEAD form shows staged + unstaged; fall back for repos with no commits.
    let (ok, text) = run(&["diff", "HEAD"]).await?;
    let text = if ok { text } else { run(&["diff"]).await?.1 };
    if text.trim().is_empty() {
        let _ = fx.send(UiEffect::Out(Kind::Info, "working tree clean".into()));
        return Ok("no changes".into());
    }
    let lines = text.lines().count();
    let _ = fx.send(UiEffect::Diff(text));
    Ok(format!("diff: {lines} lines"))
}

async fn cmd_host(
    arg: &str,
    agent: &mut Agent,
    cx: &mut CmdCx,
    fx: &UnboundedSender<UiEffect>,
    cancel: &CancellationToken,
) -> Result<String> {
    if arg.is_empty() {
        let _ = fx.send(UiEffect::Out(
            Kind::Info,
            format!(
                "server: {}\nswitch with /host <url> — Ollama and OpenAI-compatible (vLLM, LM Studio, \
                 llama.cpp, …) servers are auto-detected",
                agent.client().base_url()
            ),
        ));
        return Ok("host shown".into());
    }
    // Autodetect the server type: probe the model list on both protocols,
    // trying first whichever the URL shape suggests (…/v1 = OpenAI-style).
    // Ad-hoc hosts get no API key — keyed endpoints belong in `providers`.
    let looks_openai = arg.trim_end_matches('/').ends_with("/v1") || arg.contains("/v1/");
    let candidates: Vec<(&str, Arc<dyn Provider>)> = if looks_openai {
        vec![
            ("openai-compatible", Arc::new(OpenAiClient::new(arg, None))),
            ("ollama", Arc::new(OllamaClient::new(arg))),
        ]
    } else {
        vec![
            ("ollama", Arc::new(OllamaClient::new(arg))),
            ("openai-compatible", Arc::new(OpenAiClient::new(arg, None))),
        ]
    };
    let mut errors: Vec<String> = vec![];
    for (kind, candidate) in candidates {
        let models = tokio::select! {
            biased;
            _ = cancel.cancelled() => bail!("cancelled"),
            r = candidate.tags() => r,
        };
        let models = match models {
            Ok(m) if !m.is_empty() => m,
            Ok(_) => {
                errors.push(format!(
                    "{kind} at {}: reachable but lists no models",
                    candidate.base_url()
                ));
                continue;
            }
            Err(e) => {
                errors.push(format!("{kind} at {}: {e:#}", candidate.base_url()));
                continue;
            }
        };
        let url = candidate.base_url().to_string();
        let has_model = models.iter().any(|m| m.name == agent.cfg.model);
        agent.set_client(candidate);
        // Keep the default host in sync so a later bare `/model <name>`
        // rebuilds against this server with the right protocol —
        // build_provider routes …/v1 hosts through the OpenAI client.
        cx.host = url.clone();
        // And the UI's copy, so /restart relaunches against this server.
        let _ = fx.send(UiEffect::Host(url.clone()));
        let mut msg = format!("switched to {url} ({kind}, {} model(s))", models.len());
        if !has_model {
            msg.push_str(&format!(
                "\n! current model '{}' not found there — pick one with /model",
                agent.cfg.model
            ));
        }
        let _ = fx.send(UiEffect::Out(
            if has_model { Kind::Info } else { Kind::Warn },
            msg,
        ));
        persist_default(cx, "host", serde_json::Value::String(url.clone()), fx);
        return Ok(format!("host: {url}"));
    }
    bail!(
        "no model server answered at {arg}:\n  {}",
        errors.join("\n  ")
    )
}

async fn cmd_think(arg: &str, agent: &mut Agent, fx: &UnboundedSender<UiEffect>) -> Result<String> {
    /// Render the (mode, effort) pair the way /think reports it.
    fn describe(cfg: &rift_core::AgentConfig) -> String {
        let mode = match cfg.think {
            None => "auto (server default)",
            Some(true) => "on",
            Some(false) => "off",
        };
        match &cfg.effort {
            Some(e) => format!("{mode}, effort {e}"),
            None => format!("{mode}, effort auto"),
        }
    }
    let state = match arg {
        "" => {
            let _ = fx.send(UiEffect::Out(
                Kind::Info,
                format!(
                    "thinking: {}\nset with /think on|off|auto or an effort level: /think {}\n\
                     (levels imply thinking on; servers with fewer grades map between them — \
                     DeepSeek treats low/medium as high and xhigh as max)",
                    describe(&agent.cfg),
                    rift_core::EFFORT_LEVELS.join("|"),
                ),
            ));
            return Ok(format!("thinking: {}", describe(&agent.cfg)));
        }
        "on" => {
            let show = agent.client().show(&agent.cfg.model).await?;
            if !show.supports("thinking") {
                bail!(
                    "model '{}' does not have the 'thinking' capability",
                    agent.cfg.model
                );
            }
            agent.cfg.think = Some(true);
            describe(&agent.cfg)
        }
        "off" => {
            agent.cfg.think = Some(false);
            agent.cfg.effort = None;
            describe(&agent.cfg)
        }
        "auto" => {
            let show = agent.client().show(&agent.cfg.model).await?;
            agent.cfg.think = if show.supports("thinking") {
                None
            } else {
                Some(false)
            };
            agent.cfg.effort = None;
            describe(&agent.cfg)
        }
        level if rift_core::EFFORT_LEVELS.contains(&level) => {
            let show = agent.client().show(&agent.cfg.model).await?;
            if !show.supports("thinking") {
                bail!(
                    "model '{}' does not have the 'thinking' capability",
                    agent.cfg.model
                );
            }
            agent.cfg.think = Some(true);
            agent.cfg.effort = Some(level.to_string());
            describe(&agent.cfg)
        }
        other => bail!(
            "unknown value '{other}' — use on, off, auto, or an effort level ({})",
            rift_core::EFFORT_LEVELS.join(", ")
        ),
    };
    let _ = fx.send(UiEffect::Out(Kind::Info, format!("thinking: {state}")));
    Ok(format!("thinking: {state}"))
}

fn cmd_export(agent: &Agent, cx: &CmdCx, fx: &UnboundedSender<UiEffect>) -> Result<String> {
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let path = cx.cwd.join(format!("rift-export-{stamp}.md"));
    let mut out = format!("# Rift transcript — {}\n", agent.cfg.model);
    for m in &agent.messages {
        match m.role {
            Role::System => {}
            Role::User => {
                if !compact::is_context_note(m) {
                    out.push_str(&format!(
                        "\n## User\n\n{}\n",
                        rift_core::user_sent_text(&m.content)
                    ));
                }
            }
            Role::Assistant => {
                if !m.content.is_empty() {
                    out.push_str(&format!("\n## Assistant\n\n{}\n", m.content));
                }
                for tc in &m.tool_calls {
                    out.push_str(&format!(
                        "\n> tool call: `{}` `{}`\n",
                        tc.function.name,
                        serde_json::to_string(&tc.function.arguments).unwrap_or_default()
                    ));
                }
            }
            Role::Tool => {
                let name = m.tool_name.as_deref().unwrap_or("?");
                let preview: String = m.content.chars().take(600).collect();
                out.push_str(&format!(
                    "\n> `{name}` returned:\n>\n> ```\n{}\n> ```\n",
                    preview.trim_end()
                ));
            }
        }
    }
    std::fs::write(&path, out).with_context(|| format!("writing {}", path.display()))?;
    let _ = fx.send(UiEffect::Out(
        Kind::Info,
        format!("exported to {}", path.display()),
    ));
    Ok(format!("exported {}", path.display()))
}

/// /share — the transcript as ONE self-contained HTML file: inline CSS, no
/// scripts, no external assets, nothing truncated. Made to be handed to a
/// teammate or `gh gist create`d as-is.
fn cmd_share(agent: &Agent, cx: &CmdCx, fx: &UnboundedSender<UiEffect>) -> Result<String> {
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let path = cx.cwd.join(format!("rift-share-{stamp}.html"));
    let html = render_share_html(&agent.cfg.model, &agent.messages);
    std::fs::write(&path, html).with_context(|| format!("writing {}", path.display()))?;
    let mut msg = format!("shared transcript → {}", path.display());
    // Never auto-upload — sharing a session is a deliberate act; just point
    // at the one-liner when gh is available.
    if gh_on_path() {
        msg.push_str(&format!(
            "\nupload it with: gh gist create {}",
            path.display()
        ));
    }
    let _ = fx.send(UiEffect::Out(Kind::Info, msg));
    Ok(format!("shared {}", path.display()))
}

/// True when the `gh` CLI is somewhere on PATH (checked without spawning).
fn gh_on_path() -> bool {
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    let exe = if cfg!(windows) { "gh.exe" } else { "gh" };
    std::env::split_paths(&paths).any(|dir| dir.join(exe).is_file())
}

/// Minimal escaping for text interpolated into HTML element bodies.
fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(c),
        }
    }
    out
}

/// The pure renderer behind /share (unit-tested below): user turns as
/// right-aligned bubbles, assistant prose on the left, thinking and tool
/// traffic collapsed into `<details>`. Same message walk as /export —
/// system prompt and hidden `[system]` context notes stay out — but
/// nothing is capped: this is an export, not a preview.
fn render_share_html(model: &str, messages: &[Message]) -> String {
    let turns = messages
        .iter()
        .filter(|m| m.role == Role::User && !compact::is_context_note(m))
        .count();
    let mut out = format!(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <title>rift transcript — {title}</title>\n\
         <style>\n{CSS}</style>\n</head>\n<body>\n<main>\n\
         <header><h1>rift transcript</h1>\
         <p class=\"meta\">{title} · {turns} user turn(s) · rift v{version}</p></header>\n",
        title = html_escape(model),
        version = env!("CARGO_PKG_VERSION"),
    );
    for m in messages {
        match m.role {
            Role::System => {}
            Role::User => {
                if !compact::is_context_note(m) {
                    out.push_str(&format!(
                        "<div class=\"user\">{}</div>\n",
                        html_escape(rift_core::user_sent_text(&m.content))
                    ));
                }
            }
            Role::Assistant => {
                if let Some(t) = &m.thinking {
                    if !t.trim().is_empty() {
                        out.push_str(&format!(
                            "<details class=\"thinking\"><summary>thinking</summary><pre>{}</pre></details>\n",
                            html_escape(t.trim())
                        ));
                    }
                }
                if !m.content.is_empty() {
                    out.push_str(&format!(
                        "<div class=\"assistant\">{}</div>\n",
                        html_escape(&m.content)
                    ));
                }
                for tc in &m.tool_calls {
                    let args =
                        serde_json::to_string_pretty(&tc.function.arguments).unwrap_or_default();
                    out.push_str(&format!(
                        "<details class=\"tool\"><summary>→ {}</summary><pre>{}</pre></details>\n",
                        html_escape(&tc.function.name),
                        html_escape(&args)
                    ));
                }
            }
            Role::Tool => {
                let name = m.tool_name.as_deref().unwrap_or("?");
                out.push_str(&format!(
                    "<details class=\"tool\"><summary>{} returned</summary><pre>{}</pre></details>\n",
                    html_escape(name),
                    html_escape(m.content.trim_end())
                ));
            }
        }
    }
    out.push_str("</main>\n</body>\n</html>\n");
    out
}

/// Inline stylesheet for /share. `pre-wrap` everywhere keeps code blocks
/// and long tool output readable without any client-side machinery.
const CSS: &str = "\
body{margin:0;background:#f6f7f9;color:#1c1e21;font:15px/1.55 system-ui,-apple-system,'Segoe UI',sans-serif}\n\
main{max-width:46rem;margin:0 auto;padding:2rem 1rem 4rem}\n\
header{margin-bottom:2rem;border-bottom:1px solid #d8dbe0;padding-bottom:1rem}\n\
h1{font-size:1.2rem;margin:0}\n\
.meta{color:#66707d;font-size:.85rem;margin:.25rem 0 0}\n\
.user{background:#2563eb;color:#fff;border-radius:14px 14px 4px 14px;padding:.6rem .9rem;\
margin:1.2rem 0 1.2rem auto;max-width:85%;width:fit-content;white-space:pre-wrap;overflow-wrap:anywhere}\n\
.assistant{margin:1rem 0;white-space:pre-wrap;overflow-wrap:anywhere}\n\
details{margin:.5rem 0;border:1px solid #d8dbe0;border-radius:8px;background:#fff}\n\
summary{cursor:pointer;padding:.4rem .7rem;font-size:.85rem;color:#55606d;\
font-family:ui-monospace,SFMono-Regular,Menlo,Consolas,monospace}\n\
details pre{margin:0;padding:.6rem .8rem;border-top:1px solid #e5e7eb;\
font:.8rem/1.5 ui-monospace,SFMono-Regular,Menlo,Consolas,monospace;\
white-space:pre-wrap;overflow-wrap:anywhere}\n\
.thinking summary{font-style:italic}\n";

#[cfg(test)]
mod share_tests {
    use super::*;
    use rift_ollama::{ToolCall, ToolCallFunction};

    #[tokio::test]
    async fn modulator_command_switches_and_saves() {
        let dir = std::env::temp_dir().join(format!("rift-cmd-modulator-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut agent = Agent::new(
            Arc::new(OllamaClient::new("http://unused:11434")),
            rift_core::AgentConfig::default(),
            rift_core::ToolRegistry::standard(),
            rift_core::ToolCtx::new(&dir),
            "system".into(),
        );
        let cx = CmdCx {
            store: SessionStore::at(dir.join("unused.json")),
            cwd: dir.clone(),
            mcp: vec![],
            config_path: None,
            host: "http://unused:11434".into(),
            providers: Default::default(),
            model_addr: "m".into(),
        };
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let run = |arg: &str, agent: &mut Agent| cmd_modulator(arg, agent, &cx, &tx);
        assert_eq!(run("", &mut agent).unwrap(), "modulator: on");
        assert_eq!(run("off", &mut agent).unwrap(), "modulator: off");
        assert!(!agent.cfg.modulator.enabled);
        assert!(!dir.join(".rift.json").exists());
        run("on", &mut agent).unwrap();
        run("review off --project", &mut agent).unwrap();
        assert!(agent.cfg.modulator.enabled && !agent.cfg.modulator.reviews());
        let saved = std::fs::read_to_string(dir.join(".rift.json")).unwrap();
        assert!(saved.contains("\"review\": false"), "{saved}");
        for bad in ["maybe", "review", "--save", "off --everywhere"] {
            assert!(run(bad, &mut agent).is_err(), "{bad}");
        }
        match rx.try_recv().unwrap() {
            UiEffect::Out(_, text) => assert!(text.contains("rust-check"), "{text}"),
            _ => panic!("expected the rule list"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn kimi_picker_preserves_provider_prefix() {
        use rift_ollama::test_support::{MockResponse, MockServer};
        let server = MockServer::start(vec![MockResponse::json(
            200,
            r#"{"data":[{"id":"kimi-for-coding"},{"id":"another-model"}]}"#,
        )])
        .await;
        let client = Arc::new(rift_openai::OpenAiClient::new(
            &server.base_url,
            Some("fake-key".into()),
        ));
        let mut agent = Agent::new(
            client,
            rift_core::AgentConfig {
                model: "kimi-for-coding".into(),
                ..Default::default()
            },
            rift_core::ToolRegistry::standard(),
            rift_core::ToolCtx::new("/tmp"),
            "system".into(),
        );
        let mut cx = CmdCx {
            store: SessionStore::at("/tmp/kimi-picker-unused.json".into()),
            cwd: "/tmp".into(),
            mcp: vec![],
            config_path: None,
            host: "http://unused:11434".into(),
            providers: Default::default(),
            model_addr: "kimi/kimi-for-coding".into(),
        };
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        cmd_model("", &mut agent, &mut cx, &tx).await.unwrap();
        match rx.try_recv().unwrap() {
            UiEffect::Picker { items, .. } => assert_eq!(
                items.iter().map(|i| i.value.as_str()).collect::<Vec<_>>(),
                vec!["kimi/kimi-for-coding", "kimi/another-model"]
            ),
            _ => panic!("expected model picker"),
        }
        assert_eq!(server.requests().await.len(), 1);
    }

    fn tool_call(name: &str, key: &str, value: &str) -> ToolCall {
        let mut arguments = serde_json::Map::new();
        arguments.insert(key.into(), serde_json::Value::String(value.into()));
        ToolCall {
            id: None,
            function: ToolCallFunction {
                index: None,
                name: name.into(),
                arguments,
            },
        }
    }

    #[test]
    fn escapes_html_metacharacters() {
        assert_eq!(
            html_escape("a < b && c > d"),
            "a &lt; b &amp;&amp; c &gt; d"
        );
        assert_eq!(html_escape("plain"), "plain");
    }

    #[test]
    fn renders_a_session_with_everything_escaped_and_collapsed() {
        let mut assistant = Message::user("");
        assistant.role = Role::Assistant;
        assistant.content = "use `Vec<T>` & friends".into();
        assistant.thinking = Some("what if x < 1?".into());
        assistant.tool_calls = vec![tool_call("read", "path", "src/<main>.rs")];
        let messages = vec![
            Message::system("<system prompt — never rendered>"),
            Message::user("fix a & b <script>alert(1)</script>"),
            assistant,
            Message::tool_result("read", "fn main() { if a < b && b > c {} }"),
            Message::user("[system] hidden resume brief"),
        ];
        let html = render_share_html("gemma4:26b", &messages);

        // Document shell: self-contained, styled inline, no scripts of ours.
        assert!(html.starts_with("<!doctype html>"));
        assert!(html.contains("<style>"));
        assert!(html.contains("rift transcript — gemma4:26b"));

        // Every content path is escaped — raw metacharacters never survive.
        assert!(html.contains("fix a &amp; b &lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(!html.contains("<script>"));
        assert!(html.contains("use `Vec&lt;T&gt;` &amp; friends"));
        assert!(html.contains("if a &lt; b &amp;&amp; b &gt; c"));
        assert!(html.contains("src/&lt;main&gt;.rs"));

        // Structure: user bubble, assistant prose, thinking + tool traffic
        // as collapsed details; system prompt and [system] notes stay out.
        assert!(html.contains(r#"<div class="user">fix a &amp;"#));
        assert!(html.contains(r#"<div class="assistant">"#));
        assert!(html.contains(
            r#"<details class="thinking"><summary>thinking</summary><pre>what if x &lt; 1?</pre>"#
        ));
        assert!(html.contains(r#"<details class="tool"><summary>→ read</summary>"#));
        assert!(html.contains(r#"<summary>read returned</summary>"#));
        assert!(!html.contains("system prompt — never rendered"));
        assert!(!html.contains("hidden resume brief"));
        assert!(html.contains("1 user turn(s)"));
    }

    #[test]
    fn share_ignores_compaction_summaries() {
        let messages = vec![
            Message::user("the real ask"),
            Message::user("[Earlier conversation was compacted. Summary:]\ncollapsed stuff"),
            Message::user("follow-up"),
        ];
        let html = render_share_html("m", &messages);
        assert!(html.contains("the real ask"));
        assert!(html.contains("follow-up"));
        assert!(
            !html.contains("collapsed stuff"),
            "summaries are not user speech"
        );
        assert!(html.contains("2 user turn(s)"));
    }

    #[test]
    fn share_caps_nothing() {
        // /export previews tool output at 600 chars; /share is an export and
        // must carry it whole.
        let big = "x".repeat(20_000);
        let messages = vec![Message::tool_result("bash", big.clone())];
        let html = render_share_html("m", &messages);
        assert!(html.contains(&big));
    }
}
