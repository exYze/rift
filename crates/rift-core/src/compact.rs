//! Compactor: keep the conversation inside the model's real context window.
//!
//! Local models silently degrade when the prompt overflows `num_ctx` (Ollama
//! front-truncates with no error), so the budget is enforced CLIENT-side,
//! before every request:
//!
//! 1. cheap estimate (chars/4), continuously calibrated against the server's
//!    actual `prompt_eval_count` from the previous call
//! 2. stage 1 — non-destructive-ish prune: elide bulky tool outputs and old
//!    thinking from everything except the last two user turns
//! 3. stage 2 — LLM summarization: collapse pruned history into a structured
//!    summary, keep the current turn verbatim
//!
//! The trigger is [`compact_due`] — 96% of num_ctx, the same arithmetic the
//! frontends' `ctx N%` gauge shows — checked at every iteration boundary, so
//! an over-line request is never sent.
//!
//! Summarization is lossy by nature, so stage 2 never lets it own everything:
//! the user's original request is pinned verbatim as a hidden "task anchor"
//! message (created once, reused by every later compaction) and the plan
//! checklist plus an exact file digest ride along in the summary message
//! itself — see `rebuild_after_summary`.

use std::path::Path;

use anyhow::Result;
use rift_provider::{ChatOptions, ChatRequest, Message, Provider, Role, StreamDelta};

use crate::tools::PlanItem;

/// Auto-compaction fires when the prompt estimate reaches this percentage of
/// num_ctx — the same line the frontends' `ctx N%` gauge displays.
pub const COMPACT_AT_PCT: u64 = 96;
/// Tokens reserved for the model's output within num_ctx.
pub const OUTPUT_RESERVE: u64 = 4096;
/// Safety margin for template overhead / estimator error.
pub const SAFETY_MARGIN: u64 = 1024;
/// Consecutive summarization failures after which automatic compaction stops
/// trying for the rest of the session. Pruning stages keep running, so the
/// budget is still enforced; a manual `/compact` forces a retry, and a
/// successful summary resets the count.
pub const MAX_SUMMARY_FAILURES: u32 = 3;
/// Don't bother eliding tool outputs smaller than this (chars).
const PRUNE_MIN_CHARS: usize = 800;
/// User turns (counted from the end) whose tool outputs are never pruned.
const PROTECTED_TURNS: usize = 2;

/// Headroom left for the model's own output — not a trigger line any more
/// (that is [`compact_due`]): this only caps the character budget of the
/// summarizer's own request.
pub fn usable_budget(num_ctx: u64) -> u64 {
    num_ctx.saturating_sub(OUTPUT_RESERVE + SAFETY_MARGIN)
}

/// Should compaction run at this fill level? Deliberately the same arithmetic
/// as the frontends' gauge (`used * 100 / num_ctx` vs 96) so what the user
/// sees and what triggers agree.
pub fn compact_due(used: u64, num_ctx: u64) -> bool {
    num_ctx > 0 && used.saturating_mul(100) >= COMPACT_AT_PCT.saturating_mul(num_ctx)
}

/// The fill percentage the frontends' `ctx N%` gauge displays — the same
/// arithmetic [`compact_due`] compares against.
pub fn usage_pct(used: u64, num_ctx: u64) -> u64 {
    if num_ctx == 0 {
        return 0;
    }
    used.saturating_mul(100) / num_ctx
}

/// The estimated-token count at which [`compact_due`] first trips — the exact
/// line, not a rounded display (the smallest `used` with `used * 100 >=
/// COMPACT_AT_PCT * num_ctx`).
pub fn compact_at(num_ctx: u64) -> u64 {
    num_ctx.saturating_mul(COMPACT_AT_PCT).div_ceil(100)
}

pub fn estimate_tokens(text: &str) -> u64 {
    (text.len() as u64) / 4 + 1
}

/// Rough prompt-token estimate for a request. `calibration` is the running
/// ratio of actual/estimated from previous calls (1.0 = trust the heuristic).
pub fn estimate_prompt_tokens(messages: &[Message], tools_overhead: u64, calibration: f64) -> u64 {
    let mut total = tools_overhead;
    for m in messages {
        total += estimate_tokens(&m.content) + 8;
        if let Some(t) = &m.thinking {
            total += estimate_tokens(t);
        }
        for tc in &m.tool_calls {
            total += estimate_tokens(&serde_json::to_string(&tc.function).unwrap_or_default());
        }
    }
    ((total as f64) * calibration).ceil() as u64
}

/// Index of the first message belonging to the last `PROTECTED_TURNS` user
/// turns (everything from there on is never pruned).
fn protected_start(messages: &[Message]) -> usize {
    let user_idxs: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| m.role == Role::User)
        .map(|(i, _)| i)
        .collect();
    if user_idxs.len() <= PROTECTED_TURNS {
        return 0;
    }
    user_idxs[user_idxs.len() - PROTECTED_TURNS]
}

/// Prefix of the elision note `prune_old_turns` splices into old tool
/// outputs. `session::resume_brief` matches it to tell a resumed model which
/// prior outputs are gone (and so may be worth re-reading).
pub const ELIDE_NOTE: &str = "[... elided ";

/// Stage 1: elide bulky tool outputs and drop stale thinking in older turns.
/// Returns the number of messages touched. The elision note tells the model
/// how to recover the data (re-run the tool) so this is safe.
pub fn prune_old_turns(messages: &mut [Message]) -> usize {
    let cutoff = protected_start(messages);
    let mut touched = 0;
    for m in &mut messages[..cutoff] {
        match m.role {
            Role::Tool if m.content.len() > PRUNE_MIN_CHARS => {
                elide_output(m);
                touched += 1;
            }
            Role::Assistant if m.thinking.is_some() => {
                m.thinking = None;
                touched += 1;
            }
            _ => {}
        }
    }
    touched
}

/// Chars kept from each end of an elided tool output. The tail matters:
/// command and test outputs put the verdict there (errors, counts, exit
/// status), while the head carries the context.
const ELIDE_HEAD_CHARS: usize = 150;
const ELIDE_TAIL_CHARS: usize = 50;

/// Replace a bulky tool output with its head and tail plus the recovery note.
fn elide_output(m: &mut Message) {
    let total_chars = m.content.chars().count();
    let head: String = m.content.chars().take(ELIDE_HEAD_CHARS).collect();
    let tail: String = m
        .content
        .chars()
        .skip(total_chars.saturating_sub(ELIDE_TAIL_CHARS))
        .collect();
    m.content = format!(
        "{head}\n[... {} chars omitted ...]\n{tail}\n{ELIDE_NOTE}{} bytes to save context; \
         re-run the tool if you need this again]",
        total_chars.saturating_sub(ELIDE_HEAD_CHARS + ELIDE_TAIL_CHARS),
        m.content.len()
    );
}

/// Stage 0, run before every request: drop the reasoning of finished rounds.
/// Only the round in flight keeps its CoT — its tool results are the newest
/// messages and DeepSeek's tool loop expects that round's `reasoning_content`
/// back with them. Everything older is dead weight: a thinking model emits
/// thousands of tokens per round and, left in, all of it rides along on every
/// request of the turn.
pub fn prune_stale_thinking(messages: &mut [Message]) -> usize {
    let keep = if messages.last().is_some_and(|m| m.role == Role::Tool) {
        messages
            .iter()
            .rposition(|m| m.role == Role::Assistant && !m.tool_calls.is_empty())
    } else {
        None
    };
    let mut touched = 0;
    for (i, m) in messages.iter_mut().enumerate() {
        if m.role == Role::Assistant && m.thinking.is_some() && Some(i) != keep {
            m.thinking = None;
            touched += 1;
        }
    }
    touched
}

/// Stage 3, the last lever: elide the current turn's own finished-round tool
/// outputs. Every rebuild keeps the current turn verbatim, so when even a
/// summary leaves the prompt over budget, the turn's earlier outputs are the
/// only bulk left to give back. The round in flight (everything from the last
/// assistant message on) keeps its data — that is what the model is working
/// from right now.
pub fn prune_current_turn_outputs(messages: &mut [Message]) -> usize {
    let cutoff = messages
        .iter()
        .rposition(|m| m.role == Role::Assistant)
        .unwrap_or(messages.len());
    let mut touched = 0;
    for m in &mut messages[..cutoff] {
        if m.role == Role::Tool && m.content.len() > PRUNE_MIN_CHARS {
            elide_output(m);
            touched += 1;
        }
    }
    touched
}

// === Context pinned across compactions ================================
//
// A summary is lossy and each later compaction would otherwise summarize the
// previous summary — the user's original request fades out after a few
// rounds. The rebuild after every summarization therefore keeps three
// things the LLM cannot erode:
//   1. the task anchor — the user's first message, verbatim, captured once
//      and reused byte-for-byte by every later compaction;
//   2. the plan checklist as it stands (from the plan tool);
//   3. the exact list of paths the agent itself read/changed (from its own
//      tool calls — no summarizer guesswork).

/// Prefix of the visible message that replaces summarized history. Kept
/// visible on purpose (the model should know its history was condensed);
/// also matched to spot an earlier summary inside a transcript.
pub const SUMMARY_PREFIX: &str = "[Earlier conversation was compacted";

/// Prefix of the hidden task anchor. `[system]` makes every frontend hide it
/// from the transcript.
pub const TASK_ANCHOR_PREFIX: &str = "[system] original task —";

/// Appended to the anchor when the original request was too long to pin whole.
const ANCHOR_NOTE: &str = "\n\n[request truncated here; ask the user for missing details]";
/// Cap for the pinned original request (chars). Anything longer is a pasted
/// document; the full text stays on disk and the summary still covers it.
const ANCHOR_MAX_CHARS: usize = 6000;
/// At most this many paths are listed per section of the compaction digest.
const DIGEST_MAX_LISTED: usize = 20;

/// Hidden context notes (`[system] …` — resume briefs, the task anchor) and
/// compaction summary messages are user-role messages the user did not
/// actually write. Both must be skipped when looking for the user's own
/// words, and user-facing turn counts ignore them too.
pub fn is_context_note(m: &Message) -> bool {
    m.role == Role::User
        && (m.content.starts_with("[system]") || m.content.starts_with(SUMMARY_PREFIX))
}

fn is_task_anchor(m: &Message) -> bool {
    m.role == Role::User && m.content.starts_with(TASK_ANCHOR_PREFIX)
}

/// Bare "keep going" nudges carry no task information. A conversation whose
/// first real message is one of these (the user typed "继续" into a fresh
/// session) must not pin it as the original task — that anchor would ground
/// every later compaction on nothing.
fn is_continuation_only(text: &str) -> bool {
    let t = text
        .trim()
        .trim_end_matches(['。', '.', '，', ',', '!', '！', '~', '～', '…']);
    let t = t.strip_prefix('请').unwrap_or(t).trim();
    matches!(
        t.to_ascii_lowercase().as_str(),
        "继续"
            | "继续吧"
            | "接着"
            | "接着来"
            | "接着做"
            | "continue"
            | "go on"
            | "go ahead"
            | "keep going"
            | "proceed"
            | "carry on"
    )
}

/// First real user message — the original request, before any compaction.
/// Continuation-only nudges are skipped when a later message carries an
/// actual task; if every candidate is one, fall back to the first message
/// (better a weak anchor than none).
fn first_real_user_text(messages: &[Message]) -> Option<String> {
    let real =
        |m: &&Message| m.role == Role::User && !is_context_note(m) && !m.content.trim().is_empty();
    let first = messages.iter().find(real)?;
    if !is_continuation_only(&first.content) {
        return Some(first.content.clone());
    }
    messages
        .iter()
        .find(|m| real(m) && !is_continuation_only(&m.content))
        .or(Some(first))
        .map(|m| m.content.clone())
}

/// The user's original request, best-effort: the pinned anchor's body if a
/// compaction already captured one, else the first real user message.
pub fn original_task(messages: &[Message]) -> Option<String> {
    if let Some(anchor) = messages.iter().find(|m| is_task_anchor(m)) {
        return anchor
            .content
            .split_once("\n\n")
            .map(|(_, body)| body.to_string());
    }
    first_real_user_text(messages)
}

/// The anchor covering `head`: reuse the pinned one if a previous compaction
/// left it, otherwise pin the first real user message now (bare continuation
/// nudges are skipped — see [`is_continuation_only`]).
fn task_anchor(head: &[Message]) -> Option<Message> {
    if let Some(existing) = head.iter().find(|m| is_task_anchor(m)) {
        return Some(existing.clone());
    }
    let text = first_real_user_text(head)?;
    let body = if text.chars().count() > ANCHOR_MAX_CHARS {
        let mut clipped: String = text.chars().take(ANCHOR_MAX_CHARS).collect();
        clipped.push_str(ANCHOR_NOTE);
        clipped
    } else {
        text
    };
    Some(Message::user(format!("{TASK_ANCHOR_PREFIX}\n\n{body}")))
}

/// Deterministic harvest of prior exploration from the conversation's own
/// tool calls (no LLM call): files read/outlined, files written/edited, and
/// how much other search/shell traffic ran.
pub struct Exploration {
    pub read: Vec<String>,
    pub changed: Vec<String>,
    pub searches: usize,
    pub commands: usize,
}

impl Exploration {
    pub fn is_empty(&self) -> bool {
        self.read.is_empty() && self.changed.is_empty() && self.searches == 0 && self.commands == 0
    }
}

fn push_unique(list: &mut Vec<String>, path: &str) {
    if !list.iter().any(|p| p == path) {
        list.push(path.to_string());
    }
}

/// Join at most `max` paths, collapsing the rest into "(+N more)".
pub fn file_list(items: &[String], max: usize) -> String {
    let shown = items[..items.len().min(max)].join(", ");
    match items.len().saturating_sub(max) {
        0 => shown,
        more => format!("{shown} (+{more} more)"),
    }
}

pub fn exploration(messages: &[Message]) -> Exploration {
    let mut exp = Exploration {
        read: vec![],
        changed: vec![],
        searches: 0,
        commands: 0,
    };
    for m in messages.iter().filter(|m| m.role == Role::Assistant) {
        for tc in &m.tool_calls {
            let path = tc.function.arguments.get("path").and_then(|v| v.as_str());
            match tc.function.name.as_str() {
                "read" | "outline" => {
                    if let Some(p) = path {
                        push_unique(&mut exp.read, p);
                    }
                }
                "write" | "edit" => {
                    if let Some(p) = path {
                        push_unique(&mut exp.changed, p);
                    }
                }
                "ls" | "grep" | "glob" | "repo_map" => exp.searches += 1,
                "bash" => exp.commands += 1,
                _ => {}
            }
        }
    }
    exp
}

// === Post-compaction re-attachment ====================================
//
// A summary erases the old tool results — including the file contents the
// agent was working from. Without help the model re-reads the same files
// (burning the context that was just freed) or keeps working from a lossy
// paraphrase. After a successful summarization the compactor therefore
// re-reads the files the agent itself touched, most recent first, and the
// agent appends their current disk contents as one hidden note right behind
// the summary. The trigger is still `compact_due`: the gate refuses the note
// if it would push the prompt back over the line.

/// At most this many files are re-attached after a compaction.
const ATTACH_MAX_FILES: usize = 5;
/// Per-file cap (chars) for a re-attached file's contents.
const ATTACH_MAX_CHARS_PER_FILE: usize = 6000;
/// Hard cap for the whole re-attached block (chars).
const ATTACH_TOTAL_CHARS: usize = 20_000;

/// Character budget for the re-attached block under `num_ctx`: roughly a
/// tenth of the window (tokens ≈ chars/4), hard-capped. Room for a handful
/// of source files without undoing the compaction that just ran.
pub fn attachment_budget_chars(num_ctx: u64) -> usize {
    (num_ctx / 10)
        .saturating_mul(4)
        .min(ATTACH_TOTAL_CHARS as u64) as usize
}

/// Was this tool result an error (or a skipped/cancelled call)? Only calls
/// whose result succeeded are eligible for post-compaction re-attachment.
fn tool_result_ok(content: &str) -> bool {
    let t = content.trim_start();
    !(t.starts_with("ERROR:") || t.starts_with("Skipped because"))
}

/// Result success for `call_pos` of the assistant message at `ai_idx`:
/// results in this history normally follow the assistant message in call
/// order; match by tool-call id when both sides carry one, falling back to
/// position. A call with no result is treated as not safe to re-read.
fn call_succeeded(messages: &[Message], ai_idx: usize, call_pos: usize) -> bool {
    let call = &messages[ai_idx].tool_calls[call_pos];
    let results: Vec<&Message> = messages[ai_idx + 1..]
        .iter()
        .take_while(|m| m.role == Role::Tool)
        .collect();
    let hit = call
        .id
        .as_deref()
        .and_then(|cid| {
            results
                .iter()
                .find(|m| m.tool_call_id.as_deref() == Some(cid))
        })
        .copied()
        .or_else(|| results.get(call_pos).copied());
    hit.is_some_and(|m| tool_result_ok(&m.content))
}

/// Files worth re-attaching after a compaction: everything the agent read,
/// outlined, wrote or edited before the current turn — most recently touched
/// first, edited files before merely-read ones. The current turn's files are
/// excluded: its tool outputs are kept verbatim, so re-reading them would
/// only duplicate what is already in the prompt. Calls whose result was an
/// error (permission-denied reads included) are skipped.
pub fn attachment_targets(messages: &[Message]) -> Vec<String> {
    let cutoff = current_turn_start(messages);
    let mut changed: Vec<String> = Vec::new();
    let mut read: Vec<String> = Vec::new();
    for ai_idx in (0..cutoff).rev() {
        let m = &messages[ai_idx];
        if m.role != Role::Assistant {
            continue;
        }
        for call_pos in (0..m.tool_calls.len()).rev() {
            let tc = &m.tool_calls[call_pos];
            if !call_succeeded(messages, ai_idx, call_pos) {
                continue;
            }
            let Some(path) = tc.function.arguments.get("path").and_then(|v| v.as_str()) else {
                continue;
            };
            match tc.function.name.as_str() {
                "write" | "edit" => push_unique(&mut changed, path),
                "read" | "outline" => push_unique(&mut read, path),
                _ => {}
            }
        }
    }
    read.retain(|p| !changed.contains(p));
    changed.extend(read);
    changed.truncate(ATTACH_MAX_FILES);
    changed
}

/// Build the re-attachment note: the on-disk contents of `targets`, capped
/// per file and in total. `can_read` applies the same permission check the
/// read tool uses — re-attachment must never bypass a denied read. `None`
/// when nothing is readable (deleted files, binary data, denied paths, an
/// empty list) — the caller then simply skips the step.
pub fn post_compact_attachments(
    cwd: &Path,
    targets: &[String],
    budget_chars: usize,
    can_read: &dyn Fn(&Path) -> bool,
) -> Option<Message> {
    if targets.is_empty() || budget_chars == 0 {
        return None;
    }
    let root = cwd.canonicalize().ok()?;
    let per_file = ATTACH_MAX_CHARS_PER_FILE.min(budget_chars / 2).max(1);
    let mut out = String::from(
        "[system] files in play — re-read from disk after the compaction, so this is what is on \
         disk now (the summary above may be stale about them):\n",
    );
    let mut attached = 0;
    for path in targets.iter().take(ATTACH_MAX_FILES) {
        if out.len() >= budget_chars {
            break;
        }
        // Historical tool arguments are untrusted. Only re-open ordinary
        // files below the workspace, never external paths or linked targets.
        let relative = Path::new(path);
        // An image was approved only for the original request.
        if crate::images::media_type(relative).is_some() {
            continue;
        }
        if relative.components().any(|c| {
            !matches!(
                c,
                std::path::Component::Normal(_) | std::path::Component::CurDir
            )
        }) {
            continue;
        }
        let mut full = cwd.to_path_buf();
        if !can_read(&cwd.join(relative))
            || !relative.components().all(|component| {
                full.push(component);
                std::fs::symlink_metadata(&full).is_ok_and(|m| !m.is_symlink())
            })
        {
            continue;
        }
        let Ok(full) = full.canonicalize() else {
            continue;
        };
        if !full.starts_with(&root) || !can_read(&full) || !full.is_file() {
            continue;
        }
        let Ok(text) = read_capped(&full, per_file) else {
            continue;
        };
        if text.trim().is_empty() {
            continue;
        }
        out.push_str(&format!("\n### {path}\n{text}\n"));
        attached += 1;
    }
    (attached > 0).then(|| Message::user(out))
}

/// Read a file's head without slurping a giant file: stop after `max_chars`
/// (plus slack for a multi-byte tail), lossy on invalid UTF-8.
fn read_capped(path: &Path, max_chars: usize) -> std::io::Result<String> {
    use std::io::Read;
    let file = std::fs::File::open(path)?;
    let mut buf = Vec::new();
    file.take((max_chars as u64).saturating_mul(4).saturating_add(4))
        .read_to_end(&mut buf)?;
    if buf.contains(&0) {
        return Ok(String::new());
    }
    let text = String::from_utf8_lossy(&buf);
    let truncated = text.chars().count() > max_chars;
    let mut clipped: String = text.chars().take(max_chars).collect();
    if truncated {
        clipped.push_str("\n…[truncated — read the file for the rest]");
    }
    Ok(clipped)
}

/// Index of the current turn's first message: the last user message the user
/// themselves wrote — the prompt being answered right now (everything from
/// there on stays verbatim). A mid-turn `[system]` nudge or an earlier
/// summary does not move the boundary; counting one as the prompt would push
/// the real request into the summarized part mid-turn.
fn current_turn_start(messages: &[Message]) -> usize {
    messages
        .iter()
        .rposition(|m| m.role == Role::User && !is_context_note(m))
        .unwrap_or(messages.len().saturating_sub(1))
}

/// The visible message that replaces summarized history: the model's summary
/// plus the deterministic riders (plan, exact file list) and recovery hints.
fn compaction_message(head: &[Message], summary: &str, plan: &[PlanItem]) -> Message {
    let mut text = format!("{SUMMARY_PREFIX}. Summary:]\n{summary}");
    if !plan.is_empty() {
        text.push_str("\n\n## Current plan\n");
        for (i, item) in plan.iter().enumerate() {
            text.push_str(&format!(
                "- {} {}. {}\n",
                if item.done { "[x]" } else { "[ ]" },
                i + 1,
                item.text
            ));
        }
    }
    let exp = exploration(head);
    if !exp.is_empty() {
        text.push_str("\n## Files in play (exact paths from your own tool calls)\n");
        if !exp.read.is_empty() {
            text.push_str(&format!(
                "- read or outlined: {}\n",
                file_list(&exp.read, DIGEST_MAX_LISTED)
            ));
        }
        if !exp.changed.is_empty() {
            text.push_str(&format!(
                "- created or edited: {}\n",
                file_list(&exp.changed, DIGEST_MAX_LISTED)
            ));
        }
        if exp.searches + exp.commands > 0 {
            text.push_str(&format!(
                "- {} directory/search lookups, {} shell commands\n",
                exp.searches, exp.commands
            ));
        }
    }
    if head
        .iter()
        .any(|m| m.role == Role::Tool && m.content.contains(ELIDE_NOTE))
    {
        text.push_str(
            "\nOlder tool outputs were elided — re-read a file only when you need its exact contents.\n",
        );
    }
    text.push_str(
        "\nThe summary is lossy. Refer to the original request and plan above for exact requirements.",
    );
    Message::user(text)
}

/// Reassemble the history after a summarization:
/// `[system, task anchor?, summary message, <current turn verbatim>]`.
/// The anchor is reused from an earlier compaction whenever one exists —
/// never re-derived from an already-summarized transcript.
pub fn rebuild_after_summary(
    messages: &[Message],
    summary: &str,
    plan: &[PlanItem],
) -> Vec<Message> {
    let turn = current_turn_start(messages);
    let head = &messages[..turn];
    let mut rebuilt = Vec::with_capacity(messages.len() - turn + 3);
    if let Some(sys) = messages.first().filter(|m| m.role == Role::System) {
        rebuilt.push(sys.clone());
    }
    if let Some(anchor) = task_anchor(head) {
        rebuilt.push(anchor);
    }
    rebuilt.push(compaction_message(head, summary, plan));
    rebuilt.extend(messages[turn..].iter().cloned());
    rebuilt
}

/// Render history (minus the system prompt and the current turn) as plain
/// text for the summarizer, with per-message caps AND a total cap. The total
/// cap matters: compaction fires precisely when history is over budget, and
/// an over-budget summarization request would itself be front-truncated by
/// the server — losing the oldest context (the goal/constraints), which is
/// exactly what the summary needs most. When over the cap, keep both ends
/// and drop the middle.
fn transcript_for_summary(messages: &[Message], max_chars: usize) -> String {
    let mut lines: Vec<String> = Vec::new();
    for m in messages {
        let role = match m.role {
            Role::System => continue,
            Role::User => "USER",
            Role::Assistant => "ASSISTANT",
            Role::Tool => "TOOL RESULT",
        };
        let content: String = m.content.chars().take(1500).collect();
        if !content.trim().is_empty() {
            lines.push(format!("{role}: {content}\n"));
        }
        for tc in &m.tool_calls {
            let args = serde_json::to_string(&tc.function.arguments).unwrap_or_default();
            let args: String = args.chars().take(400).collect();
            lines.push(format!("ASSISTANT CALLED: {}({args})\n", tc.function.name));
        }
    }
    let total: usize = lines.iter().map(String::len).sum();
    if total <= max_chars {
        return lines.concat();
    }
    // 40% head (goal, constraints, early decisions), 60% tail (recent state).
    let head_budget = max_chars * 2 / 5;
    let tail_budget = max_chars - head_budget;
    let mut head_end = 0;
    let mut used = 0;
    for l in &lines {
        if used + l.len() > head_budget {
            break;
        }
        used += l.len();
        head_end += 1;
    }
    let mut tail_start = lines.len();
    let mut used_tail = 0;
    for l in lines.iter().rev() {
        if used_tail + l.len() > tail_budget || tail_start == head_end {
            break;
        }
        used_tail += l.len();
        tail_start -= 1;
    }
    let mut out = lines[..head_end].concat();
    out.push_str(&format!(
        "[... {} messages omitted for length ...]\n",
        tail_start - head_end
    ));
    out.push_str(&lines[tail_start..].concat());
    out
}

/// Transcript for the summarizer. When an earlier compaction summary is
/// present it is hoisted to the front as the base to update, so a later
/// compaction refines one running summary instead of summarizing a summary.
fn summarizer_transcript(head: &[Message], max_chars: usize) -> String {
    let transcript = transcript_for_summary(head, max_chars);
    match head.iter().find(|m| m.role == Role::User && m.content.starts_with(SUMMARY_PREFIX)) {
        None => transcript,
        Some(prior) => format!(
            "PRIOR SUMMARY (update this — fold in what happened since; never drop what it preserves):\n\
             {}\n\nFULL TRANSCRIPT (the prior summary also appears inside it; use the transcript \
             for the details since):\n{transcript}",
            prior.content
        ),
    }
}

/// The summarizer's system prompt. The fixed section list keeps every
/// generation shape-compatible with the prior summary it updates.
const SUMMARIZER_SYSTEM: &str =
    "You compress coding-agent conversations into a running summary for the agent that will \
     continue the work. If the transcript opens with a PRIOR SUMMARY, start from it: fold in \
     what happened since, correct anything it got wrong, and never drop what it preserves.\n\
     Output exactly these sections:\n\
     ## Goal\n## Constraints\n## Progress (files changed, commands run, results)\n\
     ## Key Decisions\n## Next Steps / Critical Context\n\
     Copy file paths, symbol names, commands and numbers exactly as written. Keep the user's \
     constraints in their own words. List failed attempts and dead ends under Progress so they \
     are not retried. No preamble.";

/// Stage 2: LLM summarization. Collapses everything between the system prompt
/// and the current turn into one summary message; the rebuild pins the task
/// anchor and adds the plan/file digests (see [`rebuild_after_summary`]).
pub async fn summarize_history(
    client: &dyn Provider,
    model: &str,
    num_ctx: u64,
    messages: &[Message],
    plan: &[PlanItem],
) -> Result<Vec<Message>> {
    let head = &messages[..current_turn_start(messages)];

    // ~4 chars/token estimate with margin: keep the request itself inside
    // the summarizer's own num_ctx.
    let max_chars = (usable_budget(num_ctx) as usize).saturating_mul(3);
    let transcript = summarizer_transcript(head, max_chars);
    let req = ChatRequest {
        model: model.to_string(),
        messages: vec![
            Message::system(SUMMARIZER_SYSTEM),
            Message::user(transcript),
        ],
        tools: vec![],
        stream: false,
        think: Some(false),
        effort: None,
        keep_alive: Some("10m".into()),
        options: Some(ChatOptions {
            num_ctx: Some(num_ctx),
            temperature: Some(0.0),
            num_predict: Some(1500),
        }),
    };
    let mut noop = |_: StreamDelta| {};
    let outcome = client.chat_stream(&req, &mut noop).await?;
    // A compromised summary is worse than no summary: it would replace the
    // real history with a truncated/empty digest and look like success.
    if outcome.truncation_suspected {
        anyhow::bail!("the summarizer's prompt overflowed num_ctx and was truncated");
    }
    if outcome.done_reason.as_deref() == Some("length") {
        anyhow::bail!("the summary hit the output limit and was cut off");
    }
    if outcome.message.content.trim().is_empty() {
        anyhow::bail!("the summarizer returned an empty summary");
    }
    Ok(rebuild_after_summary(
        messages,
        &outcome.message.content,
        plan,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rift_provider::{ToolCall, ToolCallFunction};

    fn assistant(text: &str) -> Message {
        let mut m = Message::user(text);
        m.role = Role::Assistant;
        m
    }

    fn assistant_calls(calls: &[(&str, &str)]) -> Message {
        let mut m = Message::user("");
        m.role = Role::Assistant;
        m.tool_calls = calls
            .iter()
            .map(|(name, path)| {
                let mut arguments = serde_json::Map::new();
                arguments.insert("path".into(), serde_json::Value::String((*path).into()));
                ToolCall {
                    id: None,
                    function: ToolCallFunction {
                        index: None,
                        name: (*name).into(),
                        arguments,
                    },
                }
            })
            .collect();
        m
    }

    fn msgs() -> Vec<Message> {
        vec![
            Message::system("sys"),
            Message::user("turn 1"),
            Message::tool_result("read", "x".repeat(5000)),
            Message::user("turn 2"),
            Message::tool_result("read", "y".repeat(5000)),
            Message::user("turn 3"),
            Message::tool_result("read", "z".repeat(5000)),
        ]
    }

    #[test]
    fn elision_keeps_the_head_and_the_tail() {
        let mut m = Message::tool_result(
            "bash",
            format!("START {}\nfinal: 42 tests failed", "m".repeat(5000)),
        );
        elide_output(&mut m);
        assert!(m.content.starts_with("START "), "head kept: {}", m.content);
        assert!(
            m.content.contains("final: 42 tests failed"),
            "{}",
            m.content
        );
        assert!(m.content.contains("chars omitted"));
        assert!(m.content.contains(ELIDE_NOTE));
        assert!(
            m.content.chars().count() < 500,
            "still bulky: {}",
            m.content.chars().count()
        );

        // Short outputs (stage 3 can hit just-over-threshold ones) still
        // round-trip both ends without panicking.
        let mut short = Message::tool_result("read", "abc");
        elide_output(&mut short);
        assert!(short.content.contains("abc"));
    }

    #[test]
    fn prune_protects_last_two_turns() {
        let mut m = msgs();
        let touched = prune_old_turns(&mut m);
        assert_eq!(touched, 1);
        assert!(m[2].content.contains("elided"));
        assert!(!m[4].content.contains("elided"));
        assert!(!m[6].content.contains("elided"));
    }

    #[test]
    fn stale_thinking_is_pruned_except_the_in_flight_round() {
        let round = |cot: &str| {
            let mut a = assistant_calls(&[("read", "f")]);
            a.thinking = Some(cot.into());
            a
        };
        let mut m = vec![
            Message::system("sys"),
            Message::user("turn 1"),
            round("old cot"),
            Message::tool_result("read", "a"),
            round("in-flight cot"),
            Message::tool_result("read", "b"),
        ];
        assert_eq!(prune_stale_thinking(&mut m), 1);
        assert!(m[2].thinking.is_none());
        assert_eq!(m[4].thinking.as_deref(), Some("in-flight cot"));

        // Between turns no request is pending on a round, so nothing is kept.
        let mut done = vec![Message::system("sys"), Message::user("turn 1"), {
            let mut a = assistant("final answer");
            a.thinking = Some("answer cot".into());
            a
        }];
        assert_eq!(prune_stale_thinking(&mut done), 1);
        assert!(done[2].thinking.is_none());
    }

    #[test]
    fn current_turn_outputs_are_elided_behind_the_in_flight_round() {
        let mut m = vec![
            Message::system("sys"),
            Message::user("turn 1"),
            Message::tool_result("read", "x".repeat(5000)),
            Message::tool_result("read", "y".repeat(400)),
            assistant_calls(&[("read", "z")]),
            Message::tool_result("read", "z".repeat(5000)),
        ];
        let touched = prune_current_turn_outputs(&mut m);
        assert_eq!(touched, 1);
        assert!(m[2].content.contains("elided"));
        // Under the minimum size — and the in-flight round — stay intact.
        assert!(!m[3].content.contains("elided"));
        assert_eq!(m[5].content, "z".repeat(5000));
    }

    #[test]
    fn estimator_scales_with_calibration() {
        let m = vec![Message::user("a".repeat(4000))];
        let base = estimate_prompt_tokens(&m, 0, 1.0);
        let scaled = estimate_prompt_tokens(&m, 0, 1.5);
        assert!(base >= 1000);
        assert!(scaled > base);
    }

    #[test]
    fn budget_subtracts_reserves() {
        assert_eq!(
            usable_budget(32_768),
            32_768 - OUTPUT_RESERVE - SAFETY_MARGIN
        );
    }

    #[test]
    fn compact_due_matches_the_gauge_arithmetic() {
        // 96% of 1000: 959 stays, 960 fires — the cut the `ctx N%` gauge
        // shows as 96.
        assert!(!compact_due(959, 1000));
        assert!(compact_due(960, 1000));
        assert!(compact_due(1500, 1000));
        // A zero window can't be a fraction of anything — never fires.
        assert!(!compact_due(0, 0));
        assert!(!compact_due(1, 0));
        // Real windows: 8k trips at 7865, 32k at 31458 (96% rounds up).
        assert!(!compact_due(7864, 8192));
        assert!(compact_due(7865, 8192));
        assert!(!compact_due(31457, 32_768));
        assert!(compact_due(31458, 32_768));
        // Same cut as the displayed percentage, for every level.
        for used in [0u64, 1, 959, 960, 5000] {
            assert_eq!(
                compact_due(used, 1000),
                used.saturating_mul(100) / 1000 >= COMPACT_AT_PCT
            );
        }
        // compact_at IS that first trip point — one below it never fires.
        assert_eq!(compact_at(1000), 960);
        assert_eq!(compact_at(8192), 7865);
        assert_eq!(compact_at(32_768), 31458);
        for n in [1u64, 1000, 8192, 32_768, 131_072] {
            assert!(!compact_due(compact_at(n) - 1, n));
            assert!(compact_due(compact_at(n), n));
        }
    }

    #[test]
    fn transcript_cap_keeps_head_and_tail() {
        let msgs: Vec<Message> = (0..50)
            .map(|i| Message::user(format!("message number {i} {}", "x".repeat(100))))
            .collect();
        let full = transcript_for_summary(&msgs, usize::MAX);
        let capped = transcript_for_summary(&msgs, 2000);
        assert!(full.len() > capped.len());
        assert!(capped.len() < 2300, "cap overshot: {}", capped.len());
        // The goal lives at the start, current state at the end — both must survive.
        assert!(capped.contains("message number 0"));
        assert!(capped.contains("message number 49"));
        assert!(capped.contains("omitted for length"));
    }

    #[test]
    fn is_context_note_flags_notes_and_summaries() {
        assert!(is_context_note(&Message::user(
            "[system] session resumed — stuff"
        )));
        assert!(is_context_note(&Message::user(format!(
            "{SUMMARY_PREFIX}. Summary:]\nold"
        ))));
        assert!(!is_context_note(&Message::user("hello")));
        assert!(!is_context_note(&Message::system("sys")));
        assert!(!is_context_note(&assistant("...")));
    }

    #[test]
    fn original_task_prefers_the_pinned_anchor() {
        let anchor = Message::user(format!("{TASK_ANCHOR_PREFIX}\n\nship the widget"));
        let messages = vec![
            Message::system("sys"),
            anchor,
            Message::user(format!("{SUMMARY_PREFIX}. Summary:]\ncompressed")),
            Message::user("latest question"),
        ];
        assert_eq!(original_task(&messages).unwrap(), "ship the widget");

        // No anchor yet: the first real user message is the task, hidden
        // notes and empty messages are skipped.
        let fresh = vec![
            Message::system("sys"),
            Message::user("[system] session resumed — old note"),
            Message::user("   "),
            Message::user("build the thing"),
        ];
        assert_eq!(original_task(&fresh).unwrap(), "build the thing");
        assert!(original_task(&[Message::system("s"), Message::user(" ")]).is_none());
    }

    #[test]
    fn continuation_only_detection_is_conservative() {
        for nudge in [
            "继续",
            "继续吧",
            "继续。",
            " 请继续 ",
            "接着来",
            "CONTiNUE",
            "go ahead",
            "carry on!",
            "proceed...",
        ] {
            assert!(is_continuation_only(nudge), "{nudge:?} is a bare nudge");
        }
        for real in [
            "继续 fix the bug",
            "continue working on the parser",
            "build the thing",
            "修复登录问题",
        ] {
            assert!(!is_continuation_only(real), "{real:?} carries a task");
        }
    }

    #[test]
    fn original_task_skips_continuation_only_nudges() {
        // A session opened with "继续" must not pin that as the task.
        let nudged = vec![
            Message::system("sys"),
            Message::user("继续"),
            assistant("working on it"),
            Message::user("fix the login bug"),
        ];
        assert_eq!(original_task(&nudged).unwrap(), "fix the login bug");

        let english = vec![
            Message::system("sys"),
            Message::user("Continue."),
            Message::user("请继续吧"),
            Message::user("repair the parser"),
        ];
        assert_eq!(original_task(&english).unwrap(), "repair the parser");

        // A nudge with an actual task attached is not skipped.
        let mixed = vec![Message::system("sys"), Message::user("继续 fix the bug")];
        assert_eq!(original_task(&mixed).unwrap(), "继续 fix the bug");

        // Every candidate is a nudge: fall back to the first real message —
        // better a weak anchor than none.
        let all_nudges = vec![
            Message::system("sys"),
            Message::user("继续"),
            Message::user("go on"),
        ];
        assert_eq!(original_task(&all_nudges).unwrap(), "继续");
    }

    #[test]
    fn compaction_pins_the_original_request_verbatim() {
        let mut messages = vec![
            Message::system("sys"),
            Message::user("[system] session resumed — earlier work happened"),
            Message::user("Original goal: ship the widget"),
            assistant("working on it"),
            Message::tool_result("read", "widget source"),
            Message::user("some interjection"),
        ];
        let first = rebuild_after_summary(&messages, "SUMMARY ONE", &[]);
        // [system, anchor, summary, current turn]
        assert_eq!(first.len(), 4);
        assert!(first[1].content.starts_with(TASK_ANCHOR_PREFIX));
        assert!(first[1].content.contains("Original goal: ship the widget"));
        assert!(!first[1].content.contains("session resumed"));
        assert!(first[2].content.starts_with(SUMMARY_PREFIX));

        // Round two: the anchor is carried over byte-for-byte, never
        // re-derived from the already-summarized transcript.
        messages = first.clone();
        messages.push(assistant("more work"));
        messages.push(Message::user("next question"));
        let second = rebuild_after_summary(&messages, "SUMMARY TWO", &[]);
        assert_eq!(
            second[1].content, first[1].content,
            "anchor must not be re-derived"
        );
        assert!(second[2].content.contains("SUMMARY TWO"));
        assert!(!second[2].content.contains("SUMMARY ONE"));
    }

    #[test]
    fn mid_turn_notes_do_not_move_the_current_turn_boundary() {
        // A mid-turn nudge ("you haven't edited anything yet") is a user-role
        // message, but the prompt being answered is still the real one — it
        // must survive the compaction verbatim, not slide into the summary.
        let messages = vec![
            Message::system("sys"),
            Message::user("renovate the README"),
            assistant("done"),
            Message::user("now polish the changelog"),
            Message::user("[system] mid-turn nudge"),
        ];
        let rebuilt = rebuild_after_summary(&messages, "S", &[]);
        assert!(rebuilt
            .iter()
            .any(|m| m.content == "now polish the changelog"));
        assert_eq!(rebuilt.last().unwrap().content, "[system] mid-turn nudge");
        // The anchor still pins the true first request.
        assert!(rebuilt[1].content.starts_with(TASK_ANCHOR_PREFIX));
        assert!(rebuilt[1].content.contains("renovate the README"));

        // Notes only in the tail: the prior summary must not become the
        // "current turn" on a re-compaction either.
        let recap = vec![
            Message::system("sys"),
            Message::user("original ask"),
            Message::user(format!("{SUMMARY_PREFIX}. Summary:]\ncompressed")),
            Message::user("still the ask"),
        ];
        let rebuilt = rebuild_after_summary(&recap, "S2", &[]);
        assert!(rebuilt.iter().any(|m| m.content == "still the ask"));
        assert_eq!(rebuilt.last().unwrap().content, "still the ask");
    }

    #[test]
    fn compaction_message_carries_plan_and_exact_file_digest() {
        let mut head = vec![
            Message::system("sys"),
            Message::user("do the thing"),
            assistant_calls(&[("read", "src/main.rs"), ("edit", "src/lib.rs"), ("read", "src/main.rs")]),
            Message::tool_result("read", "code"),
            Message::tool_result(
                "read",
                format!("head\n{ELIDE_NOTE}5000 bytes to save context; re-run the tool if you need this again]"),
            ),
            Message::user("current"),
        ];
        let plan = vec![
            PlanItem {
                text: "step one".into(),
                done: true,
            },
            PlanItem {
                text: "step two".into(),
                done: false,
            },
        ];
        let rebuilt = rebuild_after_summary(&head, "S", &plan);
        let msg = &rebuilt[2].content;
        assert!(msg.contains("## Current plan"));
        assert!(msg.contains("- [x] 1. step one"));
        assert!(msg.contains("- [ ] 2. step two"));
        assert!(msg.contains("## Files in play"));
        // Duplicate read collapses; exact paths, not summary guesses.
        assert!(msg.contains("- read or outlined: src/main.rs"));
        assert!(msg.contains("- created or edited: src/lib.rs"));
        assert!(msg.contains("Older tool outputs were elided"));
        assert!(!msg.contains(".rift/task.md"));

        // No plan → no plan section.
        head.retain(|m| !m.content.contains(ELIDE_NOTE));
        let without = rebuild_after_summary(&head, "S", &[]);
        assert!(!without[2].content.contains("## Current plan"));
        assert!(!without[2].content.contains("Older tool outputs"));
    }

    #[test]
    fn attachment_targets_skip_the_current_turn_and_prefer_edits() {
        let messages = vec![
            Message::system("sys"),
            Message::user("old ask"),
            assistant_calls(&[("read", "src/a.rs")]),
            Message::tool_result("read", "code"),
            assistant_calls(&[("read", "src/b.rs"), ("write", "src/c.rs")]),
            Message::tool_result("read", "code"),
            Message::tool_result("write", "wrote"),
            Message::user("now polish"),
            assistant_calls(&[("read", "src/current.rs")]),
            Message::tool_result("read", "code"),
        ];
        // Most recently touched first, edits before reads, and the current
        // turn's own file excluded (its tool result is still verbatim).
        assert_eq!(
            attachment_targets(&messages),
            vec!["src/c.rs", "src/b.rs", "src/a.rs"]
        );
    }

    #[test]
    fn attachment_budget_scales_with_the_window_and_is_capped() {
        assert_eq!(attachment_budget_chars(0), 0);
        assert_eq!(attachment_budget_chars(8192), 3276); // ~a tenth of the window
        assert_eq!(attachment_budget_chars(100_000), 20_000); // hard cap
        assert_eq!(attachment_budget_chars(1_000_000), 20_000);
    }

    #[test]
    fn attachments_read_from_disk_with_caps_and_skip_unreadable() {
        let dir = std::env::temp_dir().join(format!("rift-attach-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("small.txt"), "hello from disk").unwrap();
        std::fs::write(dir.join("big.txt"), "x".repeat(5000)).unwrap();

        let targets = vec![
            "small.txt".to_string(),
            "missing.txt".to_string(),
            "big.txt".to_string(),
        ];
        let allow_all = |_: &Path| true;
        let msg = post_compact_attachments(&dir, &targets, 600, &allow_all).expect("attachments");
        assert_eq!(msg.role, Role::User);
        assert!(msg.content.starts_with("[system] files in play"));
        assert!(msg.content.contains("### small.txt\nhello from disk"));
        assert!(msg.content.contains("### big.txt"));
        assert!(msg
            .content
            .contains("…[truncated — read the file for the rest]"));
        // Unreadable files are skipped, not noted.
        assert!(!msg.content.contains("missing.txt"));
        // Per-file cap (600 / 2 = 300 chars) keeps big.txt's body short.
        assert!(msg.content.chars().count() < 900);

        assert!(post_compact_attachments(&dir, &[], 600, &allow_all).is_none());
        assert!(post_compact_attachments(&dir, &["missing.txt".into()], 600, &allow_all).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn attachments_skip_failed_reads_and_recheck_permissions() {
        let dir = std::env::temp_dir().join(format!("rift-attach-perm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("public.txt"), "public body").unwrap();
        std::fs::write(dir.join("secret.txt"), "SECRET BODY").unwrap();

        // A read that the tool rejected (permission rule, missing file, ...)
        // must not be harvested as a file in play.
        let messages = vec![
            Message::system("sys"),
            Message::user("old ask"),
            assistant_calls(&[("read", "secret.txt"), ("read", "public.txt")]),
            Message::tool_result("read", "ERROR: read denied by permission rule"),
            Message::tool_result("read", "public body"),
            Message::user("next ask"),
        ];
        assert_eq!(attachment_targets(&messages), vec!["public.txt"]);

        // And even when a path is listed, the caller's read predicate is
        // consulted before opening it.
        let blocked = |p: &Path| !p.ends_with("secret.txt");
        let external = vec![
            "../outside.txt".to_owned(),
            dir.join("public.txt").display().to_string(),
        ];
        assert!(
            post_compact_attachments(&dir, &external, 600, &|_| panic!("outside the project"))
                .is_none()
        );
        let targets = vec!["secret.txt".to_string(), "public.txt".to_string()];
        let msg = post_compact_attachments(&dir, &targets, 600, &blocked).expect("attachments");
        assert!(msg.content.contains("### public.txt\npublic body"));
        assert!(!msg.content.contains("SECRET BODY"));
        assert!(post_compact_attachments(&dir, &["secret.txt".into()], 600, &blocked).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn anchor_clips_giant_objectives_without_suggesting_local_files() {
        let huge = format!("{} end-of-paste", "x".repeat(ANCHOR_MAX_CHARS + 5000));
        let messages = vec![
            Message::system("sys"),
            Message::user(huge),
            Message::user("now do it"),
        ];
        let rebuilt = rebuild_after_summary(&messages, "S", &[]);
        let anchor = &rebuilt[1].content;
        assert!(anchor.contains("truncated"));
        assert!(!anchor.contains(".rift/sessions/"));
        assert!(!anchor.contains("end-of-paste"));
        assert!(
            anchor.chars().count()
                <= TASK_ANCHOR_PREFIX.chars().count()
                    + 2
                    + ANCHOR_MAX_CHARS
                    + ANCHOR_NOTE.chars().count()
        );

        // Short objectives are pinned whole, no note.
        let small = vec![
            Message::system("sys"),
            Message::user("do X"),
            Message::user("now do it"),
        ];
        let rebuilt = rebuild_after_summary(&small, "S", &[]);
        assert!(rebuilt[1].content.contains("do X"));
        assert!(!rebuilt[1].content.contains("truncated"));
    }

    #[test]
    fn summarizer_transcript_hoists_a_prior_summary() {
        let head = vec![
            Message::user("first ask"),
            Message::user(format!("{SUMMARY_PREFIX}. Summary:]\n## Goal\nold goal")),
            Message::user("second ask"),
        ];
        let t = summarizer_transcript(&head, usize::MAX);
        assert!(t.starts_with("PRIOR SUMMARY"));
        assert!(t.contains("old goal"));
        assert!(t.contains("second ask"));

        let fresh = summarizer_transcript(&[Message::user("only ask")], usize::MAX);
        assert!(!fresh.contains("PRIOR SUMMARY"));
        assert!(fresh.contains("only ask"));
    }

    struct StubSummaryProvider {
        content: String,
        done_reason: Option<String>,
        truncation_suspected: bool,
    }

    #[async_trait::async_trait]
    impl Provider for StubSummaryProvider {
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
            on_delta(StreamDelta::Content(self.content.clone()));
            let mut message = Message::user("");
            message.role = Role::Assistant;
            message.content = self.content.clone();
            Ok(rift_provider::ChatOutcome {
                message,
                done_reason: self.done_reason.clone(),
                stats: rift_provider::ChatStats::default(),
                truncation_suspected: self.truncation_suspected,
            })
        }
    }

    #[tokio::test]
    async fn a_compromised_summary_is_rejected() {
        let messages = msgs();
        let run = |content: &str, done_reason: Option<&str>, truncation: bool| {
            let p = StubSummaryProvider {
                content: content.into(),
                done_reason: done_reason.map(Into::into),
                truncation_suspected: truncation,
            };
            let messages = messages.clone();
            async move { summarize_history(&p, "m", 8192, &messages, &[]).await }
        };
        let err = run("S", None, true).await.unwrap_err();
        assert!(err.to_string().contains("truncated"), "{err}");
        let err = run("S", Some("length"), false).await.unwrap_err();
        assert!(err.to_string().contains("cut off"), "{err}");
        let err = run("  \n", None, false).await.unwrap_err();
        assert!(err.to_string().contains("empty"), "{err}");
        // A clean summary still goes through.
        let ok = run("## Goal\nship it", Some("stop"), false).await.unwrap();
        assert!(ok.iter().any(|m| m.content.contains("ship it")));
    }
}
