//! The agent loop: LLM call → tool calls → tool results → repeat until the
//! model answers in plain text.
//!
//! Hardening for local models (each addresses a documented failure mode of
//! Ollama-backed agents):
//! - explicit per-request `num_ctx` + truncation detection via prompt_eval_count
//! - fallback parser for tool calls emitted as plain JSON text in `content`
//! - alias resolution for hallucinated tool names (`read_file` → `read`)
//! - unknown tools / bad arguments are returned to the model as tool-result
//!   errors so it can self-correct, instead of crashing the turn
//! - doom-loop detection: an identical (name, args) call repeated 3× is
//!   refused with an error tool-result instead of being executed again

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use std::sync::Arc;

use anyhow::Result;
use rift_provider::{
    extract_textual_tool_calls, is_transport_error, ChatOptions, ChatRequest, Message, Provider,
    Role, StreamDelta,
};
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

use crate::compact;
use crate::modulator::{self, review, Finish, Modulator, ModulatorConfig};
use crate::persistent::{PersistentTurn, SLEEP};
use crate::tools::{PlanItem, ToolCtx, ToolRegistry};
use crate::trace::{FailureCounters, ToolTraceRecord, TraceWriter, TurnTrace};

/// Called with the full pre-compaction history just before summarization
/// replaces it — the frontends' "record the session before it changes" hook
/// (the TUI saves the complete conversation to disk here). Best-effort by
/// contract: a hook that fails must not abort the turn.
pub type PreCompactHook = Arc<dyn Fn(&[Message], &[PlanItem]) + Send + Sync>;

/// Recognized reasoning-effort levels, weakest to strongest. Providers pass
/// them through verbatim; servers with fewer grades map internally (DeepSeek:
/// low/medium→high, xhigh→max) or reject with a clear error.
pub const EFFORT_LEVELS: &[&str] = &["minimal", "low", "medium", "high", "xhigh", "max"];

#[derive(Debug, Clone)]
pub struct AgentConfig {
    pub model: String,
    pub num_ctx: u64,
    pub temperature: Option<f64>,
    pub max_iterations: usize,
    /// None = server default. Only set true after confirming the model has the
    /// "thinking" capability (otherwise Ollama returns a 400).
    pub think: Option<bool>,
    /// Reasoning effort ("low"/"medium"/"high"/"max"/…) for models that
    /// grade their thinking; None = server default. Implies thinking on.
    pub effort: Option<String>,
    /// The prompt is known to be a work item (headless --prompt, swarm
    /// candidates): a turn that ends without any tool use always gets the
    /// apply-your-changes nudge, regardless of phrasing.
    pub always_task: bool,
    /// Runtime rules, completion checks and isolated review; on by default.
    pub modulator: ModulatorConfig,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            model: "gemma4:26b".into(),
            num_ctx: 32_768,
            // Local models' server-default temperature (often 0.7-1.0) makes
            // tool-calling flaky: the same task alternates between a proper
            // agentic run and a chat-only answer. Pin low for reliability.
            temperature: Some(0.2),
            // Generous on purpose: fast models (DeepSeek-Flash style) take
            // many small tool steps, and the doom-loop/stuck guards end
            // genuinely wasted turns long before the cap — the cap only
            // throttles productive turns, which now wrap up gracefully.
            max_iterations: 40,
            think: None,
            effort: None,
            always_task: false,
            modulator: ModulatorConfig::default(),
        }
    }
}

/// How a turn ended — the trace's `outcome` string promoted to a type, so
/// frontends can act on it (e.g. auto-continue when work was left unfinished)
/// instead of matching on text.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TurnEnding {
    /// The model gave a final plain-text answer.
    #[default]
    Answered,
    /// Answered only under budget pressure: the wrap-up nudge fired and the
    /// last call had its tools stripped. The reply itself says what is left.
    Wrapped,
    /// The doom-loop/stuck guard ended the turn.
    Stuck,
    /// `max_iterations` exhausted without a final answer.
    MaxIterations,
    /// The user cancelled (Esc).
    Cancelled,
    /// The provider call failed; `run_turn` returned Err.
    Error,
    /// The turn ended with no answer at all — empty content and no tool
    /// calls (typically the model spent its whole output budget inside the
    /// thinking block). Nothing was delivered, so this counts as abnormal.
    Empty,
    /// Every compaction stage ran and the prompt still cannot fit `num_ctx`;
    /// the turn was stopped instead of sending a request the provider would
    /// reject as too long.
    Overflow,
}

impl TurnEnding {
    /// The trace's `outcome` value — exactly the strings emitted before this
    /// was a type, so existing traces stay comparable.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Answered => "answered",
            Self::Wrapped => "wrapped",
            Self::Stuck => "stuck",
            Self::MaxIterations => "max_iterations",
            Self::Cancelled => "cancelled",
            Self::Error => "error",
            Self::Empty => "empty",
            Self::Overflow => "overflow",
        }
    }

    /// The turn ended with the work plausibly unfinished, and not because
    /// the user asked it to stop.
    pub fn abnormal(self) -> bool {
        matches!(
            self,
            Self::Wrapped
                | Self::Stuck
                | Self::MaxIterations
                | Self::Error
                | Self::Empty
                | Self::Overflow
        )
    }
}

#[derive(Debug, Clone, Default)]
pub struct TurnStats {
    pub iterations: usize,
    /// The LAST call's prompt size — the context-window gauge.
    pub prompt_tokens: u64,
    /// Prompt tokens summed across every call this turn — what a metered
    /// provider actually bills for input (each iteration re-sends history).
    pub billed_prompt_tokens: u64,
    pub output_tokens: u64,
    pub duration_ms: u128,
    pub tokens_per_sec: f64,
    /// How often the hardening layer had to intervene this turn — the
    /// per-model failure signal traces and /stats aggregate.
    pub failures: FailureCounters,
    /// How this turn ended — set at every `run_turn` exit (and by frontends
    /// when they synthesize a Done for a turn that failed before it ran).
    pub ending: TurnEnding,
}

#[derive(Debug, Clone)]
pub enum AgentEvent {
    /// A new LLM call is starting (1-based iteration within the turn).
    Iteration(usize),
    Thinking(String),
    Content(String),
    ToolStart {
        name: String,
        args: String,
    },
    ToolResult {
        name: String,
        ok: bool,
        preview: String,
    },
    /// Informational note (compaction activity, budget state) — not a problem.
    Info(String),
    Warning(String),
    /// The model updated its task checklist (the `plan` tool).
    Plan(Vec<crate::tools::PlanItem>),
    /// A write/edit was applied: the file and a capped ± preview of the
    /// change, so frontends can render a red/green diff in the transcript.
    EditDiff {
        path: String,
        diff: Vec<String>,
    },
    /// A delegated sub-agent (the `task` tool) started. `tag` names its
    /// lane for frontends that group per-agent activity ("agent 1" for
    /// foreground fan-outs; background agents announce via TaskStarted and
    /// carry a "task #id" tag on their activity instead).
    SubAgentStarted {
        tag: String,
        model: String,
        label: String,
    },
    /// One preformatted line of a sub-agent's activity (tool calls,
    /// warnings) — content/thinking streams are not forwarded.
    SubAgentActivity {
        tag: String,
        text: String,
        warn: bool,
    },
    /// A sub-agent's turn ended; its report goes to the parent agent (or
    /// the task output buffer), not through this event.
    SubAgentFinished {
        tag: String,
        steps: usize,
    },
    /// A background task (bash run_in_background / background sub-agent)
    /// started. Flows through the session-wide notify channel, so it can
    /// arrive outside any turn.
    TaskStarted {
        id: u64,
        label: String,
    },
    /// A background task finished on its own (kills are silent). `preview`
    /// is the output tail (shell) or final report (agent), capped ~1KB.
    TaskFinished {
        id: u64,
        label: String,
        ok: bool,
        preview: String,
    },
    /// Messages the user typed while the turn was running were handed to
    /// the model at a tool-call boundary (see InputQueue). `raw` is what
    /// the user typed for each delivered entry, oldest first.
    QueuedDelivered {
        raw: Vec<String>,
    },
    /// Turn finished (success or abort); always the final event of a turn.
    Done(TurnStats),
    /// Context-window occupancy: estimated tokens the conversation holds
    /// vs the working num_ctx — the frontends' context gauge. Emitted by
    /// the agent-owning task after every turn/command (post-compaction),
    /// once at startup so resumed sessions show their fill level, and by
    /// the agent itself right after a mid-turn compaction, so the gauge
    /// drops then instead of at the next turn end.
    Context {
        used: u64,
        limit: u64,
    },
}

/// One message the user typed while a turn was running.
#[derive(Clone, Debug, Default)]
pub struct QueuedInput {
    /// What the model receives (@-mentions expanded).
    pub text: String,
    /// What the user typed — echoed when delivered, restored on Esc.
    pub raw: String,
    /// Images attached to this message (data URLs); they travel with it.
    pub images: Vec<String>,
}

/// Messages the user sends while a turn is running. The frontend pushes;
/// the agent drains the queue at the next tool-call boundary and hands the
/// messages to the model mid-turn. Whatever is still queued when the turn
/// ends is the frontend's to send as the next turn (drain it after Done).
#[derive(Clone, Default)]
pub struct InputQueue(Arc<std::sync::Mutex<Vec<QueuedInput>>>);

impl InputQueue {
    pub fn push(&self, input: QueuedInput) {
        if let Ok(mut q) = self.0.lock() {
            q.push(input);
        }
    }

    pub fn take_all(&self) -> Vec<QueuedInput> {
        self.0
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default()
    }

    pub fn len(&self) -> usize {
        self.0.lock().map(|q| q.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Prefix of the user-role message a batch of queued input becomes mid-turn.
const QUEUED_NOTE: &str =
    "[the user sent this while you were working — take it into account now; it may \
                           redirect, refine, or add to the current task]";

/// Prefix of the note an Esc-cancelled turn adds to the next user message.
const ESC_NOTE: &str = "[note: the user pressed Esc";

/// The user-role message a batch of queued input becomes mid-turn.
fn queued_message(queued: &[QueuedInput]) -> Message {
    let texts: Vec<&str> = queued.iter().map(|q| q.text.as_str()).collect();
    let mut msg = Message::user(format!("{QUEUED_NOTE}\n\n{}", texts.join("\n\n")));
    msg.images = queued
        .iter()
        .flat_map(|q| q.images.iter().cloned())
        .collect();
    msg
}

/// A stored user message without the bookkeeping note the agent prefixed
/// (Esc interrupt, mid-turn delivery) — the text the user actually sent,
/// for resumed transcripts and exports.
pub fn user_sent_text(content: &str) -> &str {
    if let Some(rest) = content.strip_prefix(QUEUED_NOTE) {
        return rest.trim_start_matches('\n');
    }
    match content.strip_prefix(ESC_NOTE) {
        Some(rest) => rest
            .split_once("]\n\n")
            .map(|(_, real)| real)
            .unwrap_or(content),
        None => content,
    }
}

pub struct Agent {
    client: Arc<dyn Provider>,
    pub cfg: AgentConfig,
    registry: ToolRegistry,
    ctx: ToolCtx,
    pub messages: Vec<Message>,
    /// Running ratio of actual/estimated prompt tokens, fed back from
    /// `prompt_eval_count` so the chars/4 heuristic self-corrects per model.
    calibration: f64,
    /// Opt-in JSONL turn traces (`--trace`); None = no tracing.
    trace: Option<TraceWriter>,
    /// The previous turn was cancelled (Esc) mid-flight. The next turn's
    /// input gets a note saying so — otherwise the interrupted task is the
    /// last standing instruction in history and the model resumes it even
    /// when the user has moved on to something unrelated.
    interrupted: bool,
    /// Image attachments (data URLs) queued for the NEXT turn's user
    /// message — @-mentioned images and --attach files land here.
    pending_images: Vec<String>,
    /// Checkpoint per turn: (ctx turn number, message index of the turn's
    /// user message). /rewind pops these to restore files (via the edit
    /// journal) and truncate the conversation together.
    turn_marks: Vec<(u64, usize)>,
    /// Invoked with the full pre-compaction history just before summarization
    /// replaces it — the frontends' "save the session first" hook.
    pre_compact: Option<PreCompactHook>,
    /// Consecutive summarization failures. At [`compact::MAX_SUMMARY_FAILURES`]
    /// automatic compaction stops attempting summaries (earlier stages still
    /// run, so the budget stays enforced); a success or `/compact` resets it.
    compact_failures: u32,
    /// Mid-turn user input (see InputQueue); shared with the frontend.
    queue: InputQueue,
    pub(crate) modulator: Modulator,
}

impl Agent {
    pub fn new(
        client: Arc<dyn Provider>,
        cfg: AgentConfig,
        registry: ToolRegistry,
        ctx: ToolCtx,
        system_prompt: String,
    ) -> Self {
        Self {
            client,
            cfg,
            registry,
            ctx,
            messages: vec![Message::system(system_prompt)],
            calibration: 1.0,
            trace: None,
            interrupted: false,
            pending_images: vec![],
            turn_marks: vec![],
            pre_compact: None,
            compact_failures: 0,
            queue: InputQueue::default(),
            modulator: Modulator::default(),
        }
    }

    /// Install the pre-compaction hook (see [`PreCompactHook`]). Frontends
    /// with a changing save target (/save, /model) re-install it per turn.
    pub fn set_pre_compact_hook(&mut self, hook: Option<PreCompactHook>) {
        self.pre_compact = hook;
    }

    /// Tell the agent its history was just rebuilt by a successful
    /// summarization outside `enforce_budget` (the `/compact` command).
    /// Re-arms automatic summarization after a run of failures.
    pub fn note_compact_success(&mut self) {
        self.compact_failures = 0;
    }

    /// Handle for queueing user input while a turn runs (frontends clone
    /// it before the agent moves onto its task).
    pub fn input_queue(&self) -> InputQueue {
        self.queue.clone()
    }

    /// How many turns /rewind can currently reach back.
    pub fn rewindable_turns(&self) -> usize {
        self.turn_marks.len()
    }

    /// Rewind `n` turns: restore every file the write/edit tools touched in
    /// those turns (bash-made changes are outside the journal) and truncate
    /// the conversation to just before the first rewound turn. Returns the
    /// restored paths.
    pub fn rewind(&mut self, n: usize) -> Result<Vec<std::path::PathBuf>> {
        if n == 0 {
            anyhow::bail!("rewind how far? /rewind <n> with n >= 1");
        }
        if self.turn_marks.len() < n {
            anyhow::bail!(
                "only {} turn(s) are rewindable (checkpoints reach back at most 20 turns and don't survive compaction)",
                self.turn_marks.len()
            );
        }
        let (turn, msg_index) = self.turn_marks[self.turn_marks.len() - n];
        let restored = self.ctx.undo_to_turn(turn.saturating_sub(1))?;
        self.messages.truncate(msg_index.min(self.messages.len()));
        self.turn_marks.truncate(self.turn_marks.len() - n);
        self.interrupted = false;
        Ok(restored)
    }

    /// Drop the rewind checkpoints. Any rebuild of `messages` (compaction,
    /// /compact) invalidates their absolute indices, so callers doing one
    /// must call this — stale marks would make /rewind truncate the wrong
    /// point in history.
    pub fn clear_turn_marks(&mut self) {
        self.turn_marks.clear();
    }

    /// Queue image attachments (data URLs) for the next turn's user message.
    /// The turn consumes them whether or not the model has vision — a
    /// text-only model simply never sees them (Ollama ignores the field;
    /// OpenAI-style servers reject with a clear error the user can act on).
    pub fn attach_images(&mut self, images: Vec<String>) {
        self.pending_images.extend(images);
    }

    pub fn set_trace(&mut self, trace: Option<TraceWriter>) {
        self.trace = trace;
    }

    pub fn client(&self) -> &Arc<dyn Provider> {
        &self.client
    }

    /// Swap the backing provider (e.g. the `/host` command).
    pub fn set_client(&mut self, client: Arc<dyn Provider>) {
        self.client = client;
    }

    /// Register a tool mid-session (e.g. an MCP server trusted via `/mcp
    /// trust`); tool defs are rebuilt per request, so it's usable immediately.
    pub fn register_tool(&mut self, tool: Box<dyn crate::tools::Tool>) {
        self.registry.register(tool);
    }

    pub fn registry(&self) -> &ToolRegistry {
        &self.registry
    }

    pub fn ctx(&self) -> &ToolCtx {
        &self.ctx
    }

    /// Current actual/estimated prompt-token ratio of the estimator.
    pub fn calibration(&self) -> f64 {
        self.calibration
    }

    /// Estimated tokens the conversation currently occupies, and the
    /// working context window — the context gauge. Same calibrated
    /// estimator budget enforcement uses (system prompt + history + tool
    /// schemas), so the number tracks what the next request will send.
    pub fn context_usage(&self) -> (u64, u64) {
        let overhead = compact::estimate_tokens(
            &serde_json::to_string(&self.registry.tool_defs()).unwrap_or_default(),
        );
        let used = compact::estimate_prompt_tokens(&self.messages, overhead, self.calibration);
        (used, self.cfg.num_ctx)
    }

    /// After a successful summarization, re-read the files the agent was
    /// working on (captured before the rebuild) and insert their current
    /// contents right behind the summary message. Returns the new prompt
    /// estimate — unchanged when nothing readable was found or when the note
    /// would push the prompt back over the compaction line.
    fn reattach_files_in_play(
        &mut self,
        targets: &[String],
        est: u64,
        tx: &UnboundedSender<AgentEvent>,
    ) -> u64 {
        let budget = compact::attachment_budget_chars(self.cfg.num_ctx);
        let allowed = |p: &std::path::Path| self.ctx.check_read_allowed("read", p).is_ok();
        let Some(msg) = compact::post_compact_attachments(&self.ctx.cwd, targets, budget, &allowed)
        else {
            return est;
        };
        let attach_tok = compact::estimate_tokens(&msg.content);
        let with = est.saturating_add(attach_tok);
        let fits = !compact::compact_due(with, self.cfg.num_ctx)
            && with.saturating_add(compact::SAFETY_MARGIN) <= self.cfg.num_ctx;
        if !fits {
            return est;
        }
        let Some(at) = self
            .messages
            .iter()
            .position(|m| m.role == Role::User && m.content.starts_with(compact::SUMMARY_PREFIX))
        else {
            return est;
        };
        let files = msg.content.matches("\n### ").count();
        self.messages.insert(at + 1, msg);
        let _ = tx.send(AgentEvent::Info(format!(
            "compaction re-attached {files} file(s) in play (~{attach_tok} tok)"
        )));
        with
    }

    /// Enforce the context budget before a request. Stage 0 drops the
    /// reasoning of finished rounds (never sent anyway); stage 1 prunes old
    /// tool outputs; stage 2 (LLM summarization) collapses old history
    /// entirely; stage 3 elides this turn's own finished-round outputs when
    /// even the summary left the prompt over the line. Returns false when the
    /// prompt still cannot fit `num_ctx` after every stage — the caller must
    /// not send the request (the provider would reject it as too long).
    async fn enforce_budget(
        &mut self,
        tools_overhead: u64,
        tx: &UnboundedSender<AgentEvent>,
        counters: &mut FailureCounters,
    ) -> bool {
        // Reasoning floods are the usual mid-turn blow-up (thousands of
        // tokens per round, all re-sent with every request).
        compact::prune_stale_thinking(&mut self.messages);

        let est = compact::estimate_prompt_tokens(&self.messages, tools_overhead, self.calibration);
        if !compact::compact_due(est, self.cfg.num_ctx) {
            return true;
        }
        let touched = compact::prune_old_turns(&mut self.messages);
        let est2 =
            compact::estimate_prompt_tokens(&self.messages, tools_overhead, self.calibration);
        if touched > 0 {
            counters.compact_prunes += 1;
            let _ = tx.send(AgentEvent::Info(format!(
                "context ~{}% full (~{est}/{} tok) — pruned {touched} old output(s), now ~{est2} tok",
                compact::usage_pct(est, self.cfg.num_ctx),
                self.cfg.num_ctx
            )));
        }
        if !compact::compact_due(est2, self.cfg.num_ctx) {
            // Pruning alone brought it back under the line — show the drop.
            let _ = tx.send(AgentEvent::Context {
                used: est2,
                limit: self.cfg.num_ctx,
            });
            return true;
        }
        let plan = self.ctx.plan_snapshot();
        let mut summarized = false;
        let mut attach_targets: Vec<String> = Vec::new();
        if self.compact_failures >= compact::MAX_SUMMARY_FAILURES {
            let _ = tx.send(AgentEvent::Warning(format!(
                "summarization paused after {} consecutive failures — continuing on pruned history \
                 (/compact retries it)",
                self.compact_failures
            )));
        } else {
            let _ = tx.send(AgentEvent::Info(format!(
                "context ~{}% full (~{est2}/{} tok) — compacting: summarizing earlier conversation…",
                compact::usage_pct(est2, self.cfg.num_ctx),
                self.cfg.num_ctx
            )));
            // The full pre-compaction history goes to disk before it is
            // replaced: whatever the summary drops must still exist somewhere
            // if this process dies right after.
            if let Some(hook) = self.pre_compact.clone() {
                hook(&self.messages, &plan);
            }
            let outcome = compact::summarize_history(
                &*self.client,
                &self.cfg.model,
                self.cfg.num_ctx,
                &self.messages,
                &plan,
            )
            .await;
            match outcome {
                Ok(rebuilt) => {
                    // Captured before the rebuild: it reads the head that the
                    // summary message is about to replace.
                    attach_targets = compact::attachment_targets(&self.messages);
                    self.messages = rebuilt;
                    // Summarization rebuilds history — message indices in the
                    // rewind checkpoints no longer point anywhere meaningful.
                    self.clear_turn_marks();
                    self.compact_failures = 0;
                    counters.compact_summaries += 1;
                    summarized = true;
                }
                Err(e) => {
                    self.compact_failures += 1;
                    let _ = tx.send(AgentEvent::Warning(format!(
                        "summarization failed ({e}); continuing pruned ({}/{})",
                        self.compact_failures,
                        compact::MAX_SUMMARY_FAILURES
                    )));
                }
            }
        }
        // The rebuild keeps the current turn verbatim — if that alone keeps
        // the prompt over the line, the turn's earlier tool outputs are the
        // only bulk left to give back.
        let mut est3 =
            compact::estimate_prompt_tokens(&self.messages, tools_overhead, self.calibration);
        if compact::compact_due(est3, self.cfg.num_ctx) {
            let elided = compact::prune_current_turn_outputs(&mut self.messages);
            if elided > 0 {
                counters.compact_prunes += 1;
                let before = est3;
                est3 = compact::estimate_prompt_tokens(
                    &self.messages,
                    tools_overhead,
                    self.calibration,
                );
                let _ = tx.send(AgentEvent::Info(format!(
                    "context ~{}% full even after compacting — elided {elided} output(s) of earlier rounds in this turn, now ~{est3} tok",
                    compact::usage_pct(before, self.cfg.num_ctx)
                )));
            }
        }
        // The summary erased the tool results that held the files in play;
        // put their current contents back so the model neither re-reads them
        // blind nor works from a stale paraphrase. The gate refuses the note
        // if it would push the prompt back over the line it just dropped
        // below.
        est3 = self.reattach_files_in_play(&attach_targets, est3, tx);
        let how = if summarized {
            "history summarized"
        } else {
            "running on pruned history"
        };
        let _ = tx.send(AgentEvent::Info(format!(
            "compacted: {how} — now ~{est3} tok ({}% of num_ctx)",
            compact::usage_pct(est3, self.cfg.num_ctx)
        )));
        // The gauge drops now, not at the next turn end.
        let _ = tx.send(AgentEvent::Context {
            used: est3,
            limit: self.cfg.num_ctx,
        });
        // A prompt can survive every stage still over the window (one huge
        // turn the rebuild keeps verbatim; a giant paste). Sending it would
        // only earn a provider-side rejection — stop the turn instead; the
        // next message resumes with a summarized context.
        if est3.saturating_add(compact::SAFETY_MARGIN) > self.cfg.num_ctx {
            let _ = tx.send(AgentEvent::Warning(format!(
                "context is full (~{est3}/{} tok) even after compaction — stopping this turn; \
                 send any message (e.g. \"继续\") to resume with a summarized context",
                self.cfg.num_ctx
            )));
            return false;
        }
        true
    }

    /// Proactive compaction between turns: run the same budget enforcement
    /// the next LLM call would run, but now — during idle time while the
    /// user reads the reply — instead of mid-turn while they wait on it.
    /// The trigger is identical, so firing here means the mid-turn check
    /// finds the history already inside budget.
    pub async fn idle_compact(&mut self, tx: &UnboundedSender<AgentEvent>) {
        let tools = self.registry.tool_defs();
        let overhead = compact::estimate_tokens(&serde_json::to_string(&tools).unwrap_or_default());
        // Idle compaction is bookkeeping between turns; its compaction
        // counters aren't attributed to any turn's trace.
        let mut counters = FailureCounters::default();
        self.enforce_budget(overhead, tx, &mut counters).await;
    }

    /// Append this turn to the JSONL trace, if tracing is enabled. The
    /// outcome string comes from `stats.ending` — one source of truth for
    /// what happened, shared with the frontends. Trace failures never fail
    /// the turn — warn once and carry on.
    fn write_trace(
        &self,
        user_input: &str,
        stats: &TurnStats,
        tools: &[ToolTraceRecord],
        tx: &UnboundedSender<AgentEvent>,
    ) {
        let Some(writer) = &self.trace else { return };
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let rec = TurnTrace {
            ts,
            model: &self.cfg.model,
            provider: self.client.base_url(),
            num_ctx: self.cfg.num_ctx,
            prompt: preview(user_input, 240),
            outcome: stats.ending.as_str(),
            iterations: stats.iterations,
            prompt_tokens: stats.prompt_tokens,
            billed_prompt_tokens: stats.billed_prompt_tokens,
            output_tokens: stats.output_tokens,
            duration_ms: stats.duration_ms,
            tools,
            failures: &stats.failures,
        };
        if let Err(e) = writer.record(&rec) {
            let _ = tx.send(AgentEvent::Warning(format!("trace write failed: {e:#}")));
        }
    }

    /// The shared exit for an Esc-cancelled turn (mid-stream, mid-backoff, or
    /// between tool rounds): flag the interruption so the next prompt
    /// disowns this task, close the trace, and hand the stats to the
    /// frontend. Returns them for `run_turn` to pass on.
    fn finish_cancelled(
        &mut self,
        mut stats: TurnStats,
        start: Instant,
        user_input: &str,
        tool_records: &[ToolTraceRecord],
        tx: &UnboundedSender<AgentEvent>,
    ) -> TurnStats {
        self.interrupted = true;
        let _ = tx.send(AgentEvent::Warning("turn cancelled".into()));
        stats.duration_ms = start.elapsed().as_millis();
        stats.ending = TurnEnding::Cancelled;
        self.write_trace(user_input, &stats, tool_records, tx);
        let _ = tx.send(AgentEvent::Done(stats.clone()));
        stats
    }

    /// Have a fresh agent check the finished change, when one is due.
    /// Returns the message that sends the model back to work, if the
    /// reviewer found something.
    async fn independent_review(
        &mut self,
        tx: &UnboundedSender<AgentEvent>,
        cancel: &CancellationToken,
        stats: &mut TurnStats,
    ) -> Option<String> {
        let (change, checks) = self
            .modulator
            .review_due(
                &self.cfg.modulator,
                &self.ctx,
                &self.cfg.model,
                self.cfg.num_ctx,
            )
            .await?;
        let (client, cfg) = match modulator::reviewer(&self.ctx, &self.client, &self.cfg) {
            Ok(r) => r,
            Err(e) => {
                let _ = tx.send(AgentEvent::Warning(format!("review skipped: {e:#}")));
                return None;
            }
        };
        // "Now fix the second one" means nothing without what came before.
        let request = self.modulator.request();
        let earlier: Vec<String> = self
            .messages
            .iter()
            .filter(|m| m.role == Role::User && !compact::is_context_note(m))
            .map(|m| user_sent_text(&m.content))
            .filter(|t| !request.contains(t))
            .map(|t| preview(t, 600))
            .collect();
        let request = match earlier.len() {
            0 => request,
            n => format!(
                "{request}\n\n(Earlier in the conversation the user said: {})",
                earlier[n.saturating_sub(3)..].join(" / ")
            ),
        };
        let report = self
            .messages
            .last()
            .map(|m| m.content.clone())
            .unwrap_or_default();
        stats.failures.reviews += 1;
        let brief = review::Brief {
            request: &request,
            report: &report,
            checks: &checks,
            change: &change,
        };
        let outcome = review::run(
            client,
            cfg,
            self.ctx.clone(),
            brief,
            tx.clone(),
            cancel.clone(),
        )
        .await;
        stats.billed_prompt_tokens += outcome.stats.billed_prompt_tokens;
        stats.output_tokens += outcome.stats.output_tokens;
        let (note, message) = match outcome.verdict {
            review::Verdict::Pass => ("found nothing to fix", None),
            review::Verdict::NeedsFix => (
                "found problems; handing them back",
                Some(self.modulator.findings(&outcome.text)),
            ),
            review::Verdict::Inconclusive => ("gave no verdict; accepting the change", None),
        };
        if !cancel.is_cancelled() {
            let _ = tx.send(AgentEvent::Info(format!(
                "modulator: the independent review {note}"
            )));
        }
        message
    }

    /// Run one user turn. `cancel` aborts cleanly mid-stream or mid-tool:
    /// the in-flight LLM call is dropped (history stays at the last consistent
    /// point) and any pending tool calls get "cancelled" results so the
    /// message sequence remains valid for the next request.
    pub async fn run_turn(
        &mut self,
        user_input: &str,
        tx: &UnboundedSender<AgentEvent>,
        cancel: &CancellationToken,
    ) -> Result<TurnStats> {
        self.run_with_mode(user_input, tx, cancel, None).await
    }

    /// A persistent task has one checkpoint, cancellation scope, and Done
    /// event, including all waits, steering messages and verification.
    pub async fn run_with_mode(
        &mut self,
        user_input: &str,
        tx: &UnboundedSender<AgentEvent>,
        cancel: &CancellationToken,
        mode: Option<PersistentTurn>,
    ) -> Result<TurnStats> {
        let Some(turn) = mode else {
            return self.run_inner(user_input, tx, cancel, None).await;
        };
        let deadline = turn.deadline;
        let child = cancel.child_token();
        let run = self.run_inner(user_input, tx, &child, Some(turn));
        tokio::pin!(run);
        tokio::select! {
            result = &mut run => result,
            _ = tokio::time::sleep_until(deadline) => {
                let _ = tx.send(AgentEvent::Warning("Persistent mode reached its 24-hour limit".into()));
                child.cancel();
                // Let the loop pair outstanding tool calls before returning.
                run.await
            }
        }
    }

    async fn run_inner(
        &mut self,
        user_input: &str,
        tx: &UnboundedSender<AgentEvent>,
        cancel: &CancellationToken,
        mut mode: Option<PersistentTurn>,
    ) -> Result<TurnStats> {
        // After an Esc-cancelled turn, tell the model the interruption was
        // deliberate — the abandoned task must not be resumed on its own.
        let user_input: String = if std::mem::take(&mut self.interrupted) {
            format!(
                "{ESC_NOTE} to CANCEL your previous, incomplete turn. Treat that interrupted task as \
                 abandoned — do NOT resume it unless this message asks you to.]\n\n{user_input}"
            )
        } else {
            user_input.to_string()
        };
        let user_input = user_input.as_str();
        // Checkpoint BEFORE this turn's message lands: /rewind restores to
        // this index and the journal turn that begin_turn is about to open.
        let mark_index = self.messages.len();
        let mut user_msg = Message::user(user_input);
        user_msg.images = std::mem::take(&mut self.pending_images);
        self.messages.push(user_msg);
        self.ctx.begin_turn();
        self.modulator
            .begin_turn(user_sent_text(user_input), &self.ctx);
        self.turn_marks.push((self.ctx.current_turn(), mark_index));
        const REWIND_KEEP: usize = 20;
        if self.turn_marks.len() > REWIND_KEEP {
            let drop = self.turn_marks.len() - REWIND_KEEP;
            self.turn_marks.drain(..drop);
        }
        // Keep the sub-agent handle tracking the live provider/config, so
        // /model and /host switches carry over to delegated agents. Only
        // refreshes where a frontend installed one — child agents and swarm
        // candidates stay without (no nested delegation).
        self.ctx
            .refresh_subagent(self.client.clone(), self.cfg.clone());

        let mut tools = self.registry.tool_defs();
        let mut known = self.registry.names();
        let limit = mode
            .as_ref()
            .map_or(self.cfg.max_iterations, |turn| turn.limit);
        if mode.is_some() {
            tools.push(PersistentTurn::tool());
            known.push(SLEEP.into());
            let _ = tx.send(AgentEvent::Info(format!(
                "∞ Persistent · up to 24h or {limit} steps · may use more tokens"
            )));
        }
        let can_run = known.iter().any(|t| t == "bash");
        let can_mutate = can_run || known.iter().any(|t| t == "write" || t == "edit");
        let mut draft: Option<Message> = None;
        let start = Instant::now();
        let mut stats = TurnStats::default();
        let mut tool_records: Vec<ToolTraceRecord> = vec![];
        let mut repeat_counts: HashMap<String, u32> = HashMap::new();
        // Stuck-turn guard. `consecutive_fail` counts tool calls that failed
        // or were refused as repeats, with no success in between (reset to 0
        // on any success). It catches the general "stuck" pattern — both an
        // exact-repeat doom loop AND a model varying a broken command
        // slightly each time — which the identical-signature guard alone
        // misses. A small model that can't get a command right would
        // otherwise hammer it to `max_iterations` (25 wasted steps); this
        // nudges once to change tack, then ends the turn cleanly and early.
        let mut consecutive_fail = 0usize;
        let mut stuck_nudged = false;
        const STUCK_NUDGE_AT: usize = 4;
        const STUCK_STOP_AT: usize = 7;
        // Chat-only failure mode: small models sometimes "answer" a coding
        // task by pasting the fix into the reply without touching any file.
        // A variant seen in the first bench matrix (gemma4:26b): the model
        // explores (repo_map/read) but never edits — so the nudge keys on
        // mutating tool use, not any tool use.
        let mut used_tools = false;
        let mut used_mutating = false;
        let mut nudged_apply = false;
        let mut retried_greedy = false;
        let mut retried_empty = false;
        let mut temp_override: Option<f64> = None;
        // Set after an empty reply: the model burned its whole output budget
        // inside thinking, so the rest of the turn runs with reasoning off.
        let mut think_off = false;
        // An explicit content request ("...in a code block", "do not use any
        // tools") disables the chat-only recovery machinery entirely — even
        // for headless work items, an answer in chat IS the deliverable.
        let mut chat_output = prompt_wants_chat_output(user_input);
        let mut actionable_prompt =
            !chat_output && (self.cfg.always_task || prompt_looks_actionable(user_input));

        let tools_overhead =
            compact::estimate_tokens(&serde_json::to_string(&tools).unwrap_or_default());

        // Iteration-budget wrap-up: a turn that would burn the whole budget
        // used to die with "no final answer" — every bit of the turn's work
        // discarded. Instead, warn the model two rounds out, then strip the
        // tools from the last call so the reply must be text: a model that
        // takes many small steps (DeepSeek-Flash style) ends with a usable
        // answer or a handoff summary instead of nothing. Tiny budgets skip
        // the machinery — with 1-4 rounds total, every round is precious.
        let budget_wrap = limit >= 5;
        let last_tool_round = if budget_wrap { limit - 1 } else { limit };
        let mut wrap_up_nudged = false;

        // Mid-turn checklist re-injection: fire after this many tool rounds
        // without a plan call of the model's own (a plan call resets it).
        const PLAN_PING_EVERY: usize = 3;
        let mut plan_ping_in = PLAN_PING_EVERY;

        'turn: for iteration in 1..=limit {
            if let Some(turn) = &mut mode {
                if turn.has_input() {
                    draft = None;
                    let from = self.messages.len();
                    turn.apply_input(&mut self.messages);
                    for m in &self.messages[from..] {
                        self.modulator.user_said(&m.content);
                    }
                }
            }
            stats.iterations = iteration;
            let _ = tx.send(AgentEvent::Iteration(iteration));

            let final_iteration = budget_wrap && iteration == limit;
            if budget_wrap && !wrap_up_nudged && iteration >= limit - 1 {
                wrap_up_nudged = true;
                stats.failures.wrap_ups += 1;
                let _ = tx.send(AgentEvent::Info(format!(
                    "iteration budget nearly used ({iteration}/{limit}); asking the model to wrap up"
                )));
                self.messages.push(Message::user(
                    "[system] You are nearly out of tool-call rounds for this turn. Finish NOW: \
                     make at most one more essential tool call, then give your final answer in \
                     plain text. If the task is unfinished, state exactly what you completed, \
                     what remains, and where you left off — the user can send 'continue' to \
                     resume from there.",
                ));
            }

            // The compactor protects everything after the last user
            // message. Give a long single turn a safe cut between batches
            // of tool calls so that the active turn can also be summarized.
            let mut overhead = tools_overhead;
            if mode.is_some() {
                overhead += 256;
                if let Some(candidate) = &draft {
                    overhead += compact::estimate_tokens(&candidate.content);
                }
                if self.messages.last().is_some_and(|m| m.role == Role::Tool)
                    && compact::estimate_prompt_tokens(&self.messages, overhead, self.calibration)
                        > compact::usable_budget(self.cfg.num_ctx)
                {
                    self.messages.push(Message::user(
                        "[system] Continue the same task after compaction. Honor the latest user \
                         feedback and stopping conditions. Recheck the latest tool result if needed.",
                    ));
                }
            }
            let budget_ok = tokio::select! {
                _ = cancel.cancelled() => true,
                ok = self.enforce_budget(overhead, tx, &mut stats.failures) => ok,
            };
            if !budget_ok {
                // Every compaction stage ran and the prompt still would not
                // fit the window (the warning already told the user why).
                stats.duration_ms = start.elapsed().as_millis();
                stats.ending = TurnEnding::Overflow;
                self.write_trace(user_input, &stats, &tool_records, tx);
                let _ = tx.send(AgentEvent::Done(stats.clone()));
                return Ok(stats);
            }

            // Old turns' reasoning isn't needed for continuity — strip it
            // from the request (not from stored history) to save context.
            let last_user = self
                .messages
                .iter()
                .rposition(|m| m.role == Role::User)
                .unwrap_or(0);
            let mut request_messages: Vec<Message> = self
                .messages
                .iter()
                .enumerate()
                .map(|(i, m)| {
                    if i < last_user && m.role == Role::Assistant && m.thinking.is_some() {
                        let mut m = m.clone();
                        m.thinking = None;
                        m
                    } else {
                        m.clone()
                    }
                })
                .collect();
            // Keep mode instructions and the provisional answer out of
            // saved history. Neither should affect later ordinary turns.
            // A review can itself discover more work and call tools.
            // In that case the next proposed answer gets a fresh review.
            let review = mode.is_some() && draft.is_none() && iteration < limit && !wrap_up_nudged;
            if let Some(turn) = &mode {
                if let Some(system) = request_messages
                    .first_mut()
                    .filter(|m| m.role == Role::System)
                {
                    turn.instructions(&mut system.content);
                }
                if let Some(candidate) = draft.take() {
                    request_messages.push(candidate);
                    request_messages.push(Message::user(
                        "[system] Review the draft above before sending it. Verify the work against the \
                         original request and later feedback. If changes were requested, check that you \
                         applied them, not just described them. If gaps remain, act on them now with tools. \
                         Otherwise give the complete final answer with evidence or explain the blocker. \
                         The user has not seen the draft.",
                    ));
                }
            }
            let unscaled_estimate =
                compact::estimate_prompt_tokens(&request_messages, tools_overhead, 1.0);

            let req = ChatRequest {
                model: self.cfg.model.clone(),
                messages: request_messages,
                // Final round: no tools, so the model can only answer in
                // text (providers omit an empty list from the request).
                tools: if final_iteration {
                    vec![]
                } else {
                    tools.clone()
                },
                stream: true,
                // An empty-reply retry runs with reasoning off: the model
                // just proved the thinking block will eat the whole output
                // budget. A set effort implies thinking on — drop it too.
                think: if think_off {
                    Some(false)
                } else {
                    self.cfg.think
                },
                effort: if think_off || mode.is_some() {
                    None
                } else {
                    self.cfg.effort.clone()
                },
                keep_alive: Some("10m".into()),
                options: Some(ChatOptions {
                    num_ctx: Some(self.cfg.num_ctx),
                    temperature: temp_override.or(self.cfg.temperature),
                    num_predict: None,
                }),
            };

            // A transport drop (a NAT reaping the connection during the
            // silent prefill, a flaky VPN) usually lands before a single
            // delta reached the UI. At that point nothing has been rendered
            // and no assistant message has entered the history — the request
            // is safe to replay, and doing so beats failing the turn. Once
            // content or thinking has streamed, a replay would double-render
            // the partial reply, so it is never retried then.
            const STREAM_ATTEMPTS: u32 = 3;
            const STREAM_RETRY_DELAY_MS: u64 = 1000;
            let mut attempt = 1u32;
            let outcome = loop {
                let streamed = Arc::new(AtomicBool::new(false));
                let tx2 = tx.clone();
                let streamed2 = streamed.clone();
                let mut on_delta = move |delta| {
                    let _ = match delta {
                        StreamDelta::Thinking(t) => {
                            streamed2.store(true, Ordering::Relaxed);
                            tx2.send(AgentEvent::Thinking(t))
                        }
                        StreamDelta::Content(_) if review => {
                            streamed2.store(true, Ordering::Relaxed);
                            Ok(())
                        }
                        StreamDelta::Content(c) => {
                            streamed2.store(true, Ordering::Relaxed);
                            tx2.send(AgentEvent::Content(c))
                        }
                        StreamDelta::ToolCall(_) => Ok(()),
                    };
                };
                let stream_fut = self.client.chat_stream(&req, &mut on_delta);
                let result = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => None,
                    // Discard an obsolete inference before executing its tools.
                    // In-flight tools finish normally before accepting steering.
                    Some(()) = async {
                        mode.as_mut()?.receive().await;
                        Some(())
                    }, if iteration < limit => {
                        continue 'turn;
                    }
                    r = stream_fut => Some(r),
                };
                let Some(result) = result else {
                    return Ok(self.finish_cancelled(stats, start, user_input, &tool_records, tx));
                };
                match result {
                    Ok(o) => break o,
                    Err(e)
                        if attempt < STREAM_ATTEMPTS
                            && !streamed.load(Ordering::Relaxed)
                            && is_transport_error(&e) =>
                    {
                        attempt += 1;
                        stats.failures.transport_retries += 1;
                        let _ = tx.send(AgentEvent::Warning(format!(
                            "connection lost before any output — retrying ({attempt}/{STREAM_ATTEMPTS})…"
                        )));
                        let delay = Duration::from_millis(STREAM_RETRY_DELAY_MS << (attempt - 2));
                        let backoff = tokio::select! {
                            biased;
                            _ = cancel.cancelled() => false,
                            _ = tokio::time::sleep(delay) => true,
                        };
                        if !backoff {
                            return Ok(self.finish_cancelled(
                                stats,
                                start,
                                user_input,
                                &tool_records,
                                tx,
                            ));
                        }
                    }
                    Err(e) => {
                        stats.duration_ms = start.elapsed().as_millis();
                        stats.ending = TurnEnding::Error;
                        self.write_trace(user_input, &stats, &tool_records, tx);
                        return Err(e);
                    }
                }
            };

            stats.prompt_tokens = outcome.stats.prompt_eval_count;
            stats.billed_prompt_tokens += outcome.stats.prompt_eval_count;
            stats.output_tokens += outcome.stats.eval_count;
            stats.tokens_per_sec = outcome.stats.tokens_per_sec();

            // Feed the server's real count back into the estimator (EMA,
            // clamped so one weird call can't poison it).
            if outcome.stats.prompt_eval_count > 0 && unscaled_estimate > 0 {
                let ratio = outcome.stats.prompt_eval_count as f64 / unscaled_estimate as f64;
                self.calibration = (0.7 * self.calibration + 0.3 * ratio).clamp(0.5, 3.0);
            }

            if outcome.truncation_suspected {
                stats.failures.truncations += 1;
                let _ = tx.send(AgentEvent::Warning(format!(
                    "context overflow: prompt filled num_ctx={} and was likely front-truncated; results may be degraded",
                    self.cfg.num_ctx
                )));
            }

            let mut msg = outcome.message;
            let cleaned = strip_template_tokens(&msg.content);
            if cleaned != msg.content.trim() {
                stats.failures.template_strips += 1;
                let _ = tx.send(AgentEvent::Warning(
                    "stripped leaked template tokens from output".into(),
                ));
                msg.content = cleaned;
            }

            // Recover tool calls the model emitted as plain JSON text — but
            // not on the wrap-up round, where text IS the deliverable.
            if msg.tool_calls.is_empty() && !final_iteration {
                let recovered = extract_textual_tool_calls(&msg.content, &known);
                if !recovered.is_empty() {
                    stats.failures.textual_recoveries += 1;
                    let _ = tx.send(AgentEvent::Warning(
                        "model emitted a textual tool call; recovered it".into(),
                    ));
                    msg.tool_calls = recovered;
                    msg.content.clear();
                }
            }

            if review {
                if msg.tool_calls.is_empty() {
                    let _ = tx.send(AgentEvent::Info(
                        "∞ Checking the result against the request".into(),
                    ));
                    draft = Some(msg);
                    continue;
                } else if !msg.content.is_empty() {
                    let _ = tx.send(AgentEvent::Content(msg.content.clone()));
                }
            }

            // Providers may omit tool-call ids (Ollama always does). Synthesize
            // them before the message is stored so the id in history and the
            // tool_call_id on the result below always agree — strict
            // OpenAI-compatible servers reject histories where they don't.
            let msg_index = self.messages.len();
            for (i, call) in msg.tool_calls.iter_mut().enumerate() {
                if call.id.is_none() {
                    call.id = Some(format!("call_{msg_index}_{i}"));
                }
            }

            let tool_calls = msg.tool_calls.clone();
            let content_has_code = msg.content.contains("```");
            // A final message with neither text nor tool calls delivers
            // nothing — the model's output budget went into thinking. Flag it
            // so the turn is not mistaken for a clean answer.
            let empty_answer = msg.content.trim().is_empty();
            self.messages.push(msg);

            if tool_calls.is_empty() {
                // Nothing at all was delivered: no text, no tool call —
                // typically a reasoning model that spent the whole output
                // budget inside thinking (or was cut off before the answer).
                // Ask once more, with reasoning off so the budget goes to the
                // actual answer. Once only, and only while another round
                // remains: a model that repeats this has a real problem, and
                // the ending says so.
                if empty_answer && iteration < limit && !retried_empty {
                    retried_empty = true;
                    think_off = true;
                    stats.failures.empty_retries += 1;
                    let _ = tx.send(AgentEvent::Warning(
                        "the model's reply was empty — asking again with thinking off".into(),
                    ));
                    self.messages.push(Message::user(
                        "[system] Your previous reply was empty: no answer, no tool call — the \
                         whole output budget went into the thinking block. Answer now, in plain \
                         text: state the result or the next concrete step.",
                    ));
                    continue;
                }
                // The model finished without applying any change this turn
                // even though the prompt asked for one (or its reply contains
                // code) — either pure chat, or it explored with read-only
                // tools and then "fixed" the task in its reply. Nudge once to
                // apply for real.
                if mode.is_none()
                    && can_mutate
                    && !final_iteration
                    && !used_mutating
                    && !nudged_apply
                    && !chat_output
                    && (content_has_code || actionable_prompt)
                {
                    nudged_apply = true;
                    stats.failures.apply_nudges += 1;
                    let _ = tx.send(AgentEvent::Warning(
                        "model finished without modifying any files; nudging it to apply the change".into(),
                    ));
                    self.messages.push(Message::user(
                        "[system] You have not changed any project files this turn. \
                         If the request was to fix/implement something, apply it now using the edit/write \
                         tools and verify the result. If the user only wanted content or an explanation, \
                         reply that your previous answer stands — do not rewrite or shorten it.",
                    ));
                    continue;
                }
                // Known work item, still no tool use after the nudge: scrap
                // the chat-only attempt entirely and retry greedily — at
                // temperature 0 the model reliably follows the tool-calling
                // instructions. Headless/swarm only (no human to confuse).
                if mode.is_none()
                    && !final_iteration
                    && !used_tools
                    && !retried_greedy
                    && self.cfg.always_task
                    && !chat_output
                {
                    retried_greedy = true;
                    nudged_apply = false;
                    stats.failures.greedy_retries += 1;
                    temp_override = Some(0.0);
                    // Scrap this turn's messages. A start-of-turn index would
                    // be stale here — mid-turn compaction rebuilds the whole
                    // list — so cut after the turn's user message instead
                    // (compaction keeps it; fall back to the last user-role
                    // message if it was reworded away).
                    let cut = self
                        .messages
                        .iter()
                        .rposition(|m| m.role == Role::User && m.content == user_input)
                        .or_else(|| self.messages.iter().rposition(|m| m.role == Role::User))
                        .map(|i| i + 1)
                        .unwrap_or(self.messages.len());
                    self.messages.truncate(cut);
                    let _ = tx.send(AgentEvent::Warning(
                        "model never used tools on a work item; retrying the turn at temperature 0"
                            .into(),
                    ));
                    continue;
                }
                // The model considers itself done. Is the change checked, and
                // does it hold up to a fresh pair of eyes?
                if !empty_answer && self.cfg.modulator.enabled {
                    let may_hold = iteration < last_tool_round && !wrap_up_nudged;
                    let finish = self
                        .modulator
                        .at_finish(&self.cfg.modulator, &self.ctx, can_run, may_hold)
                        .await;
                    match finish {
                        Finish::Hold { note, message } => {
                            stats.failures.finish_holds += 1;
                            // Running the same check again is the point.
                            repeat_counts.retain(|sig, _| !is_bash(sig));
                            let _ = tx.send(AgentEvent::Info(note));
                            self.messages.push(Message::user(message));
                            continue;
                        }
                        Finish::Accept { warning } => {
                            // Leave rounds to act on what the review finds.
                            if may_hold && iteration + 3 <= last_tool_round {
                                let reviewed = tokio::select! {
                                    biased;
                                    // New instructions outrank the review.
                                    Some(()) = async {
                                        mode.as_mut()?.receive().await;
                                        Some(())
                                    } => continue,
                                    r = self.independent_review(tx, cancel, &mut stats) => r,
                                };
                                if cancel.is_cancelled() {
                                    return Ok(self.finish_cancelled(
                                        stats,
                                        start,
                                        user_input,
                                        &tool_records,
                                        tx,
                                    ));
                                }
                                if let Some(message) = reviewed {
                                    repeat_counts.retain(|sig, _| !is_bash(sig));
                                    self.messages.push(Message::user(message));
                                    continue;
                                }
                            }
                            if let Some(w) = warning {
                                let _ = tx.send(AgentEvent::Warning(w));
                            }
                        }
                    }
                }
                stats.duration_ms = start.elapsed().as_millis();
                // "wrapped" = answered under budget pressure (the wrap-up
                // nudge fired this turn) — a distinct ending, not a plain
                // answer: the reply itself says what is still unfinished.
                // An empty reply is no answer at all.
                stats.ending = if wrap_up_nudged {
                    TurnEnding::Wrapped
                } else if empty_answer {
                    TurnEnding::Empty
                } else {
                    TurnEnding::Answered
                };
                self.write_trace(user_input, &stats, &tool_records, tx);
                let _ = tx.send(AgentEvent::Done(stats.clone()));
                return Ok(stats);
            }
            used_tools = true;

            let mut plan_called_this_round = false;
            // Images the model asked for (a `read` of a picture). Handed over
            // after the whole round's tool results: OpenAI-compatible servers
            // accept images only on user messages, never tool messages, and
            // they must not split an assistant message's tool-result group.
            let mut image_notes: Vec<Message> = Vec::new();
            for call in tool_calls {
                let requested_name = call.function.name.clone();
                let canonical = self.registry.resolve_alias(&requested_name).to_string();
                if canonical != requested_name {
                    stats.failures.alias_hits += 1;
                }
                let args_json = serde_json::to_string(&call.function.arguments).unwrap_or_default();

                // Doom-loop guard.
                let signature = format!("{canonical}\u{0}{args_json}");
                let count = repeat_counts.entry(signature).or_insert(0);
                *count += 1;
                if *count >= 3 {
                    stats.failures.doom_loop_trips += 1;
                    consecutive_fail += 1;
                    tool_records.push(ToolTraceRecord {
                        name: canonical.clone(),
                        ok: false,
                        target: trace_target(&call.function.arguments),
                    });
                    // Warn once per signature — not on every repeat, which
                    // spammed the UI with identical lines when a model kept
                    // hammering the same call.
                    if *count == 3 {
                        let _ = tx.send(AgentEvent::Warning(format!(
                            "tool '{canonical}' called repeatedly with identical arguments; refusing the repeat"
                        )));
                    }
                    // Answer the call anyway: every id in the assistant's
                    // tool_calls must get a tool result or strict
                    // OpenAI-compatible servers reject the whole history.
                    let mut result_msg = Message::tool_result(
                        requested_name,
                        "ERROR: repeated identical tool call refused. You already ran this exact call \
                         and have its result. Take a different action or summarize what you have so far.",
                    );
                    result_msg.tool_call_id = call.id.clone();
                    self.messages.push(result_msg);
                    continue;
                }

                let _ = tx.send(AgentEvent::ToolStart {
                    name: canonical.clone(),
                    args: args_json,
                });

                let refusal = if cancel.is_cancelled() {
                    None
                } else {
                    self.modulator
                        .before_tool(
                            &self.cfg.modulator,
                            &self.ctx,
                            &canonical,
                            &call.function.arguments,
                        )
                        .await
                };
                let (ok, mut result) = match (self.registry.get(&canonical), mode.as_mut()) {
                    // Once cancelled, every remaining call gets a "cancelled"
                    // result so the assistant message's tool_calls all stay
                    // answered and the history remains valid.
                    _ if cancel.is_cancelled() => (false, "ERROR: cancelled by user".to_string()),
                    (_, Some(turn)) if turn.has_input() => (
                        false,
                        "Skipped because the user sent new instructions.".into(),
                    ),
                    (_, Some(turn)) if canonical == SLEEP => {
                        let seconds = call
                            .function
                            .arguments
                            .get("seconds")
                            .and_then(|v| v.as_u64());
                        let result = tokio::select! {
                            _ = cancel.cancelled() => (false, "ERROR: cancelled by user".into()),
                            result = turn.sleep(seconds) => result,
                        };
                        // A poll after waiting can legitimately repeat the
                        // same read or status check.
                        if result.0 {
                            repeat_counts.clear();
                        }
                        result
                    }
                    (Some(_), _) if refusal.is_some() => (false, refusal.unwrap_or_default()),
                    (Some(tool), _) => {
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => (false, "ERROR: cancelled by user".to_string()),
                            r = tool.execute_with_image(&call.function.arguments, &self.ctx) => match r {
                                Ok((out, image)) => {
                                    if let Some(url) = image {
                                        let mut note = Message::user("[system] User-approved image from the read tool.");
                                        note.images = vec![url];
                                        image_notes.push(note);
                                    }
                                    (true, out)
                                },
                                Err(e) => {
                                    stats.failures.tool_errors += 1;
                                    (false, format!("ERROR: {e:#}"))
                                }
                            },
                        }
                    }
                    (None, _) => {
                        stats.failures.unknown_tools += 1;
                        (
                            false,
                            format!(
                                "ERROR: unknown tool '{requested_name}'. Available tools: {}",
                                known.join(", ")
                            ),
                        )
                    }
                };
                tool_records.push(ToolTraceRecord {
                    name: canonical.clone(),
                    ok,
                    target: trace_target(&call.function.arguments),
                });

                // bash counts as mutating: a command can apply changes and we
                // can't tell a read-only one apart; erring this way only
                // suppresses a nudge, never fires a spurious one. Same logic
                // for agent: delegated sub-agents apply changes themselves.
                if ok && matches!(canonical.as_str(), "write" | "edit" | "bash" | "agent") {
                    used_mutating = true;
                }
                // Stuck-turn guard: a success clears the streak; a failure
                // extends it. Checked once per iteration below.
                if ok {
                    consecutive_fail = 0;
                } else {
                    consecutive_fail += 1;
                }

                if ok && matches!(canonical.as_str(), "write" | "edit") {
                    // The files changed, so running a check again is not a
                    // loop.
                    repeat_counts.retain(|sig, _| !is_bash(sig));
                }

                let _ = tx.send(AgentEvent::ToolResult {
                    name: canonical.clone(),
                    ok,
                    preview: tool_preview(&canonical, ok, &result),
                });
                if !cancel.is_cancelled() {
                    self.modulator
                        .after_tool(
                            &self.cfg.modulator,
                            &self.ctx,
                            &canonical,
                            &call.function.arguments,
                            ok,
                            &mut result,
                        )
                        .await;
                }
                if canonical == "plan" && ok {
                    plan_called_this_round = true;
                    let _ = tx.send(AgentEvent::Plan(self.ctx.plan_snapshot()));
                }
                if ok && matches!(canonical.as_str(), "write" | "edit") {
                    if let Some((path, diff)) = self.ctx.take_last_diff() {
                        if !diff.is_empty() {
                            let _ = tx.send(AgentEvent::EditDiff {
                                path: path.display().to_string(),
                                diff,
                            });
                        }
                    }
                }

                // Correlate by name (Ollama) and by id (OpenAI-compat): keep both
                // so the tool result round-trips whatever provider is in use.
                let mut result_msg = Message::tool_result(requested_name, result);
                result_msg.tool_call_id = call.id.clone();
                self.messages.push(result_msg);
            }
            self.messages.extend(image_notes);

            // Stuck-turn guard, evaluated once per iteration after its tool
            // calls. A hard cap ends the turn in a handful of steps instead
            // of grinding to max_iterations; a soft threshold first nudges
            // the model to change tack, which a capable model often acts on.
            if mode.as_ref().is_some_and(PersistentTurn::has_input) {
                consecutive_fail = 0;
            }
            if consecutive_fail >= STUCK_STOP_AT {
                stats.failures.doom_loop_trips += 1;
                let _ = tx.send(AgentEvent::Warning(format!(
                    "stopped: {consecutive_fail} tool calls in a row failed or repeated without progress — \
                     the model was stuck. Check the command/paths or rephrase the request."
                )));
                stats.duration_ms = start.elapsed().as_millis();
                stats.ending = TurnEnding::Stuck;
                self.write_trace(user_input, &stats, &tool_records, tx);
                let _ = tx.send(AgentEvent::Done(stats.clone()));
                return Ok(stats);
            }
            if consecutive_fail >= STUCK_NUDGE_AT && !stuck_nudged {
                stuck_nudged = true;
                self.messages.push(Message::user(
                    "[system] Several tool calls in a row have failed. Do NOT repeat the same call again. \
                     Either try a genuinely different approach (different tool, different command, or fix \
                     the exact error shown), or stop now and tell the user plainly what is blocking you and \
                     what you have learned so far.",
                ));
            }

            if cancel.is_cancelled() {
                return Ok(self.finish_cancelled(stats, start, user_input, &tool_records, tx));
            }

            // Long turns drift off their checklist (and a compaction erased
            // the plan tool's own output) — every few tool rounds, put the
            // open items back in front of the model. A plan call resets the
            // cadence: it just saw the list itself.
            if plan_called_this_round {
                plan_ping_in = PLAN_PING_EVERY;
            } else {
                plan_ping_in = plan_ping_in.saturating_sub(1);
                if plan_ping_in == 0 {
                    if let Some(note) = plan_reminder(&self.ctx.plan_snapshot()) {
                        self.messages.push(Message::user(note));
                        let _ = tx.send(AgentEvent::Info(
                            "re-injected the unfinished plan items".into(),
                        ));
                    }
                    plan_ping_in = PLAN_PING_EVERY;
                }
            }

            // Tool-call boundary: every call of this round has its result,
            // so a user message can follow without breaking the sequence.
            // Hand over what the user typed meanwhile — unless no round with
            // tools is left to act on it (the budget-wrap final round has
            // none); it then goes out as the next turn instead.
            if iteration < last_tool_round {
                let queued = self.queue.take_all();
                if !queued.is_empty() {
                    // The newest instruction decides how the reply should
                    // land: a redirect to real work re-arms the apply nudge,
                    // "just answer in chat" disarms it.
                    for q in &queued {
                        self.modulator.user_said(&q.text);
                        if prompt_wants_chat_output(&q.text) {
                            chat_output = true;
                            actionable_prompt = false;
                        } else if prompt_looks_actionable(&q.text) {
                            chat_output = false;
                            actionable_prompt = true;
                        }
                    }
                    // New direction from the user: the failure streak so far
                    // says nothing about the redirected work.
                    consecutive_fail = 0;
                    self.messages.push(queued_message(&queued));
                    let raw = queued.into_iter().map(|q| q.raw).collect();
                    let _ = tx.send(AgentEvent::QueuedDelivered { raw });
                }
            }
        }

        stats.duration_ms = start.elapsed().as_millis();
        let _ = tx.send(AgentEvent::Warning(format!(
            "stopped after {} iterations without a final answer",
            limit
        )));
        stats.ending = TurnEnding::MaxIterations;
        self.write_trace(user_input, &stats, &tool_records, tx);
        let _ = tx.send(AgentEvent::Done(stats.clone()));
        Ok(stats)
    }
}

/// Is this repeat-guard signature a shell command's?
fn is_bash(signature: &str) -> bool {
    signature.starts_with("bash\0")
}

/// Cap for the mid-turn plan reminder (chars) — it rides in every few tool
/// rounds, so it must stay small no matter how verbose the checklist is.
const PLAN_REMINDER_MAX_CHARS: usize = 800;

/// Mid-turn checklist re-injection: the plan's unfinished items rendered
/// compactly, or None when nothing is open (no plan, or all `[x]`). Long
/// turns drift off the checklist, and compaction erases the plan tool's own
/// output — this note puts the open items back in front of the model.
fn plan_reminder(plan: &[PlanItem]) -> Option<String> {
    let open: Vec<&PlanItem> = plan.iter().filter(|i| !i.done).collect();
    if open.is_empty() {
        return None;
    }
    let mut text = String::from(
        "[system] Checklist reminder — these plan items of yours are still open. Keep working \
         through them and mark each one done with the plan tool as you finish it:\n",
    );
    let mut shown = 0;
    for (i, item) in open.iter().enumerate() {
        let line = format!("- {}. {}\n", i + 1, item.text.trim());
        if text.chars().count() + line.chars().count() > PLAN_REMINDER_MAX_CHARS {
            break;
        }
        text.push_str(&line);
        shown += 1;
    }
    if shown == 0 {
        // A single giant item: clip it rather than dropping the reminder.
        let head: String = open[0]
            .text
            .trim()
            .chars()
            .take(PLAN_REMINDER_MAX_CHARS / 2)
            .collect();
        text.push_str(&format!("- 1. {head}…\n"));
    } else if shown < open.len() {
        text.push_str(&format!("… (+{} more open item(s))\n", open.len() - shown));
    }
    Some(text)
}

/// The file/pattern argument of a tool call, for traces — what retrieval
/// heuristics (repo-map ranking, hydration) are tuned against.
fn trace_target(args: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    for key in ["path", "pattern"] {
        if let Some(v) = args.get(key).and_then(|v| v.as_str()) {
            return Some(v.chars().take(200).collect());
        }
    }
    None
}

/// Did the user explicitly ask for the answer as chat content (a document,
/// a code block, no tools)? Suppresses the apply-nudge: "Write a markdown
/// cheatsheet, do not use any tools" must not get nudged into rewriting —
/// the nudged retry tends to drop the requested content entirely.
fn prompt_wants_chat_output(prompt: &str) -> bool {
    let p = prompt.to_lowercase();
    const OPT_OUT: &[&str] = &[
        "do not use any tools",
        "don't use any tools",
        "do not use tools",
        "don't use tools",
        "without using tools",
        "no tools",
        "in a code block",
        "in the chat",
        "in your reply",
    ];
    OPT_OUT.iter().any(|s| p.contains(s))
}

/// Does the user's prompt ask for changes (vs. a question/explanation)?
/// Drives the no-tools nudge — imprecise on purpose; a false positive just
/// costs the model one short clarification round.
fn prompt_looks_actionable(prompt: &str) -> bool {
    if prompt_wants_chat_output(prompt) {
        return false;
    }
    let p = prompt.to_lowercase();
    const VERBS: &[&str] = &[
        "fix",
        "implement",
        "add ",
        "refactor",
        "rename",
        "create",
        "write ",
        "update",
        "change",
        "make ",
        "remove",
        "delete",
        "extend",
        "convert",
        "build ",
    ];
    VERBS.iter().any(|v| p.contains(v))
}

/// Weak models occasionally leak chat-template special tokens (e.g.
/// `<|tool_response>`, `<|eot_id|>`) into their text. Strip them.
fn strip_template_tokens(s: &str) -> String {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(r"<\|[^<>]{0,48}>").expect("static template-token regex")
    });
    re.replace_all(s, "").trim().to_string()
}

/// Activity-feed preview of a tool result. Bulky read-style outputs
/// summarize to counts (the model still gets the full text — this is only
/// what the frontends' activity logs show); bash shows its first output
/// line; errors and everything else show the raw head.
fn tool_preview(name: &str, ok: bool, result: &str) -> String {
    if !ok || result.trim().is_empty() || result.starts_with("no ") {
        return preview(result, 200);
    }
    match name {
        "read" | "outline" => format!("{} lines", result.lines().count()),
        "ls" => format!("{} entries", result.split_whitespace().count()),
        "grep" => format!("{} matching line(s)", result.lines().count()),
        "glob" => format!("{} file(s)", result.lines().count()),
        "bash" => {
            let mut lines = result.lines().filter(|l| !l.trim().is_empty());
            let first = lines.next().unwrap_or("(no output)");
            match lines.count() {
                0 => preview(first, 120),
                more => format!("{} (+{more} more lines)", preview(first, 120)),
            }
        }
        _ => preview(result, 200),
    }
}

fn preview(s: &str, max: usize) -> String {
    let s = s.trim();
    let mut end = max.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    if end < s.len() {
        format!("{}…", s[..end].replace('\n', " "))
    } else {
        s.replace('\n', " ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct StubProvider;
    #[async_trait::async_trait]
    impl Provider for StubProvider {
        fn base_url(&self) -> &str {
            "stub"
        }
        async fn tags(&self) -> Result<Vec<rift_provider::ModelEntry>> {
            Ok(vec![])
        }
        async fn show(&self, _m: &str) -> Result<rift_provider::ModelCapabilities> {
            Ok(rift_provider::ModelCapabilities::default())
        }
        async fn chat_stream(
            &self,
            _req: &ChatRequest,
            _on_delta: &mut (dyn FnMut(StreamDelta) + Send),
        ) -> Result<rift_provider::ChatOutcome> {
            anyhow::bail!("stub")
        }
    }

    #[test]
    fn rewind_truncates_messages_and_marks() {
        let mut agent = Agent::new(
            Arc::new(StubProvider),
            AgentConfig::default(),
            ToolRegistry::standard(),
            ToolCtx::new(std::env::temp_dir()),
            "system".into(),
        );
        // Simulate three completed turns the way run_turn records them.
        for i in 1..=3 {
            let mark_index = agent.messages.len();
            agent.messages.push(Message::user(format!("turn {i}")));
            agent.ctx.begin_turn();
            agent
                .turn_marks
                .push((agent.ctx.current_turn(), mark_index));
            agent.messages.push(Message {
                role: Role::Assistant,
                content: format!("reply {i}"),
                thinking: None,
                tool_calls: vec![],
                tool_name: None,
                tool_call_id: None,
                provider_data: None,
                images: vec![],
            });
        }
        assert_eq!(agent.rewindable_turns(), 3);
        assert_eq!(agent.messages.len(), 7); // system + 3×(user+assistant)

        // Rewind 2 turns: back to just after turn 1's exchange.
        agent.rewind(2).unwrap();
        assert_eq!(agent.messages.len(), 3);
        assert_eq!(agent.messages.last().unwrap().content, "reply 1");
        assert_eq!(agent.rewindable_turns(), 1);
        // Beyond the marks → a clear error, nothing changes.
        assert!(agent.rewind(5).is_err());
        assert_eq!(agent.messages.len(), 3);
    }

    /// Calls a (varying) tool while tools are offered; answers in text once
    /// the request arrives with none — the wrap-up round's shape.
    struct BusyProvider {
        calls: std::sync::atomic::AtomicUsize,
    }
    #[async_trait::async_trait]
    impl Provider for BusyProvider {
        fn base_url(&self) -> &str {
            "stub"
        }
        async fn tags(&self) -> Result<Vec<rift_provider::ModelEntry>> {
            Ok(vec![])
        }
        async fn show(&self, _m: &str) -> Result<rift_provider::ModelCapabilities> {
            Ok(rift_provider::ModelCapabilities::default())
        }
        async fn chat_stream(
            &self,
            req: &ChatRequest,
            _on_delta: &mut (dyn FnMut(StreamDelta) + Send),
        ) -> Result<rift_provider::ChatOutcome> {
            let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut message = Message {
                role: Role::Assistant,
                content: String::new(),
                thinking: None,
                tool_calls: vec![],
                tool_name: None,
                tool_call_id: None,
                provider_data: None,
                images: vec![],
            };
            if req.tools.is_empty() {
                message.content =
                    "wrap-up: listed the directory repeatedly; nothing remains".into();
            } else {
                let mut args = serde_json::Map::new();
                args.insert("path".into(), serde_json::Value::String(".".into()));
                // Varies per call so the doom-loop guard never trips.
                args.insert("nonce".into(), serde_json::Value::from(n as u64));
                message.tool_calls = vec![rift_provider::ToolCall {
                    id: Some(format!("c{n}")),
                    function: rift_provider::ToolCallFunction {
                        index: None,
                        name: "ls".into(),
                        arguments: args,
                    },
                }];
            }
            Ok(rift_provider::ChatOutcome {
                message,
                done_reason: None,
                stats: rift_provider::ChatStats::default(),
                truncation_suspected: false,
            })
        }
    }

    #[tokio::test]
    async fn budget_exhaustion_wraps_up_with_a_text_answer() {
        // A model that would happily call tools forever must end the turn
        // with a text answer, not "stopped without a final answer".
        let cfg = AgentConfig {
            max_iterations: 6,
            ..Default::default()
        };
        let mut agent = Agent::new(
            Arc::new(BusyProvider { calls: 0.into() }),
            cfg,
            ToolRegistry::standard(),
            ToolCtx::new(std::env::temp_dir()),
            "system".into(),
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let stats = agent
            .run_turn("poke around the directory", &tx, &cancel)
            .await
            .unwrap();

        assert_eq!(stats.iterations, 6, "must run to the budget, not past it");
        assert_eq!(stats.failures.wrap_ups, 1);
        assert_eq!(
            stats.ending,
            TurnEnding::Wrapped,
            "a wrap-up answer is a distinct ending"
        );
        // The wrap-up nudge landed in history before the final round…
        assert!(agent
            .messages
            .iter()
            .any(|m| m.role == Role::User && m.content.contains("nearly out of tool-call rounds")));
        // …and the turn ended with the model's text answer.
        let last = agent.messages.last().unwrap();
        assert_eq!(last.role, Role::Assistant);
        assert!(last.content.contains("wrap-up"));
        // The turn completed cleanly: a Done event, no budget-death warning.
        let mut saw_done = false;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                AgentEvent::Done(_) => saw_done = true,
                AgentEvent::Warning(w) => {
                    assert!(
                        !w.contains("without a final answer"),
                        "budget death still fired: {w}"
                    )
                }
                _ => {}
            }
        }
        assert!(saw_done);
    }

    /// Always asks for a tool that does not exist — every round fails, so the
    /// stuck guard (or the iteration cap) ends the turn.
    struct FailingToolProvider;
    #[async_trait::async_trait]
    impl Provider for FailingToolProvider {
        fn base_url(&self) -> &str {
            "stub"
        }
        async fn tags(&self) -> Result<Vec<rift_provider::ModelEntry>> {
            Ok(vec![])
        }
        async fn show(&self, _m: &str) -> Result<rift_provider::ModelCapabilities> {
            Ok(rift_provider::ModelCapabilities::default())
        }
        async fn chat_stream(
            &self,
            _req: &ChatRequest,
            _on_delta: &mut (dyn FnMut(StreamDelta) + Send),
        ) -> Result<rift_provider::ChatOutcome> {
            Ok(rift_provider::ChatOutcome {
                message: Message {
                    role: Role::Assistant,
                    content: String::new(),
                    thinking: None,
                    tool_calls: vec![rift_provider::ToolCall {
                        id: None,
                        function: rift_provider::ToolCallFunction {
                            index: None,
                            name: "no_such_tool".into(),
                            arguments: serde_json::Map::new(),
                        },
                    }],
                    tool_name: None,
                    tool_call_id: None,
                    provider_data: None,
                    images: vec![],
                },
                done_reason: None,
                stats: rift_provider::ChatStats::default(),
                truncation_suspected: false,
            })
        }
    }

    #[tokio::test]
    async fn stuck_and_iteration_death_report_distinct_endings() {
        // A model repeating a failing call trips the stuck guard: the ending
        // must say the turn died stuck, not "answered".
        let cfg = AgentConfig {
            max_iterations: 20,
            ..Default::default()
        };
        let mut agent = Agent::new(
            Arc::new(FailingToolProvider),
            cfg,
            ToolRegistry::standard(),
            ToolCtx::new(std::env::temp_dir()),
            "system".into(),
        );
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let stats = agent
            .run_turn("do the impossible", &tx, &cancel)
            .await
            .unwrap();
        assert_eq!(stats.ending, TurnEnding::Stuck);

        // Tiny budgets skip the wrap-up round entirely, so running out of
        // iterations is a death of its own kind.
        let cfg = AgentConfig {
            max_iterations: 3,
            ..Default::default()
        };
        let mut agent = Agent::new(
            Arc::new(FailingToolProvider),
            cfg,
            ToolRegistry::standard(),
            ToolCtx::new(std::env::temp_dir()),
            "system".into(),
        );
        let stats = agent
            .run_turn("do the impossible", &tx, &cancel)
            .await
            .unwrap();
        assert_eq!(stats.ending, TurnEnding::MaxIterations);
    }

    /// Answers every request with an empty message: thinking, no content, no
    /// tool calls — the "spent the whole output budget thinking" failure.
    struct EmptyReplyProvider;
    #[async_trait::async_trait]
    impl Provider for EmptyReplyProvider {
        fn base_url(&self) -> &str {
            "stub"
        }
        async fn tags(&self) -> Result<Vec<rift_provider::ModelEntry>> {
            Ok(vec![])
        }
        async fn show(&self, _m: &str) -> Result<rift_provider::ModelCapabilities> {
            Ok(rift_provider::ModelCapabilities::default())
        }
        async fn chat_stream(
            &self,
            _req: &ChatRequest,
            _on_delta: &mut (dyn FnMut(StreamDelta) + Send),
        ) -> Result<rift_provider::ChatOutcome> {
            Ok(rift_provider::ChatOutcome {
                message: Message {
                    role: Role::Assistant,
                    content: String::new(),
                    thinking: Some("pondering at length without ever answering".into()),
                    tool_calls: vec![],
                    tool_name: None,
                    tool_call_id: None,
                    provider_data: None,
                    images: vec![],
                },
                done_reason: None,
                stats: rift_provider::ChatStats::default(),
                truncation_suspected: false,
            })
        }
    }

    #[tokio::test]
    async fn an_empty_reply_is_not_a_clean_answer() {
        // A reply with no text and no tool calls delivered nothing — the
        // ending must say so instead of passing for "answered".
        let mut agent = Agent::new(
            Arc::new(EmptyReplyProvider),
            AgentConfig::default(),
            ToolRegistry::standard(),
            ToolCtx::new(std::env::temp_dir()),
            "system".into(),
        );
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let stats = agent.run_turn("what changed?", &tx, &cancel).await.unwrap();
        assert_eq!(stats.ending, TurnEnding::Empty);
        assert!(stats.ending.abnormal());
        // The one re-ask was spent; the second empty reply ends the turn.
        assert_eq!(stats.failures.empty_retries, 1);
    }

    /// What one request carried for reasoning, recorded per call.
    #[derive(Debug, PartialEq)]
    struct ThinkCall {
        think: Option<bool>,
        effort: Option<String>,
    }

    /// Replies empty (thinking-only) on the first call, then answers;
    /// records each request's think/effort so the retry's downgrade shows.
    struct EmptyThenAnswerProvider {
        calls: Arc<std::sync::Mutex<Vec<ThinkCall>>>,
    }
    #[async_trait::async_trait]
    impl Provider for EmptyThenAnswerProvider {
        fn base_url(&self) -> &str {
            "stub"
        }
        async fn tags(&self) -> Result<Vec<rift_provider::ModelEntry>> {
            Ok(vec![])
        }
        async fn show(&self, _m: &str) -> Result<rift_provider::ModelCapabilities> {
            Ok(rift_provider::ModelCapabilities::default())
        }
        async fn chat_stream(
            &self,
            req: &ChatRequest,
            _on_delta: &mut (dyn FnMut(StreamDelta) + Send),
        ) -> Result<rift_provider::ChatOutcome> {
            let empty = {
                let mut calls = self.calls.lock().unwrap();
                calls.push(ThinkCall {
                    think: req.think,
                    effort: req.effort.clone(),
                });
                calls.len() == 1
            };
            Ok(rift_provider::ChatOutcome {
                message: Message {
                    role: Role::Assistant,
                    content: if empty {
                        String::new()
                    } else {
                        "answer".into()
                    },
                    thinking: empty.then(|| "spent everything thinking".to_string()),
                    tool_calls: vec![],
                    tool_name: None,
                    tool_call_id: None,
                    provider_data: None,
                    images: vec![],
                },
                done_reason: None,
                stats: rift_provider::ChatStats::default(),
                truncation_suspected: false,
            })
        }
    }

    #[tokio::test]
    async fn an_empty_reply_is_retried_with_thinking_off() {
        let calls = Arc::new(std::sync::Mutex::new(vec![]));
        let cfg = AgentConfig {
            num_ctx: 8192,
            max_iterations: 3,
            think: Some(true),
            effort: Some("high".into()),
            ..Default::default()
        };
        let mut agent = Agent::new(
            Arc::new(EmptyThenAnswerProvider {
                calls: calls.clone(),
            }),
            cfg,
            ToolRegistry::standard(),
            ToolCtx::new(std::env::temp_dir()),
            "system".into(),
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        // Non-actionable, so no apply-nudge adds a round on top of the retry.
        let stats = agent.run_turn("hello there", &tx, &cancel).await.unwrap();
        assert_eq!(stats.ending, TurnEnding::Answered);
        assert_eq!(stats.failures.empty_retries, 1);
        {
            let calls = calls.lock().unwrap();
            assert_eq!(calls.len(), 2, "the empty reply must be re-asked");
            // The retry drops both the thinking toggle and the effort — a
            // set effort implies thinking on.
            assert_eq!(
                calls[0],
                ThinkCall {
                    think: Some(true),
                    effort: Some("high".into())
                }
            );
            assert_eq!(
                calls[1],
                ThinkCall {
                    think: Some(false),
                    effort: None
                }
            );
        }
        let mut warned = false;
        while let Ok(ev) = rx.try_recv() {
            if let AgentEvent::Warning(w) = ev {
                warned |= w.contains("reply was empty");
            }
        }
        assert!(warned, "the re-ask must be announced");
        // Alternation survives: user, empty assistant, nudge user, answer.
        let roles: Vec<Role> = agent.messages.iter().map(|m| m.role).collect();
        assert_eq!(
            roles,
            vec![
                Role::System,
                Role::User,
                Role::Assistant,
                Role::User,
                Role::Assistant
            ]
        );
    }

    /// Answers every request — the summarizer's and the turn's own — with the
    /// same plain text, so a turn ends after a single iteration.
    struct TextProvider;
    #[async_trait::async_trait]
    impl Provider for TextProvider {
        fn base_url(&self) -> &str {
            "stub"
        }
        async fn tags(&self) -> Result<Vec<rift_provider::ModelEntry>> {
            Ok(vec![])
        }
        async fn show(&self, _m: &str) -> Result<rift_provider::ModelCapabilities> {
            Ok(rift_provider::ModelCapabilities::default())
        }
        async fn chat_stream(
            &self,
            _req: &ChatRequest,
            _on_delta: &mut (dyn FnMut(StreamDelta) + Send),
        ) -> Result<rift_provider::ChatOutcome> {
            Ok(rift_provider::ChatOutcome {
                message: Message {
                    role: Role::Assistant,
                    content: "answer".into(),
                    thinking: None,
                    tool_calls: vec![],
                    tool_name: None,
                    tool_call_id: None,
                    provider_data: None,
                    images: vec![],
                },
                done_reason: None,
                stats: rift_provider::ChatStats::default(),
                truncation_suspected: false,
            })
        }
    }

    /// Make the next turn's own pre-flight estimate cross the 96% compaction
    /// line: the padding is sized from the agent's gauge itself, since the
    /// tool-schema overhead varies and a hard-coded filler would be brittle.
    fn pad_over_compact_line(agent: &mut Agent) {
        let target = agent.cfg.num_ctx * compact::COMPACT_AT_PCT / 100 + 1;
        let (used, _) = agent.context_usage();
        let chars = target.saturating_sub(used) as usize * 4 + 256;
        agent.messages.push(Message::user(format!(
            "padding to cross the compaction line\n{}",
            "z".repeat(chars)
        )));
    }

    #[tokio::test]
    async fn compaction_pins_the_original_task_and_drops_rewind_marks() {
        // 8192 tok: big enough that the fixed tool-schema overhead leaves a
        // workable window (at 2048 the schemas alone eat it and the turn
        // would bail out instead of running). The padding below puts the
        // first request over the line so the turn exercises the
        // summarization path.
        let cfg = AgentConfig {
            num_ctx: 8192,
            max_iterations: 3,
            ..Default::default()
        };
        let mut agent = Agent::new(
            Arc::new(TextProvider),
            cfg,
            ToolRegistry::standard(),
            ToolCtx::new(std::env::temp_dir()),
            "system".into(),
        );
        // A completed first turn — its prompt is the "original task" the
        // anchor must carry across the compaction.
        let mark_index = agent.messages.len();
        agent.messages.push(Message::user("renovate the README"));
        pad_over_compact_line(&mut agent);
        agent.ctx.begin_turn();
        agent
            .turn_marks
            .push((agent.ctx.current_turn(), mark_index));
        agent.messages.push(Message {
            role: Role::Assistant,
            content: "noted".into(),
            thinking: None,
            tool_calls: vec![],
            tool_name: None,
            tool_call_id: None,
            provider_data: None,
            images: vec![],
        });
        assert_eq!(agent.rewindable_turns(), 1);

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        agent
            .run_turn("now polish the changelog", &tx, &cancel)
            .await
            .unwrap();

        // The anchor pins the first user message verbatim — never the current
        // request, never a paraphrase.
        let anchor = agent
            .messages
            .iter()
            .find(|m| m.content.starts_with(compact::TASK_ANCHOR_PREFIX))
            .expect("compaction must pin the original task");
        assert!(anchor.content.contains("renovate the README"));
        assert!(!anchor.content.contains("polish the changelog"));
        // The visible summary replaced the old history…
        assert!(agent
            .messages
            .iter()
            .any(|m| m.content.starts_with(compact::SUMMARY_PREFIX)));
        // …the rebuild invalidated the rewind checkpoints…
        assert_eq!(agent.rewindable_turns(), 0);
        // …and the current turn survived verbatim, ending in the model's text.
        assert!(agent
            .messages
            .iter()
            .any(|m| m.role == Role::User && m.content == "now polish the changelog"));
        assert_eq!(agent.messages.last().unwrap().role, Role::Assistant);
    }

    #[tokio::test]
    async fn pre_compact_hook_sees_the_full_history_and_the_gauge_drops() {
        // A window big enough that one compaction brings the estimate back
        // under the line (with 2k windows the tool schemas alone can exceed
        // it, and every iteration would compact).
        let cfg = AgentConfig {
            num_ctx: 8192,
            max_iterations: 3,
            ..Default::default()
        };
        let mut agent = Agent::new(
            Arc::new(TextProvider),
            cfg,
            ToolRegistry::standard(),
            ToolCtx::new(std::env::temp_dir()),
            "system".into(),
        );
        agent.messages.push(Message::user("renovate the README"));
        pad_over_compact_line(&mut agent);
        let (before, _) = agent.context_usage();

        // The hook must fire with the pre-compaction history — the original
        // request still present, nothing summarized yet — so the frontend can
        // write the full session to disk before anything is dropped.
        let seen: Arc<std::sync::Mutex<Vec<Message>>> = Arc::new(std::sync::Mutex::new(vec![]));
        let sink = seen.clone();
        agent.set_pre_compact_hook(Some(Arc::new(move |msgs, plan| {
            assert!(plan.is_empty());
            *sink.lock().unwrap() = msgs.to_vec();
        })));

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let stats = agent
            .run_turn("polish the changelog", &tx, &cancel)
            .await
            .unwrap();
        assert_eq!(stats.failures.compact_summaries, 1);

        let hooked = seen.lock().unwrap().clone();
        assert!(
            hooked.iter().any(|m| m.content == "renovate the README"),
            "the hook must see the full history"
        );
        assert!(
            !hooked
                .iter()
                .any(|m| m.content.starts_with(compact::SUMMARY_PREFIX)),
            "nothing may be summarized when the hook fires"
        );
        // The compaction emits the post-compaction fill itself, so the
        // gauge drops immediately instead of at the next turn end.
        let mut last_ctx = None;
        while let Ok(ev) = rx.try_recv() {
            if let AgentEvent::Context { used, limit } = ev {
                last_ctx = Some((used, limit));
            }
        }
        let (used, limit) = last_ctx.expect("compaction must emit a Context event");
        assert_eq!(limit, 8192);
        assert!(
            used < before,
            "gauge must drop after compaction: {used} vs {before}"
        );
    }

    #[tokio::test]
    async fn compaction_reattaches_the_files_in_play() {
        // The summary erases the tool result that held the file's contents;
        // the rebuild must bring the current disk contents back so the model
        // does not have to rediscover them.
        let dir = std::env::temp_dir().join(format!("rift-reattach-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("notes.md"), "hello from disk").unwrap();

        let cfg = AgentConfig {
            num_ctx: 8192,
            max_iterations: 3,
            ..Default::default()
        };
        let mut agent = Agent::new(
            Arc::new(TextProvider),
            cfg,
            ToolRegistry::standard(),
            ToolCtx::new(dir.clone()),
            "system".into(),
        );
        agent.messages.push(Message::user("renovate the README"));
        let mut read_call = Message::user("");
        read_call.role = Role::Assistant;
        let mut args = serde_json::Map::new();
        args.insert("path".into(), serde_json::Value::String("notes.md".into()));
        read_call.tool_calls = vec![rift_provider::ToolCall {
            id: Some("c1".into()),
            function: rift_provider::ToolCallFunction {
                index: None,
                name: "read".into(),
                arguments: args,
            },
        }];
        agent.messages.push(read_call);
        agent
            .messages
            .push(Message::tool_result("read", "hello from disk"));
        pad_over_compact_line(&mut agent);

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let stats = agent
            .run_turn("polish the changelog", &tx, &cancel)
            .await
            .unwrap();
        assert_eq!(stats.failures.compact_summaries, 1);

        let attachment = agent
            .messages
            .iter()
            .find(|m| m.content.starts_with("[system] files in play"))
            .expect("compaction must re-attach the files in play");
        assert!(attachment.content.contains("### notes.md"));
        assert!(attachment.content.contains("hello from disk"));
        // It sits right behind the summary, before the current turn, so the
        // tool-call protocol of the live round is untouched.
        let summary_at = agent
            .messages
            .iter()
            .position(|m| m.content.starts_with(compact::SUMMARY_PREFIX))
            .unwrap();
        assert_eq!(agent.messages[summary_at + 1].content, attachment.content);

        let mut info = String::new();
        while let Ok(ev) = rx.try_recv() {
            if let AgentEvent::Info(s) = ev {
                info.push_str(&s);
                info.push('\n');
            }
        }
        assert!(info.contains("re-attached 1 file(s) in play"), "{info}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn summarizing_falls_back_to_eliding_this_turns_outputs() {
        let cfg = AgentConfig {
            num_ctx: 8192,
            ..Default::default()
        };
        let mut agent = Agent::new(
            Arc::new(TextProvider),
            cfg,
            ToolRegistry::standard(),
            ToolCtx::new(std::env::temp_dir()),
            "system".into(),
        );
        // Sizes are derived from the agent's own gauge — the tool-schema
        // overhead varies, a hard-coded filler would be brittle.
        let (base, _) = agent.context_usage();
        let line = 8192 * compact::COMPACT_AT_PCT / 100;
        let over = line.saturating_sub(base) as usize;
        assert!(over > 1500, "unexpectedly large fixed overhead: {base} tok");
        let asst = || {
            let mut m = Message::user("");
            m.role = Role::Assistant;
            m
        };
        // An old turn (summarizable head) plus a current turn whose own tool
        // outputs keep the rebuilt prompt over the line: after the summary
        // the current turn is all that is left.
        agent.messages.push(Message::user("old question"));
        agent
            .messages
            .push(Message::tool_result("read", "o".repeat(over * 2)));
        agent.messages.push(Message::user("current question"));
        for _ in 0..2 {
            agent.messages.push(asst());
            agent
                .messages
                .push(Message::tool_result("read", "f".repeat(over * 3)));
        }
        agent.messages.push(asst());
        agent
            .messages
            .push(Message::tool_result("read", "z".repeat(over * 2)));

        let overhead = compact::estimate_tokens(
            &serde_json::to_string(&agent.registry().tool_defs()).unwrap_or_default(),
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut counters = FailureCounters::default();
        assert!(agent.enforce_budget(overhead, &tx, &mut counters).await);
        assert_eq!(counters.compact_summaries, 1);
        // Stage 3 only: the previous turn sits inside prune's two-turn
        // protection, and the summary erases it anyway.
        assert_eq!(counters.compact_prunes, 1);
        let (used, limit) = agent.context_usage();
        assert!(
            !compact::compact_due(used, limit),
            "still over the line: {used}/{limit}"
        );
        // The in-flight round's data survives; the finished rounds' does not.
        assert_eq!(agent.messages.last().unwrap().content, "z".repeat(over * 2));
        assert_eq!(
            agent
                .messages
                .iter()
                .filter(|m| m.content.contains(compact::ELIDE_NOTE))
                .count(),
            2
        );
        let mut last_ctx = None;
        while let Ok(ev) = rx.try_recv() {
            if let AgentEvent::Context { used, limit } = ev {
                last_ctx = Some((used, limit));
            }
        }
        assert!(last_ctx.is_some_and(|(u, l)| u < l * compact::COMPACT_AT_PCT / 100));
    }

    /// Answers in plain text like [`TextProvider`], recording the tool count
    /// of every request it sees.
    struct RecordingProvider {
        calls: Arc<std::sync::Mutex<Vec<usize>>>,
    }
    #[async_trait::async_trait]
    impl Provider for RecordingProvider {
        fn base_url(&self) -> &str {
            "stub"
        }
        async fn tags(&self) -> Result<Vec<rift_provider::ModelEntry>> {
            Ok(vec![])
        }
        async fn show(&self, _m: &str) -> Result<rift_provider::ModelCapabilities> {
            Ok(rift_provider::ModelCapabilities::default())
        }
        async fn chat_stream(
            &self,
            req: &ChatRequest,
            _on_delta: &mut (dyn FnMut(StreamDelta) + Send),
        ) -> Result<rift_provider::ChatOutcome> {
            self.calls.lock().unwrap().push(req.tools.len());
            Ok(rift_provider::ChatOutcome {
                message: Message {
                    role: Role::Assistant,
                    content: "answer".into(),
                    thinking: None,
                    tool_calls: vec![],
                    tool_name: None,
                    tool_call_id: None,
                    provider_data: None,
                    images: vec![],
                },
                done_reason: None,
                stats: rift_provider::ChatStats::default(),
                truncation_suspected: false,
            })
        }
    }

    #[tokio::test]
    async fn an_unfittable_prompt_ends_the_turn_without_sending_it() {
        let cfg = AgentConfig {
            num_ctx: 4096,
            max_iterations: 2,
            ..Default::default()
        };
        let calls: Arc<std::sync::Mutex<Vec<usize>>> = Arc::new(std::sync::Mutex::new(vec![]));
        let mut agent = Agent::new(
            Arc::new(RecordingProvider {
                calls: calls.clone(),
            }),
            cfg,
            ToolRegistry::standard(),
            ToolCtx::new(std::env::temp_dir()),
            "system".into(),
        );
        // A paste far beyond the window: it IS the current turn, which every
        // rebuild keeps verbatim — no compaction stage can shrink it.
        let paste = "p".repeat(4096 * 6);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let stats = agent.run_turn(&paste, &tx, &cancel).await.unwrap();
        assert_eq!(stats.ending, TurnEnding::Overflow);
        // Only the summarizer call (no tools) went out — the turn's own
        // request was never sent to earn a provider-side rejection.
        assert_eq!(*calls.lock().unwrap(), vec![0]);
        let mut warned = false;
        while let Ok(ev) = rx.try_recv() {
            if let AgentEvent::Warning(w) = ev {
                warned |= w.contains("context is full");
            }
        }
        assert!(warned, "the stop must be explained");
    }

    /// Returns a summary cut off by the output limit until `broken` is
    /// cleared, then a good one.
    struct BreakableSummaryProvider {
        calls: Arc<std::sync::Mutex<u32>>,
        broken: Arc<std::sync::Mutex<bool>>,
    }
    #[async_trait::async_trait]
    impl Provider for BreakableSummaryProvider {
        fn base_url(&self) -> &str {
            "stub"
        }
        async fn tags(&self) -> Result<Vec<rift_provider::ModelEntry>> {
            Ok(vec![])
        }
        async fn show(&self, _m: &str) -> Result<rift_provider::ModelCapabilities> {
            Ok(rift_provider::ModelCapabilities::default())
        }
        async fn chat_stream(
            &self,
            _req: &ChatRequest,
            _on_delta: &mut (dyn FnMut(StreamDelta) + Send),
        ) -> Result<rift_provider::ChatOutcome> {
            *self.calls.lock().unwrap() += 1;
            let broken = *self.broken.lock().unwrap();
            let mut message = Message::user("");
            message.role = Role::Assistant;
            message.content = if broken {
                "half a summary".into()
            } else {
                "## Goal\nship it".into()
            };
            Ok(rift_provider::ChatOutcome {
                message,
                done_reason: broken.then(|| "length".to_string()),
                stats: rift_provider::ChatStats::default(),
                truncation_suspected: false,
            })
        }
    }

    #[tokio::test]
    async fn summarization_backs_off_after_repeated_failures() {
        let calls = Arc::new(std::sync::Mutex::new(0));
        let broken = Arc::new(std::sync::Mutex::new(true));
        let cfg = AgentConfig {
            num_ctx: 8192,
            max_iterations: 3,
            ..Default::default()
        };
        let mut agent = Agent::new(
            Arc::new(BreakableSummaryProvider {
                calls: calls.clone(),
                broken: broken.clone(),
            }),
            cfg,
            ToolRegistry::standard(),
            ToolCtx::new(std::env::temp_dir()),
            "system".into(),
        );
        let hooked = Arc::new(std::sync::Mutex::new(0));
        let seen = hooked.clone();
        agent.set_pre_compact_hook(Some(Arc::new(move |_, _| *seen.lock().unwrap() += 1)));
        agent.messages.push(Message::user("renovate the README"));
        pad_over_compact_line(&mut agent);

        let overhead = compact::estimate_tokens(
            &serde_json::to_string(&agent.registry().tool_defs()).unwrap_or_default(),
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        // Three failed attempts: each is counted, and the pre-compaction hook
        // still fires (the history is real; the summarizer is what fails).
        for i in 1..=compact::MAX_SUMMARY_FAILURES {
            let mut counters = FailureCounters::default();
            agent.enforce_budget(overhead, &tx, &mut counters).await;
            assert_eq!(agent.compact_failures, i);
            assert_eq!(counters.compact_summaries, 0);
        }
        assert_eq!(*calls.lock().unwrap(), compact::MAX_SUMMARY_FAILURES);
        assert_eq!(*hooked.lock().unwrap(), compact::MAX_SUMMARY_FAILURES);

        // Past the limit the breaker opens: no request, no hook, and a warning
        // saying why (a manual /compact re-arms it).
        let mut counters = FailureCounters::default();
        agent.enforce_budget(overhead, &tx, &mut counters).await;
        assert_eq!(*calls.lock().unwrap(), compact::MAX_SUMMARY_FAILURES);
        assert_eq!(*hooked.lock().unwrap(), compact::MAX_SUMMARY_FAILURES);
        let mut paused = false;
        while let Ok(ev) = rx.try_recv() {
            if let AgentEvent::Warning(w) = ev {
                paused |= w.contains("summarization paused");
            }
        }
        assert!(paused, "the skipped summarization must be explained");

        // A success re-arms automatic summarization.
        *broken.lock().unwrap() = false;
        agent.note_compact_success();
        let mut counters = FailureCounters::default();
        agent.enforce_budget(overhead, &tx, &mut counters).await;
        assert_eq!(*calls.lock().unwrap(), compact::MAX_SUMMARY_FAILURES + 1);
        assert_eq!(counters.compact_summaries, 1);
        assert_eq!(agent.compact_failures, 0);
        assert!(agent
            .messages
            .iter()
            .any(|m| m.content.starts_with(compact::SUMMARY_PREFIX)));
    }

    #[test]
    fn plan_reminder_lists_only_open_items() {
        assert_eq!(plan_reminder(&[]), None);
        let all_done = vec![PlanItem {
            text: "a".into(),
            done: true,
        }];
        assert_eq!(plan_reminder(&all_done), None);
        let mixed = vec![
            PlanItem {
                text: "finished step".into(),
                done: true,
            },
            PlanItem {
                text: "open step".into(),
                done: false,
            },
        ];
        let note = plan_reminder(&mixed).unwrap();
        assert!(note.starts_with("[system]"));
        assert!(note.contains("1. open step"), "{note}");
        assert!(!note.contains("finished step"), "{note}");
    }

    #[test]
    fn plan_reminder_stays_small_on_verbose_checklists() {
        let many: Vec<PlanItem> = (0..60)
            .map(|i| PlanItem {
                text: format!("item {i} {}", "x".repeat(60)),
                done: false,
            })
            .collect();
        let note = plan_reminder(&many).unwrap();
        assert!(
            note.chars().count() <= PLAN_REMINDER_MAX_CHARS + 100,
            "len {}",
            note.chars().count()
        );
        assert!(note.contains("more open item(s)"), "{note}");
        // A single giant item is clipped, not dropped.
        let giant = vec![PlanItem {
            text: "y".repeat(5000),
            done: false,
        }];
        let note = plan_reminder(&giant).unwrap();
        assert!(
            note.chars().count() < PLAN_REMINDER_MAX_CHARS,
            "len {}",
            note.chars().count()
        );
    }

    #[tokio::test]
    async fn unfinished_plan_items_are_reinjected_mid_turn() {
        let cfg = AgentConfig {
            max_iterations: 4,
            ..Default::default()
        };
        let mut agent = Agent::new(
            Arc::new(BusyProvider { calls: 0.into() }),
            cfg,
            ToolRegistry::standard(),
            ToolCtx::new(std::env::temp_dir()),
            "system".into(),
        );
        agent.ctx().set_plan(vec![
            PlanItem {
                text: "wire the widget".into(),
                done: true,
            },
            PlanItem {
                text: "polish the widget".into(),
                done: false,
            },
        ]);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        agent.run_turn("poke around", &tx, &cancel).await.unwrap();

        let notes: Vec<_> = agent
            .messages
            .iter()
            .filter(|m| m.content.starts_with("[system] Checklist reminder"))
            .collect();
        assert_eq!(
            notes.len(),
            1,
            "one reminder per quiet cadence in a 4-round turn"
        );
        assert!(notes[0].content.contains("polish the widget"));
        assert!(!notes[0].content.contains("wire the widget"));
        let mut announced = false;
        while let Ok(ev) = rx.try_recv() {
            if let AgentEvent::Info(s) = ev {
                announced |= s.contains("re-injected the unfinished plan items");
            }
        }
        assert!(announced, "the injection must be announced");
    }

    /// Calls the plan tool on its second round, then lists.
    struct PlanThenListProvider {
        calls: std::sync::atomic::AtomicUsize,
    }
    #[async_trait::async_trait]
    impl Provider for PlanThenListProvider {
        fn base_url(&self) -> &str {
            "stub"
        }
        async fn tags(&self) -> Result<Vec<rift_provider::ModelEntry>> {
            Ok(vec![])
        }
        async fn show(&self, _m: &str) -> Result<rift_provider::ModelCapabilities> {
            Ok(rift_provider::ModelCapabilities::default())
        }
        async fn chat_stream(
            &self,
            _req: &ChatRequest,
            _on_delta: &mut (dyn FnMut(StreamDelta) + Send),
        ) -> Result<rift_provider::ChatOutcome> {
            let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut message = Message::user("");
            message.role = Role::Assistant;
            let mut args = serde_json::Map::new();
            let name = if n == 1 {
                args.insert("set".into(), serde_json::json!(["alpha", "beta"]));
                "plan"
            } else {
                args.insert("path".into(), serde_json::Value::String(".".into()));
                args.insert("nonce".into(), serde_json::Value::from(n as u64));
                "ls"
            };
            message.tool_calls = vec![rift_provider::ToolCall {
                id: Some(format!("c{n}")),
                function: rift_provider::ToolCallFunction {
                    index: None,
                    name: name.into(),
                    arguments: args,
                },
            }];
            Ok(rift_provider::ChatOutcome {
                message,
                done_reason: None,
                stats: rift_provider::ChatStats::default(),
                truncation_suspected: false,
            })
        }
    }

    #[tokio::test]
    async fn a_plan_call_restarts_the_reminder_cadence() {
        let cfg = AgentConfig {
            max_iterations: 4,
            ..Default::default()
        };
        let mut agent = Agent::new(
            Arc::new(PlanThenListProvider { calls: 0.into() }),
            cfg,
            ToolRegistry::standard(),
            ToolCtx::new(std::env::temp_dir()),
            "system".into(),
        );
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        agent.run_turn("poke around", &tx, &cancel).await.unwrap();

        assert!(
            agent
                .messages
                .iter()
                .any(|m| m.content.contains("[ ] 1. alpha")),
            "the plan tool ran"
        );
        // Rounds 1 (quiet), 2 (plan call resets the countdown), 3, 4: the
        // cadence never reaches zero, so no reminder lands even though items
        // are open.
        assert!(
            !agent
                .messages
                .iter()
                .any(|m| m.content.starts_with("[system] Checklist reminder")),
            "the model's own plan call must restart the cadence"
        );
    }

    /// Fails its first `fail_times` calls on purpose: `transport` picks a
    /// reqwest-level error (replayable) vs. a plain API-style message (not),
    /// and `stream_first` emits a content delta before failing (the "output
    /// is already on screen" case).
    struct FlakyProvider {
        calls: Arc<std::sync::Mutex<u32>>,
        fail_times: u32,
        transport: bool,
        stream_first: bool,
    }
    #[async_trait::async_trait]
    impl Provider for FlakyProvider {
        fn base_url(&self) -> &str {
            "stub"
        }
        async fn tags(&self) -> Result<Vec<rift_provider::ModelEntry>> {
            Ok(vec![])
        }
        async fn show(&self, _m: &str) -> Result<rift_provider::ModelCapabilities> {
            Ok(rift_provider::ModelCapabilities::default())
        }
        async fn chat_stream(
            &self,
            _req: &ChatRequest,
            on_delta: &mut (dyn FnMut(StreamDelta) + Send),
        ) -> Result<rift_provider::ChatOutcome> {
            let n = {
                let mut n = self.calls.lock().unwrap();
                *n += 1;
                *n
            };
            if n <= self.fail_times {
                if self.stream_first {
                    on_delta(StreamDelta::Content("partial".into()));
                }
                if self.transport {
                    // A reqwest-level error with no network IO involved.
                    let http = reqwest::Client::new()
                        .get("not-a-url")
                        .send()
                        .await
                        .unwrap_err();
                    return Err(http.into());
                }
                anyhow::bail!("openai api error (400 Bad Request): nope");
            }
            Ok(rift_provider::ChatOutcome {
                message: Message {
                    role: Role::Assistant,
                    content: "answer".into(),
                    thinking: None,
                    tool_calls: vec![],
                    tool_name: None,
                    tool_call_id: None,
                    provider_data: None,
                    images: vec![],
                },
                done_reason: None,
                stats: rift_provider::ChatStats::default(),
                truncation_suspected: false,
            })
        }
    }

    #[tokio::test]
    async fn a_transport_drop_before_any_output_is_replayed() {
        let calls = Arc::new(std::sync::Mutex::new(0));
        let cfg = AgentConfig {
            num_ctx: 8192,
            max_iterations: 2,
            ..Default::default()
        };
        let mut agent = Agent::new(
            Arc::new(FlakyProvider {
                calls: calls.clone(),
                fail_times: 1,
                transport: true,
                stream_first: false,
            }),
            cfg,
            ToolRegistry::standard(),
            ToolCtx::new(std::env::temp_dir()),
            "system".into(),
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        // A non-actionable prompt, so no apply-nudge adds a second iteration.
        let stats = agent.run_turn("hello there", &tx, &cancel).await.unwrap();
        assert_eq!(stats.ending, TurnEnding::Answered);
        assert_eq!(stats.failures.transport_retries, 1);
        assert_eq!(
            *calls.lock().unwrap(),
            2,
            "the dropped request must be replayed"
        );
        let mut announced = false;
        while let Ok(ev) = rx.try_recv() {
            if let AgentEvent::Warning(w) = ev {
                announced |= w.contains("retrying (2/3)");
            }
        }
        assert!(announced, "the replay must be announced");
        // The replay is a resend, not a new turn: one user message, one reply.
        let users = agent
            .messages
            .iter()
            .filter(|m| m.role == Role::User)
            .count();
        let replies = agent
            .messages
            .iter()
            .filter(|m| m.role == Role::Assistant)
            .count();
        assert_eq!((users, replies), (1, 1));
    }

    #[tokio::test]
    async fn a_transport_drop_after_output_is_not_replayed() {
        let calls = Arc::new(std::sync::Mutex::new(0));
        let cfg = AgentConfig {
            num_ctx: 8192,
            max_iterations: 2,
            ..Default::default()
        };
        let mut agent = Agent::new(
            Arc::new(FlakyProvider {
                calls: calls.clone(),
                fail_times: 3,
                transport: true,
                stream_first: true,
            }),
            cfg,
            ToolRegistry::standard(),
            ToolCtx::new(std::env::temp_dir()),
            "system".into(),
        );
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let err = agent
            .run_turn("hello there", &tx, &cancel)
            .await
            .unwrap_err();
        assert!(is_transport_error(&err));
        // The partial reply is already on screen; a replay would double it.
        assert_eq!(*calls.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn an_api_rejection_is_not_replayed() {
        let calls = Arc::new(std::sync::Mutex::new(0));
        let cfg = AgentConfig {
            num_ctx: 8192,
            max_iterations: 2,
            ..Default::default()
        };
        let mut agent = Agent::new(
            Arc::new(FlakyProvider {
                calls: calls.clone(),
                fail_times: 5,
                transport: false,
                stream_first: false,
            }),
            cfg,
            ToolRegistry::standard(),
            ToolCtx::new(std::env::temp_dir()),
            "system".into(),
        );
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let err = agent
            .run_turn("hello there", &tx, &cancel)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("400 Bad Request"));
        assert_eq!(*calls.lock().unwrap(), 1, "API rejections are final");
    }

    #[test]
    fn content_requests_suppress_the_apply_nudge() {
        // Explicit chat-output requests must not count as actionable even
        // when they contain actionable verbs ("write").
        assert!(prompt_looks_actionable("Fix the bug in stats.py"));
        assert!(prompt_looks_actionable("write a helper and add tests"));
        assert!(!prompt_looks_actionable(
            "Write a markdown cheatsheet. Do not use any tools."
        ));
        assert!(!prompt_looks_actionable("Show the config in a code block"));
        assert!(prompt_wants_chat_output("reply in the chat, no tools"));
        assert!(!prompt_wants_chat_output("fix the tests"));
    }

    #[test]
    fn strips_leaked_template_tokens() {
        assert_eq!(strip_template_tokens("<|tool_response>"), "");
        assert_eq!(strip_template_tokens("done <|eot_id|> now"), "done  now");
        assert_eq!(
            strip_template_tokens("x < y and a |> b"),
            "x < y and a |> b"
        );
        assert_eq!(strip_template_tokens("plain answer"), "plain answer");
    }
    /// Calls `ls` for the first `tool_rounds` calls (while tools are
    /// offered), then answers. "Types" into the queue while call `typed_at`
    /// is in flight; records whether a later round saw the message.
    struct SteeredProvider {
        calls: std::sync::atomic::AtomicUsize,
        queue: InputQueue,
        typed_at: usize,
        tool_rounds: usize,
        saw_queued: std::sync::atomic::AtomicBool,
    }
    #[async_trait::async_trait]
    impl Provider for SteeredProvider {
        fn base_url(&self) -> &str {
            "stub"
        }
        async fn tags(&self) -> Result<Vec<rift_provider::ModelEntry>> {
            Ok(vec![])
        }
        async fn show(&self, _m: &str) -> Result<rift_provider::ModelCapabilities> {
            Ok(rift_provider::ModelCapabilities::default())
        }
        async fn chat_stream(
            &self,
            req: &ChatRequest,
            _on_delta: &mut (dyn FnMut(StreamDelta) + Send),
        ) -> Result<rift_provider::ChatOutcome> {
            let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == self.typed_at {
                self.queue.push(QueuedInput {
                    text: "also check the README".into(),
                    raw: "also check the README".into(),
                    images: vec![],
                });
            }
            let mut message = Message {
                role: Role::Assistant,
                content: String::new(),
                thinking: None,
                tool_calls: vec![],
                tool_name: None,
                tool_call_id: None,
                provider_data: None,
                images: vec![],
            };
            if n < self.tool_rounds && !req.tools.is_empty() {
                let mut args = serde_json::Map::new();
                args.insert("path".into(), serde_json::Value::String(".".into()));
                message.tool_calls = vec![rift_provider::ToolCall {
                    id: Some(format!("c{n}")),
                    function: rift_provider::ToolCallFunction {
                        index: None,
                        name: "ls".into(),
                        arguments: args,
                    },
                }];
            } else {
                message.content = "done".into();
            }
            if req
                .messages
                .iter()
                .any(|m| m.role == Role::User && m.content.contains("also check the README"))
            {
                self.saw_queued
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
            Ok(rift_provider::ChatOutcome {
                message,
                done_reason: None,
                stats: rift_provider::ChatStats::default(),
                truncation_suspected: false,
            })
        }
    }

    #[tokio::test]
    async fn queued_input_lands_at_the_next_tool_call_boundary() {
        let queue = InputQueue::default();
        let provider = Arc::new(SteeredProvider {
            calls: 0.into(),
            queue: queue.clone(),
            typed_at: 0,
            tool_rounds: 1,
            saw_queued: false.into(),
        });
        let mut agent = Agent::new(
            provider.clone(),
            AgentConfig::default(),
            ToolRegistry::standard(),
            ToolCtx::new(std::env::temp_dir()),
            "system".into(),
        );
        agent.queue = queue.clone();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        agent
            .run_turn("what files are here?", &tx, &CancellationToken::new())
            .await
            .unwrap();

        assert!(
            provider
                .saw_queued
                .load(std::sync::atomic::Ordering::SeqCst),
            "round 2 never saw the queued text"
        );
        assert!(queue.is_empty(), "delivered input must leave the queue");
        // It follows the tool result, so the call/result pairing stays intact.
        let i = agent
            .messages
            .iter()
            .position(|m| m.content.contains("also check the README"))
            .unwrap();
        assert_eq!(agent.messages[i - 1].role, Role::Tool);
        let mut delivered = 0;
        while let Ok(ev) = rx.try_recv() {
            if let AgentEvent::QueuedDelivered { raw } = ev {
                delivered += raw.len();
            }
        }
        assert_eq!(delivered, 1);
    }

    #[tokio::test]
    async fn input_queued_after_the_last_tool_call_is_left_for_the_next_turn() {
        // Typed while the final (text-only) round runs: no boundary follows,
        // so the frontend must find it still queued after Done.
        let queue = InputQueue::default();
        let provider = Arc::new(SteeredProvider {
            calls: 0.into(),
            queue: queue.clone(),
            typed_at: 1,
            tool_rounds: 1,
            saw_queued: false.into(),
        });
        let mut agent = Agent::new(
            provider,
            AgentConfig::default(),
            ToolRegistry::standard(),
            ToolCtx::new(std::env::temp_dir()),
            "system".into(),
        );
        agent.queue = queue.clone();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        agent
            .run_turn("what files are here?", &tx, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            queue
                .take_all()
                .into_iter()
                .map(|q| q.text)
                .collect::<Vec<_>>(),
            vec!["also check the README"]
        );
        assert!(!agent
            .messages
            .iter()
            .any(|m| m.content.contains("also check the README")));
    }

    #[tokio::test]
    async fn queued_input_skips_the_tool_less_final_round() {
        // Budget wrap: round 5 of 5 runs without tools, so input typed
        // during round 4 can't be acted on this turn — it must stay queued
        // for the next one instead of being swallowed.
        let queue = InputQueue::default();
        let provider = Arc::new(SteeredProvider {
            calls: 0.into(),
            queue: queue.clone(),
            typed_at: 3,
            tool_rounds: usize::MAX,
            saw_queued: false.into(),
        });
        let cfg = AgentConfig {
            max_iterations: 5,
            ..AgentConfig::default()
        };
        let mut agent = Agent::new(
            provider.clone(),
            cfg,
            ToolRegistry::standard(),
            ToolCtx::new(std::env::temp_dir()),
            "system".into(),
        );
        agent.queue = queue.clone();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        agent
            .run_turn("list the files a few times", &tx, &CancellationToken::new())
            .await
            .unwrap();
        assert!(!provider
            .saw_queued
            .load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(
            queue.len(),
            1,
            "input typed before the final round must be left for the next turn"
        );
    }

    #[test]
    fn user_sent_text_strips_bookkeeping_notes() {
        let queued = queued_message(&[
            QueuedInput {
                text: "also check the README".into(),
                raw: String::new(),
                images: vec![],
            },
            QueuedInput {
                text: "and the docs".into(),
                raw: String::new(),
                images: vec!["data:x".into()],
            },
        ]);
        assert_eq!(queued.images, vec!["data:x".to_string()]);
        assert_eq!(
            user_sent_text(&queued.content),
            "also check the README\n\nand the docs"
        );
        let esc = format!("{ESC_NOTE} to CANCEL your previous turn.]\n\nwhat is 2+2?");
        assert_eq!(user_sent_text(&esc), "what is 2+2?");
        assert_eq!(user_sent_text("plain"), "plain");
    }
}
