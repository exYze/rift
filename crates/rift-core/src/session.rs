//! Session persistence: one JSON file per session under
//! `<project>/.rift/sessions/` — the working directory is rift's project root
//! everywhere else too (`.rift.json`, `.rift/memory.md`, `.rift/skills`,
//! `.rift/task.md`) — so
//! each project keeps its own chat history for `/sessions` and `-c`. Files are
//! written after every completed turn, so a crash never loses more than the
//! in-flight turn. The old user-wide store (`~/.local/share/rift/sessions/`)
//! is imported once, when a project is first opened — see
//! [`import_legacy_once`].

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use rift_provider::{Message, Role};
use serde::{Deserialize, Serialize};

use crate::tools::PlanItem;

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct SavedSession {
    pub model: String,
    pub saved_at: u64,
    pub cwd: String,
    pub messages: Vec<Message>,
    /// The model's plan checklist at save time. Defaulted so session files
    /// written before the plan was persisted still load.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plan: Vec<PlanItem>,
}

/// A session file on disk. Cheap to clone (one path) — the TUI captures a
/// copy in its pre-compaction save hook.
#[derive(Clone)]
pub struct SessionStore {
    path: PathBuf,
}

/// Backfill tool-call ids in histories saved before ids were synthesized
/// (Ollama-era sessions). Every assistant tool call gets an id, and the
/// role=tool results that follow are re-paired with those ids (matched by
/// tool name in call order). Without this, resuming an old session under an
/// OpenAI-compatible provider sends unanswerable tool_call ids — strict
/// servers reject the whole request.
pub fn normalize_tool_call_ids(messages: &mut [Message]) {
    for idx in 0..messages.len() {
        if messages[idx].role != Role::Assistant || messages[idx].tool_calls.is_empty() {
            continue;
        }
        // (name, id) of this message's calls, in order, unanswered so far.
        let mut pending: Vec<(String, String)> = Vec::new();
        for (i, call) in messages[idx].tool_calls.iter_mut().enumerate() {
            let id = call
                .id
                .get_or_insert_with(|| format!("call_{idx}_{i}"))
                .clone();
            pending.push((call.function.name.clone(), id));
        }
        // The results for these calls are the role=tool messages directly
        // after the assistant message.
        let mut j = idx + 1;
        while j < messages.len() && messages[j].role == Role::Tool && !pending.is_empty() {
            match &messages[j].tool_call_id {
                Some(existing) => pending.retain(|(_, id)| id != existing),
                None => {
                    // Prefer the first unanswered call with the same tool
                    // name; fall back to plain call order.
                    let pos = messages[j]
                        .tool_name
                        .as_ref()
                        .and_then(|n| pending.iter().position(|(name, _)| name == n))
                        .unwrap_or(0);
                    let (_, id) = pending.remove(pos);
                    messages[j].tool_call_id = Some(id);
                }
            }
            j += 1;
        }
    }
}

/// Prefix of the hidden context note `resume_brief` builds. Frontends already
/// hide user messages starting with "[system]" from the transcript; the full
/// prefix additionally lets `load`/`resume` strip briefs left by earlier
/// restarts before a fresh one is appended, so they never pile up.
pub const RESUME_BRIEF_PREFIX: &str = "[system] session resumed —";

/// At most this many file paths are listed per section of the brief; the
/// rest collapse to "(+N more)".
const BRIEF_MAX_LISTED: usize = 20;

/// Build the resume brief: a hidden `[system]` user message appended to a
/// restored history so the model keeps the project understanding it already
/// earned instead of re-exploring the folder from scratch. Deterministic —
/// harvested from the saved tool calls (no LLM call, works offline): which
/// files were read/outlined, which were written/edited, how much other tool
/// traffic ran, and whether compaction elided older outputs. None for a
/// chat-only history (nothing was explored, nothing to protect).
pub fn resume_brief(messages: &[Message]) -> Option<String> {
    let exp = crate::compact::exploration(messages);
    if exp.is_empty() {
        return None;
    }

    let mut brief = format!(
        "{RESUME_BRIEF_PREFIX} the conversation above is your own earlier work in this \
         project, restored from disk. That understanding is still valid: do NOT \
         re-explore the project (no fresh ls/glob/grep/repo_map sweeps) to reorient yourself."
    );
    if !exp.read.is_empty() {
        brief.push_str(&format!(
            "\nFiles you already read or outlined: {}",
            crate::compact::file_list(&exp.read, BRIEF_MAX_LISTED)
        ));
    }
    if !exp.changed.is_empty() {
        brief.push_str(&format!(
            "\nFiles you created or edited: {}",
            crate::compact::file_list(&exp.changed, BRIEF_MAX_LISTED)
        ));
    }
    if exp.searches + exp.commands > 0 {
        brief.push_str(&format!(
            "\nYou also ran {} directory/search lookups and {} shell commands.",
            exp.searches, exp.commands
        ));
    }
    let elided = messages
        .iter()
        .any(|m| m.role == Role::Tool && m.content.contains(crate::compact::ELIDE_NOTE));
    brief.push_str(if elided {
        "\nSome older tool outputs above were elided to save context — re-read a file only \
         when you need those exact details or it may have changed on disk; otherwise answer \
         from the conversation above."
    } else {
        "\nRe-read a file only if it may have changed on disk; otherwise answer from the \
         conversation above."
    });
    Some(brief)
}

/// Drop resume briefs left by earlier restarts — each resume appends a fresh
/// one, so stale copies would otherwise stack up in long-lived sessions.
fn strip_stale_briefs(messages: &mut Vec<Message>) {
    messages.retain(|m| !(m.role == Role::User && m.content.starts_with(RESUME_BRIEF_PREFIX)));
}

/// Autosaved session files stay under this size — a long-lived session with
/// giant tool outputs otherwise grows a file that slows every save and
/// resume. Live context is untouched (compaction owns that); only what's
/// persisted is trimmed.
const MAX_SESSION_BYTES: usize = 10 * 1024 * 1024;

/// Cap the persisted history: keep the leading system messages, then drop
/// whole turns from the front (cuts land on User messages, so an assistant
/// tool call is never separated from its role=tool results) until the
/// serialized size fits. The final turn is always kept whatever its size.
fn cap_history(messages: &[Message]) -> Vec<Message> {
    let sizes: Vec<usize> = messages
        .iter()
        .map(|m| serde_json::to_vec(m).map_or(0, |v| v.len()))
        .collect();
    let mut total: usize = sizes.iter().sum();
    if total <= MAX_SESSION_BYTES {
        return messages.to_vec();
    }
    let sys_end = messages
        .iter()
        .position(|m| m.role != Role::System)
        .unwrap_or(messages.len());
    // Leading context notes (the task anchor, the latest compaction summary,
    // a resume brief) are what keeps a resumed session's goal alive — tiny,
    // and never dropped.
    let mut start = sys_end;
    while start < messages.len() && crate::compact::is_context_note(&messages[start]) {
        start += 1;
    }
    let protected_end = start;
    while total > MAX_SESSION_BYTES {
        let next = (start + 1..messages.len()).find(|&i| {
            messages[i].role == Role::User && !crate::compact::is_context_note(&messages[i])
        });
        let Some(next) = next else { break };
        total -= sizes[start..next].iter().sum::<usize>();
        start = next;
    }
    if start == protected_end {
        return messages.to_vec();
    }
    messages[..protected_end]
        .iter()
        .chain(&messages[start..])
        .cloned()
        .collect()
}

fn project_cwd() -> Result<PathBuf> {
    std::env::current_dir().context("cannot determine the working directory")
}

fn sessions_dir() -> Result<PathBuf> {
    Ok(sessions_dir_for(&project_cwd()?))
}

/// `<cwd>/.rift/sessions/`, importing the legacy user-wide store on the way.
fn sessions_dir_for(cwd: &Path) -> PathBuf {
    let dir = cwd.join(".rift/sessions");
    if let Some(legacy) = legacy_sessions_dir() {
        import_legacy_once(&dir, &legacy, cwd);
    }
    dir
}

/// The old user-wide session store, kept only as an import source.
fn legacy_sessions_dir() -> Option<PathBuf> {
    crate::paths::data_dir().map(|d| d.join("rift/sessions"))
}

/// A reserved-but-never-written session (zero bytes, created at startup before
/// the first turn) is neither a session to list nor one worth importing.
fn is_session_file(entry: &std::fs::DirEntry) -> bool {
    entry.path().extension().and_then(|e| e.to_str()) == Some("json")
        && entry.metadata().map(|m| m.len() > 0).unwrap_or(false)
}

/// Sessions saved before they became project-local carry the `cwd` they were
/// created in, so the user-wide store still holds this project's history.
/// Import it the first time a project is opened. Copies, never moves: a
/// rollback to the old layout (or another project) still finds its originals.
fn import_legacy_once(project_dir: &Path, legacy_dir: &Path, project_cwd: &Path) {
    // A missing project dir is the brand-new-project case, not a reason to
    // skip: only a session already sitting there means the import has run.
    let has_session = std::fs::read_dir(project_dir)
        .map(|entries| entries.flatten().any(|e| is_session_file(&e)))
        .unwrap_or(false);
    if has_session {
        return;
    }
    import_legacy_sessions(project_dir, legacy_dir, project_cwd);
}

/// Copy the legacy store's sessions for this project into `project_dir`.
/// Returns how many files were copied.
fn import_legacy_sessions(project_dir: &Path, legacy_dir: &Path, project_cwd: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(legacy_dir) else {
        return 0;
    };
    let mut copied = 0;
    for entry in entries.flatten() {
        if !is_session_file(&entry) {
            continue;
        }
        let src = entry.path();
        let Some(name) = src.file_name() else {
            continue;
        };
        let dest = project_dir.join(name);
        if dest.exists() {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&src) else {
            continue;
        };
        // Probe instead of parse: `messages` can be megabytes and says nothing
        // about which project the session belongs to.
        let Ok(probe) = serde_json::from_str::<SessionProbe>(&text) else {
            continue;
        };
        if Path::new(&probe.cwd) != project_cwd {
            continue;
        }
        if std::fs::create_dir_all(project_dir).is_err() {
            break;
        }
        if std::fs::copy(&src, &dest).is_ok() {
            copied += 1;
        }
    }
    copied
}

/// Keep session transcripts out of `git status` without touching the repo's
/// .gitignore — the same treatment (and the same reason: local machine state,
/// not project content) swarm gives its worktrees and patches, written to the
/// repo-local `info/exclude` so nothing committable changes. Best-effort: a
/// project outside git, or without write access, simply isn't excluded.
fn ensure_sessions_excluded(cwd: &Path) {
    let Ok(out) = std::process::Command::new("git")
        .args(["rev-parse", "--git-common-dir"])
        .current_dir(cwd)
        .output()
    else {
        return;
    };
    if !out.status.success() {
        return;
    }
    let git_dir = String::from_utf8_lossy(&out.stdout);
    let exclude = cwd.join(git_dir.trim()).join("info/exclude");
    let mut lines = std::fs::read_to_string(&exclude).unwrap_or_default();
    let mut changed = false;
    // Each entry is checked (and added) independently: an old exclude file
    // already listing the sessions dir must still get the task brief line.
    for needed in [".rift/sessions/", ".rift/task.md"] {
        if lines.lines().any(|l| l.trim() == needed) {
            continue;
        }
        if !lines.is_empty() && !lines.ends_with('\n') {
            lines.push('\n');
        }
        lines.push_str(needed);
        lines.push('\n');
        changed = true;
    }
    if !changed {
        return;
    }
    if let Some(parent) = exclude.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&exclude, lines);
}

/// The one field the legacy import matches on; serde skips the rest of the
/// file, including the `messages` array.
#[derive(Deserialize)]
struct SessionProbe {
    #[serde(default)]
    cwd: String,
}

impl SessionStore {
    /// Create a store for a brand-new session file.
    pub fn create() -> Result<Self> {
        let cwd = project_cwd()?;
        ensure_sessions_excluded(&cwd);
        let dir = sessions_dir_for(&cwd);
        std::fs::create_dir_all(&dir)?;
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        // Reserve the name atomically (create_new) — a bare `exists()` check
        // races with other rift processes started in the same second, and two
        // stores on one path silently clobber each other's autosaves.
        let mut n = 0;
        loop {
            let path = if n == 0 {
                dir.join(format!("{stamp}.json"))
            } else {
                dir.join(format!("{stamp}-{n}.json"))
            };
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(_) => return Ok(Self { path }),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => n += 1,
                Err(e) => {
                    return Err(e)
                        .with_context(|| format!("cannot create session file {}", path.display()))
                }
            }
        }
    }

    pub fn at(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// All saved sessions, newest first.
    pub fn list() -> Result<Vec<PathBuf>> {
        let dir = sessions_dir()?;
        if !dir.exists() {
            return Ok(vec![]);
        }
        let mut entries: Vec<(SystemTime, PathBuf)> = vec![];
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let meta = entry.metadata()?;
            // Zero bytes = a freshly reserved file that never saved a turn.
            if meta.len() == 0 {
                continue;
            }
            entries.push((meta.modified()?, path));
        }
        entries.sort_by_key(|(t, _)| std::cmp::Reverse(*t));
        Ok(entries.into_iter().map(|(_, p)| p).collect())
    }

    /// Most recently saved session file, if any.
    pub fn latest() -> Result<Option<PathBuf>> {
        let dir = sessions_dir()?;
        if !dir.exists() {
            return Ok(None);
        }
        let mut newest: Option<(SystemTime, PathBuf)> = None;
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let meta = entry.metadata()?;
            if meta.len() == 0 {
                continue;
            }
            let modified = meta.modified()?;
            if newest.as_ref().is_none_or(|(t, _)| modified > *t) {
                newest = Some((modified, path));
            }
        }
        Ok(newest.map(|(_, p)| p))
    }

    pub fn load(path: &std::path::Path) -> Result<SavedSession> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read session {}", path.display()))?;
        let mut saved: SavedSession = serde_json::from_str(&text)?;
        normalize_tool_call_ids(&mut saved.messages);
        strip_stale_briefs(&mut saved.messages);
        Ok(saved)
    }

    /// Resume a session file leniently — the `/restart` and `-c` path.
    /// Session files are reserved EMPTY at startup and only written after
    /// the first turn, so resuming a zero-turn session is normal, not an
    /// error: it continues fresh at the same path. A corrupt file is backed
    /// up (never silently overwritten) and the session starts fresh too —
    /// a chat tool must not brick its own startup on a bad autosave.
    /// Returns (store, recovered session, optional user-facing notice); the
    /// recovered session also carries the saved plan so the caller can
    /// restore the checklist.
    pub fn resume(path: PathBuf) -> (Self, SavedSession, Option<String>) {
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(_) => {
                return (
                    Self { path },
                    SavedSession::default(),
                    Some("session file not found — starting fresh".into()),
                )
            }
        };
        if text.trim().is_empty() {
            return (
                Self { path },
                SavedSession::default(),
                Some("session has no saved turns yet — starting fresh".into()),
            );
        }
        match serde_json::from_str::<SavedSession>(&text) {
            Ok(mut saved) => {
                normalize_tool_call_ids(&mut saved.messages);
                strip_stale_briefs(&mut saved.messages);
                (Self { path }, saved, None)
            }
            Err(e) => {
                let backup = path.with_extension("json.corrupt");
                let note = match std::fs::rename(&path, &backup) {
                    Ok(()) => format!("original kept at {}", backup.display()),
                    Err(_) => "original left in place; the next turn will overwrite it".into(),
                };
                let warning = format!(
                    "warning: session {} is unreadable ({e}); starting fresh — {note}",
                    path.display()
                );
                (Self { path }, SavedSession::default(), Some(warning))
            }
        }
    }

    /// Give this session a friendly name: future autosaves go to `<name>.json`
    /// and the old (usually timestamped) file is removed. Returns the new path.
    pub fn save_as(
        &mut self,
        name: &str,
        model: &str,
        cwd: &str,
        messages: &[Message],
        plan: &[PlanItem],
    ) -> Result<PathBuf> {
        let safe: String = name
            .chars()
            .map(|c| {
                if c.is_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        let safe = safe.trim_matches('-').to_string();
        if safe.is_empty() {
            bail!("invalid session name (use letters, digits, - or _)");
        }
        let dir = sessions_dir()?;
        std::fs::create_dir_all(&dir)?;
        let new_path = dir.join(format!("{safe}.json"));
        let old = std::mem::replace(&mut self.path, new_path.clone());
        self.save(model, cwd, messages, plan)?;
        if old != new_path && old.exists() {
            let _ = std::fs::remove_file(&old);
        }
        Ok(new_path)
    }

    /// Atomic save (write temp + rename) so a crash mid-write never corrupts
    /// the session file.
    pub fn save(
        &self,
        model: &str,
        cwd: &str,
        messages: &[Message],
        plan: &[PlanItem],
    ) -> Result<()> {
        let saved = SavedSession {
            model: model.to_string(),
            saved_at: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
            cwd: cwd.to_string(),
            messages: cap_history(messages),
            plan: plan.to_vec(),
        };
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&saved)?)?;
        std::fs::rename(&tmp, &self.path)?;
        // The `.rift/task.md` brief is derived from the same snapshot and is
        // best-effort: a read-only checkout must never fail an autosave.
        if let Some(root) = project_root_of(&self.path) {
            let _ = crate::task::write_task_file(root, messages, plan);
        }
        Ok(())
    }
}

/// The project root a session file belongs to (`<root>/.rift/sessions/x.json`).
/// None for stores that live elsewhere (hand-placed files, tests) — the
/// `.rift/task.md` brief is then skipped rather than written to a stray dir.
fn project_root_of(session_path: &Path) -> Option<&Path> {
    let dir = session_path.parent()?;
    if dir.file_name()? != "sessions" || dir.parent()?.file_name()? != ".rift" {
        return None;
    }
    dir.parent()?.parent()
}

/// How many of the newest session files `recall` scans.
const RECALL_SCAN_MAX: usize = 20;
/// Chars of context kept around each recall match.
const RECALL_WINDOW: usize = 160;

/// One keyword hit inside a saved session's transcript.
#[derive(Debug, Clone, PartialEq)]
pub struct RecallHit {
    /// Session file name (the id `/sessions` lists).
    pub session: String,
    /// Save time (unix seconds).
    pub saved_at: u64,
    /// Who said it — user / assistant / tool call: read / tool result.
    pub role: String,
    pub snippet: String,
}

/// Result of a recall search.
pub struct Recall {
    /// Session files actually searched (the newest [`RECALL_SCAN_MAX`]).
    pub scanned: usize,
    /// Session files present in total.
    pub available: usize,
    /// Hits, newest session first, at most `limit`.
    pub hits: Vec<RecallHit>,
}

/// Keyword search across this project's saved session transcripts
/// (`<cwd>/.rift/sessions`), newest sessions first. Compaction summaries are
/// lossy and a resumed session starts from a brief — this is the way back to
/// the exact wording, paths and commands those dropped.
pub fn recall(cwd: &Path, query: &str, limit: usize) -> Result<Recall> {
    let q = query.trim();
    if q.is_empty() {
        bail!("recall needs a non-empty query");
    }
    let re = regex::Regex::new(&format!("(?i){}", regex::escape(q))).context("bad recall query")?;
    let dir = sessions_dir_for(cwd);
    let mut files: Vec<(SystemTime, PathBuf)> = vec![];
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            if !is_session_file(&entry) {
                continue;
            }
            let Ok(modified) = entry.metadata().and_then(|m| m.modified()) else {
                continue;
            };
            files.push((modified, entry.path()));
        }
    }
    files.sort_by_key(|(t, _)| std::cmp::Reverse(*t));
    let available = files.len();
    let mut sessions: Vec<(u64, String, Vec<Message>)> = vec![];
    for (_, path) in files.into_iter().take(RECALL_SCAN_MAX) {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(saved) = serde_json::from_str::<SavedSession>(&text) else {
            continue;
        };
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        sessions.push((saved.saved_at, name, saved.messages));
    }
    // The file mtime picks the scan set; `saved_at` orders the results.
    sessions.sort_by_key(|(t, _, _)| std::cmp::Reverse(*t));
    let scanned = sessions.len();
    let mut hits = vec![];
    'sessions: for (saved_at, name, messages) in sessions {
        for m in &messages {
            // System prompts and hidden context notes (anchors, summaries,
            // resume briefs) are derived text — hits there are noise.
            if m.role == Role::System || crate::compact::is_context_note(m) {
                continue;
            }
            let label = match m.role {
                Role::User => "user",
                Role::Assistant => "assistant",
                Role::Tool => "tool result",
                Role::System => continue,
            };
            if let Some(snippet) = around(&m.content, &re) {
                hits.push(RecallHit {
                    session: name.clone(),
                    saved_at,
                    role: label.into(),
                    snippet,
                });
                if hits.len() >= limit {
                    break 'sessions;
                }
            }
            // File paths and commands mostly live in tool-call arguments.
            if m.role == Role::Assistant {
                for call in &m.tool_calls {
                    let args = serde_json::to_string(&call.function.arguments).unwrap_or_default();
                    let text = format!("{} {args}", call.function.name);
                    if let Some(snippet) = around(&text, &re) {
                        hits.push(RecallHit {
                            session: name.clone(),
                            saved_at,
                            role: format!("tool call: {}", call.function.name),
                            snippet,
                        });
                        if hits.len() >= limit {
                            break 'sessions;
                        }
                    }
                }
            }
        }
    }
    Ok(Recall {
        scanned,
        available,
        hits,
    })
}

/// A single-line excerpt around the first match, or None when absent.
fn around(text: &str, re: &regex::Regex) -> Option<String> {
    if text.is_empty() {
        return None;
    }
    let m = re.find(text)?;
    let total = text.chars().count();
    let start = text[..m.start()]
        .chars()
        .count()
        .saturating_sub(RECALL_WINDOW);
    let end = (text[..m.end()].chars().count() + RECALL_WINDOW).min(total);
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.extend(text.chars().skip(start).take(end - start));
    if end < total {
        out.push('…');
    }
    // Whitespace runs (multi-line tool outputs) collapse to one line.
    Some(out.split_whitespace().collect::<Vec<_>>().join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rift_provider::{ToolCall, ToolCallFunction};

    fn call(name: &str, id: Option<&str>) -> ToolCall {
        ToolCall {
            id: id.map(str::to_string),
            function: ToolCallFunction {
                index: None,
                name: name.into(),
                arguments: Default::default(),
            },
        }
    }

    fn tool_result(name: &str, id: Option<&str>) -> Message {
        let mut m = Message::tool_result(name, "ok");
        m.tool_call_id = id.map(str::to_string);
        m
    }

    #[test]
    fn cap_history_drops_whole_turns_from_the_front() {
        // 6 turns of ~3MB each (user + assistant tool call + tool result):
        // well past the 10MB cap, so the front turns must go.
        let big = "x".repeat(3 * 1024 * 1024);
        let mut messages = vec![Message::system("sys")];
        for i in 0..6 {
            messages.push(Message::user(format!("turn {i}")));
            let mut a = Message::user(big.clone());
            a.role = Role::Assistant;
            a.tool_calls = vec![call("read", Some(&format!("c{i}")))];
            messages.push(a);
            messages.push(tool_result("read", Some(&format!("c{i}"))));
        }

        let capped = cap_history(&messages);
        let size = serde_json::to_vec(&capped).unwrap().len();
        assert!(size <= MAX_SESSION_BYTES, "still {size} bytes");
        // System prompt survives; the cut lands on a turn boundary, so no
        // orphaned assistant call or role=tool result leads the history.
        assert_eq!(capped[0].role, Role::System);
        assert_eq!(capped[1].role, Role::User);
        // The most recent turn is always kept.
        assert!(capped.iter().any(|m| m.content == "turn 5"));
        assert!(!capped.iter().any(|m| m.content == "turn 0"));

        // Small histories come back untouched.
        let small = vec![Message::system("sys"), Message::user("hi")];
        assert_eq!(cap_history(&small).len(), 2);
    }

    #[test]
    fn normalize_backfills_ids_and_pairs_results() {
        let mut assistant = Message::user(""); // shape below overrides role
        assistant.role = Role::Assistant;
        assistant.tool_calls = vec![call("read", None), call("grep", None)];
        let mut messages = vec![
            Message::system("sys"),
            Message::user("do it"),
            assistant,
            tool_result("read", None),
            tool_result("grep", None),
        ];
        normalize_tool_call_ids(&mut messages);

        let ids: Vec<String> = messages[2]
            .tool_calls
            .iter()
            .map(|c| c.id.clone().unwrap())
            .collect();
        assert_eq!(ids.len(), 2);
        assert_ne!(ids[0], ids[1]);
        // Each result answers the call with the matching name.
        assert_eq!(messages[3].tool_call_id.as_deref(), Some(ids[0].as_str()));
        assert_eq!(messages[4].tool_call_id.as_deref(), Some(ids[1].as_str()));
    }

    fn call_with_path(name: &str, path: &str) -> ToolCall {
        let mut args = serde_json::Map::new();
        args.insert("path".into(), serde_json::Value::String(path.into()));
        ToolCall {
            id: None,
            function: ToolCallFunction {
                index: None,
                name: name.into(),
                arguments: args,
            },
        }
    }

    fn assistant_calling(calls: Vec<ToolCall>) -> Message {
        let mut m = Message::user("");
        m.role = Role::Assistant;
        m.tool_calls = calls;
        m
    }

    #[test]
    fn resume_brief_indexes_prior_exploration() {
        let messages = vec![
            Message::system("sys"),
            Message::user("improve the proposal"),
            assistant_calling(vec![
                call_with_path("read", "proposal.md"),
                call_with_path("outline", "deck.md"),
                call_with_path("read", "proposal.md"), // duplicate — listed once
                call_with_path("grep", "."),
            ]),
            Message::tool_result("read", "contents"),
            assistant_calling(vec![call_with_path("edit", "proposal.md")]),
        ];
        let brief = resume_brief(&messages).unwrap();
        assert!(brief.starts_with(RESUME_BRIEF_PREFIX));
        // Once in the read list, once in the edited list — the duplicate
        // read collapsed.
        assert_eq!(brief.matches("proposal.md").count(), 2);
        assert!(brief.contains("deck.md"));
        assert!(brief.contains("1 directory/search lookups"));
        // Nothing was pruned, so the elision warning stays out.
        assert!(!brief.contains("Some older tool outputs"));

        // Chat-only history: nothing was explored, nothing to protect.
        assert!(resume_brief(&[Message::system("s"), Message::user("hi")]).is_none());
    }

    #[test]
    fn resume_brief_caps_file_lists_and_flags_elisions() {
        let paths: Vec<String> = (0..25).map(|i| format!("src/file{i}.rs")).collect();
        let mut pruned = Message::tool_result(
            "read",
            format!(
                "head\n{}5000 bytes to save context; re-run the tool if you need this again]",
                crate::compact::ELIDE_NOTE
            ),
        );
        pruned.tool_call_id = Some("c0".into());
        let messages = vec![
            Message::user("go"),
            assistant_calling(paths.iter().map(|p| call_with_path("read", p)).collect()),
            pruned,
        ];
        let brief = resume_brief(&messages).unwrap();
        assert!(brief.contains("file19.rs"));
        assert!(
            !brief.contains("file20.rs"),
            "list must cap at {BRIEF_MAX_LISTED}"
        );
        assert!(brief.contains("(+5 more)"));
        assert!(brief.contains("Some older tool outputs"));
    }

    #[test]
    fn resume_and_load_strip_stale_briefs() {
        let dir = std::env::temp_dir().join(format!("rift-brief-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("stale.json");
        let store = SessionStore::at(path.clone());
        let messages = vec![
            Message::user("hi"),
            Message::user(format!(
                "{RESUME_BRIEF_PREFIX} note from an earlier restart"
            )),
        ];
        store.save("m", "/tmp", &messages, &[]).unwrap();

        let (_, saved, notice) = SessionStore::resume(path.clone());
        assert!(notice.is_none());
        assert_eq!(
            saved.messages.len(),
            1,
            "stale brief must be dropped on resume"
        );
        assert_eq!(saved.messages[0].content, "hi");

        let loaded = SessionStore::load(&path).unwrap();
        assert_eq!(loaded.messages.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resume_is_lenient_on_empty_missing_and_corrupt_files() {
        let dir = std::env::temp_dir().join(format!("rift-resume-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        // Empty file — the exact /restart-before-first-turn shape (session
        // files are reserved empty at startup). Must resume fresh, not die
        // with "EOF while parsing a value".
        let empty = dir.join("empty.json");
        std::fs::write(&empty, "").unwrap();
        let (store, saved, notice) = SessionStore::resume(empty.clone());
        assert_eq!(store.path(), empty.as_path());
        assert!(saved.messages.is_empty());
        assert!(saved.plan.is_empty());
        assert!(notice.unwrap().contains("no saved turns"));

        // Missing file — fresh at the same path.
        let missing = dir.join("missing.json");
        let (_, saved, notice) = SessionStore::resume(missing);
        assert!(saved.messages.is_empty());
        assert!(notice.unwrap().contains("not found"));

        // Corrupt file — backed up, never silently overwritten.
        let corrupt = dir.join("corrupt.json");
        std::fs::write(&corrupt, "{definitely not json").unwrap();
        let (store, saved, notice) = SessionStore::resume(corrupt.clone());
        assert!(saved.messages.is_empty());
        assert!(notice.unwrap().contains("unreadable"));
        assert_eq!(store.path(), corrupt.as_path());
        let backup = corrupt.with_extension("json.corrupt");
        assert_eq!(
            std::fs::read_to_string(&backup).unwrap(),
            "{definitely not json"
        );
        assert!(!corrupt.exists(), "corrupt original moved aside");

        // A valid file round-trips with no notice.
        let good = dir.join("good.json");
        let store = SessionStore::at(good.clone());
        store
            .save("m", "/tmp", &[Message::user("hello")], &[])
            .unwrap();
        let (_, saved, notice) = SessionStore::resume(good);
        assert_eq!(saved.messages.len(), 1);
        assert!(notice.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A saved session with an arbitrary `cwd` — the legacy import matches on
    /// that field alone, so tests need to plant sessions from other projects.
    fn write_session(dir: &Path, name: &str, cwd: &str, body: &str) {
        std::fs::create_dir_all(dir).unwrap();
        let saved = SavedSession {
            model: "m".into(),
            saved_at: 0,
            cwd: cwd.into(),
            messages: vec![Message::user(body)],
            plan: vec![],
        };
        std::fs::write(dir.join(name), serde_json::to_vec_pretty(&saved).unwrap()).unwrap();
    }

    fn import_dir(tag: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!("rift-import-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        base
    }

    #[test]
    fn legacy_import_copies_only_this_projects_sessions() {
        let base = import_dir("match");
        let legacy = base.join("legacy");
        let project = base.join("proj/.rift/sessions");
        let cwd = base.join("proj");
        let cwd = cwd.to_str().unwrap();

        write_session(&legacy, "100.json", cwd, "mine");
        write_session(&legacy, "200.json", "/somewhere/else", "not mine");
        std::fs::write(legacy.join("300.json"), "").unwrap(); // reserved, never written
        std::fs::write(legacy.join("400.json.corrupt"), "{not json").unwrap();
        std::fs::write(legacy.join("notes.txt"), "ignore me").unwrap();

        assert_eq!(import_legacy_sessions(&project, &legacy, Path::new(cwd)), 1);
        // Copy, not move: the original stays put.
        assert!(legacy.join("100.json").exists());
        assert_eq!(
            std::fs::read_to_string(project.join("100.json")).unwrap(),
            std::fs::read_to_string(legacy.join("100.json")).unwrap()
        );
        assert!(!project.join("200.json").exists());
        // Idempotent — nothing left to import.
        assert_eq!(import_legacy_sessions(&project, &legacy, Path::new(cwd)), 0);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn legacy_import_skips_projects_that_already_have_sessions() {
        let base = import_dir("guard");
        let legacy = base.join("legacy");
        let project = base.join("proj/.rift/sessions");
        let cwd = base.join("proj");
        let cwd = cwd.to_str().unwrap();

        write_session(&legacy, "100.json", cwd, "old");
        write_session(&project, "999.json", cwd, "current");
        import_legacy_once(&project, &legacy, Path::new(cwd));
        assert!(
            !project.join("100.json").exists(),
            "a live project never re-imports"
        );

        // A dir holding only the startup's zero-byte reservation is NOT a live
        // project yet — that is the first-run shape the import must still serve.
        // (Brand-new means no dir at all, which must behave the same way.)
        let fresh = base.join("fresh/.rift/sessions");
        let fresh_cwd = base.join("fresh");
        let fresh_cwd = fresh_cwd.to_str().unwrap();
        std::fs::create_dir_all(&fresh).unwrap();
        std::fs::write(fresh.join("111.json"), "").unwrap();
        write_session(&legacy, "101.json", fresh_cwd, "mine");
        import_legacy_once(&fresh, &legacy, Path::new(fresh_cwd));
        assert!(fresh.join("101.json").exists());

        let blank = base.join("blank/.rift/sessions");
        let blank_cwd = base.join("blank");
        let blank_cwd = blank_cwd.to_str().unwrap();
        write_session(&legacy, "102.json", blank_cwd, "mine");
        import_legacy_once(&blank, &legacy, Path::new(blank_cwd));
        assert!(
            blank.join("102.json").exists(),
            "no dir yet is still a first run"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn normalize_keeps_existing_ids_untouched() {
        let mut assistant = Message::user("");
        assistant.role = Role::Assistant;
        assistant.tool_calls = vec![call("read", Some("srv_1")), call("read", None)];
        let mut messages = vec![
            assistant,
            tool_result("read", Some("srv_1")),
            tool_result("read", None),
        ];
        normalize_tool_call_ids(&mut messages);

        assert_eq!(messages[0].tool_calls[0].id.as_deref(), Some("srv_1"));
        let synthesized = messages[0].tool_calls[1].id.clone().unwrap();
        assert_eq!(messages[1].tool_call_id.as_deref(), Some("srv_1"));
        // The id-less result pairs with the remaining (synthesized) call.
        assert_eq!(
            messages[2].tool_call_id.as_deref(),
            Some(synthesized.as_str())
        );
    }

    #[test]
    fn plan_round_trips_and_older_files_still_load() {
        let dir = std::env::temp_dir().join(format!("rift-plan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let path = dir.join("with-plan.json");
        let store = SessionStore::at(path.clone());
        let plan = vec![
            crate::tools::PlanItem {
                text: "step one".into(),
                done: true,
            },
            crate::tools::PlanItem {
                text: "step two".into(),
                done: false,
            },
        ];
        store
            .save("m", "/tmp", &[Message::user("hi")], &plan)
            .unwrap();
        let (_, resumed, _) = SessionStore::resume(path.clone());
        assert_eq!(resumed.plan.len(), 2);
        assert!(resumed.plan[0].done);
        assert_eq!(resumed.plan[1].text, "step two");
        assert_eq!(SessionStore::load(&path).unwrap().plan.len(), 2);

        // A session file written before plans were persisted has no `plan`
        // key and must still load.
        let old = dir.join("old.json");
        std::fs::write(
            &old,
            r#"{"model":"m","saved_at":0,"cwd":"/tmp","messages":[{"role":"user","content":"hi"}]}"#,
        )
        .unwrap();
        let (_, resumed, notice) = SessionStore::resume(old);
        assert!(notice.is_none());
        assert!(resumed.plan.is_empty());
        assert_eq!(resumed.messages.len(), 1);

        // Empty plan is omitted from the JSON, keeping files unchanged in shape.
        let bare = dir.join("bare.json");
        SessionStore::at(bare.clone())
            .save("m", "/tmp", &[Message::user("hi")], &[])
            .unwrap();
        let raw = std::fs::read_to_string(&bare).unwrap();
        assert!(!raw.contains("\"plan\""));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Write a session file at an explicit `saved_at` into a project root's
    /// `.rift/sessions/` — the layout `recall` searches.
    fn save_session(root: &Path, name: &str, saved_at: u64, messages: Vec<Message>) {
        let dir = root.join(".rift/sessions");
        std::fs::create_dir_all(&dir).unwrap();
        let saved = SavedSession {
            model: "m".into(),
            saved_at,
            cwd: root.to_str().unwrap().into(),
            messages,
            plan: vec![],
        };
        std::fs::write(dir.join(name), serde_json::to_vec_pretty(&saved).unwrap()).unwrap();
    }

    #[test]
    fn recall_finds_details_across_saved_sessions() {
        let root = std::env::temp_dir().join(format!("rift-recall-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);

        let mut old = vec![
            Message::system("sys"),
            Message::user("the deploy key rotation"),
            Message::tool_result("bash", "run: RIFT_ALLOW_ROTATE=1 cargo run -- rotate-keys"),
        ];
        let mut call = Message::user("");
        call.role = Role::Assistant;
        call.tool_calls = vec![call_with_path("edit", "src/deploy/rotate.rs")];
        old.push(call);
        save_session(&root, "100.json", 1000, old);

        let new = vec![
            Message::system("sys"),
            Message::user("now check the deploys"),
            Message::user(format!(
                "{}. Summary:]\nrotated the keys already",
                crate::compact::SUMMARY_PREFIX
            )),
        ];
        save_session(&root, "200.json", 2000, new);

        // Case-insensitive, and it reaches INSIDE tool results and tool-call
        // arguments (where paths and commands live).
        let r = recall(&root, "ROTATE", 5).unwrap();
        assert_eq!((r.scanned, r.available), (2, 2));
        assert_eq!(r.hits.len(), 2);
        assert!(r.hits.iter().all(|h| h.session == "100.json"));
        assert_eq!(r.hits[0].role, "tool result");
        assert!(r.hits[0].snippet.contains("RIFT_ALLOW_ROTATE=1"));
        assert_eq!(r.hits[1].role, "tool call: edit");
        assert!(r.hits[1].snippet.contains("src/deploy/rotate.rs"));

        // Newest session first.
        let r = recall(&root, "deploy", 5).unwrap();
        assert_eq!(r.hits[0].session, "200.json");
        assert!(r.hits.iter().any(|h| h.session == "100.json"));

        // Hidden context notes are skipped: the phrase only exists inside the
        // compaction summary, so it must not match.
        assert!(recall(&root, "rotated the keys already", 5)
            .unwrap()
            .hits
            .is_empty());

        // The limit caps the hit list; an empty query is an error.
        assert_eq!(recall(&root, "deploy", 1).unwrap().hits.len(), 1);
        assert!(recall(&root, "   ", 5).is_err());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cap_history_keeps_leading_context_notes() {
        let big = "x".repeat(3 * 1024 * 1024);
        let anchor = Message::user(format!(
            "{}\n\noriginal goal",
            crate::compact::TASK_ANCHOR_PREFIX
        ));
        let summary = Message::user(format!(
            "{}. Summary:]\ncompressed",
            crate::compact::SUMMARY_PREFIX
        ));
        let mut messages = vec![Message::system("sys"), anchor.clone(), summary.clone()];
        for i in 0..6 {
            messages.push(Message::user(format!("turn {i}")));
            let mut a = Message::user(big.clone());
            a.role = Role::Assistant;
            messages.push(a);
        }

        let capped = cap_history(&messages);
        let size = serde_json::to_vec(&capped).unwrap().len();
        assert!(size <= MAX_SESSION_BYTES, "still {size} bytes");
        // The anchor and summary survive a cap that dropped whole turns.
        assert_eq!(capped[0].role, Role::System);
        assert_eq!(capped[1].content, anchor.content);
        assert_eq!(capped[2].content, summary.content);
        assert!(!capped.iter().any(|m| m.content == "turn 0"));
        assert!(capped.iter().any(|m| m.content == "turn 5"));
    }

    #[test]
    fn task_brief_rides_along_with_saves() {
        let root = std::env::temp_dir().join(format!("rift-briefsave-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join(".rift/sessions");
        std::fs::create_dir_all(&dir).unwrap();
        let store = SessionStore::at(dir.join("x.json"));
        let plan = vec![crate::tools::PlanItem {
            text: "ship it".into(),
            done: false,
        }];
        store
            .save(
                "m",
                "/tmp",
                &[Message::system("s"), Message::user("make it fast")],
                &plan,
            )
            .unwrap();

        let brief = std::fs::read_to_string(root.join(".rift/task.md")).unwrap();
        assert!(brief.contains("make it fast"));
        assert!(brief.contains("- [ ] 1. ship it"));

        // A cleared session removes the brief — no stale task on disk.
        store
            .save("m", "/tmp", &[Message::system("s")], &[])
            .unwrap();
        assert!(!root.join(".rift/task.md").exists());

        // Stores outside a `<root>/.rift/sessions/` layout never write a brief.
        let stray = std::env::temp_dir().join(format!("rift-briefstray-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&stray);
        std::fs::create_dir_all(&stray).unwrap();
        SessionStore::at(stray.join("s.json"))
            .save("m", "/tmp", &[Message::user("hi")], &[])
            .unwrap();
        assert!(!stray.join(".rift").exists());

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&stray);
    }
}
