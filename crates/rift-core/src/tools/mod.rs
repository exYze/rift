//! Built-in tool set. Limits mirror what battle-tested agents use (opencode):
//! reads capped at 2000 lines / 50KB, grep at 100 matches, bash output at 30KB
//! — all to protect the model's context window, which is the scarcest resource
//! on local models.

mod bash;
mod checkpoint;
mod control;
mod diff;
mod fs;
mod net;
mod search;

pub use bash::builtin_bash_deny;
pub(crate) use checkpoint::PendingSnapshot;
pub use checkpoint::{Mechanism, Restore};
pub use control::AskUserTool;
pub use diff::{diff_segments, preview_diff, DiffSegment};

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use rift_provider::ToolDef;
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

use bash::{shell_command, wrap_sandbox, BashTool, BASH_DENY_BUILTIN};
use control::{DecideTool, PlanTool, RememberTool, TaskTool};
use fs::{EditTool, ReadTool, WriteTool};
use net::{FetchTool, WebSearchTool};
use search::{GlobTool, GrepTool, LsTool, OutlineTool, RepoMapTool};

#[cfg(test)]
use bash::{looks_like_server_command, SERVER_PROBE_SECS};
#[cfg(test)]
use net::html_to_text;

/// One file mutation made by the write/edit tools, with enough state to
/// restore the file to how it was before (`prior` = None means the file
/// didn't exist). Prior content is kept as raw bytes so overwriting a
/// non-UTF-8 file (binary, UTF-16 — common on Windows) stays undoable.
#[derive(Debug, Clone)]
pub struct EditRecord {
    pub path: PathBuf,
    pub prior: Option<Vec<u8>>,
    pub turn: u64,
}

/// A clarifying question from the model (the `ask_user` tool), answered by
/// whatever frontend is attached. `choices` empty = free-text answer.
pub struct AskRequest {
    pub question: String,
    /// Supporting lines shown above the question — approval prompts put the
    /// pending diff here, rendered with diff coloring. Empty = none.
    pub detail: Vec<String>,
    pub choices: Vec<String>,
    pub reply: tokio::sync::oneshot::Sender<String>,
}

/// A proposed file mutation offered to a frontend for interactive diff
/// review (the VS Code inline diff with per-hunk accept/reject). Installed
/// via [`ToolCtx::set_edit_review`]; when present it replaces the plain
/// approval prompt for write/edit.
pub struct EditReviewRequest {
    /// Which tool proposed it: "edit" or "write".
    pub tool: String,
    pub path: PathBuf,
    /// Current file content; empty for a new file.
    pub old: String,
    /// Proposed content.
    pub new: String,
    pub reply: tokio::sync::oneshot::Sender<EditReviewReply>,
}

pub enum EditReviewReply {
    /// Write this content — the full proposal, or the reviewer's
    /// accepted-hunk subset of it.
    Apply(String),
    Deny,
}

/// One step of the model's self-declared task checklist (the `plan` tool).
#[derive(Debug, Clone)]
pub struct PlanItem {
    pub text: String,
    pub done: bool,
}

#[derive(Clone)]
pub struct ToolCtx {
    pub cwd: PathBuf,
    /// Granular permission rules (allow/ask/deny `Tool(pattern)` entries,
    /// with the built-in bash deny list and the legacy bash_allow/bash_deny
    /// globs folded in). Deny always wins; see crate::permissions.
    rules: std::sync::Arc<std::sync::Mutex<crate::permissions::RuleSet>>,
    journal: std::sync::Arc<std::sync::Mutex<Vec<EditRecord>>>,
    /// Working-tree snapshots per turn (see tools/checkpoint.rs): what lets
    /// /undo and /rewind cover bash-made changes. Empty unless a frontend
    /// called `enable_snapshots`.
    checkpoints: std::sync::Arc<std::sync::Mutex<checkpoint::Checkpoints>>,
    turn: std::sync::Arc<std::sync::atomic::AtomicU64>,
    ask: Option<tokio::sync::mpsc::UnboundedSender<AskRequest>>,
    plan: std::sync::Arc<std::sync::Mutex<Vec<PlanItem>>>,
    /// Approval mode: mutating tools (write/edit/bash) pause for a y/n.
    /// Atomic so /approve and /config reload can flip it mid-session.
    approve: std::sync::Arc<std::sync::atomic::AtomicBool>,
    approved_kinds: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    /// Session-wide background task registry (bash run_in_background and
    /// background sub-agents). Shared into sub-agent ctxs so all tasks land
    /// in one table the frontend and the task tool both see.
    bg: crate::tasks::BgTasks,
    /// Provider handle for the `agent` tool. Installed by the frontend on the
    /// ROOT ctx only; sub-agent ctxs get None, which is what stops recursion.
    subagent: std::sync::Arc<std::sync::RwLock<Option<crate::subagent::SubAgentHandle>>>,
    /// post_edit hook commands (config `hooks`, project ones trust-gated);
    /// run after every successful write/edit, failures fed to the model.
    hooks: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    /// Sandbox wrapper template ({cmd}/{cwd} placeholders) every bash
    /// invocation routes through; None = run directly.
    bash_wrapper: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    /// Built-in sandbox settings (config `permissions.sandbox`): when on,
    /// shell commands run confined at the OS level or not at all. Shared
    /// into sub-agent ctxs like the wrapper. See crate::sandbox.
    sandbox: std::sync::Arc<std::sync::Mutex<crate::sandbox::SandboxPolicy>>,
    /// Interactive diff-review channel (the VS Code inline diff): when
    /// installed, write/edit proposals route here instead of the plain
    /// approval prompt. Shared into sub-agent ctxs like `ask`.
    edit_review: std::sync::Arc<
        std::sync::Mutex<Option<tokio::sync::mpsc::UnboundedSender<EditReviewRequest>>>,
    >,
    /// SearXNG endpoint for the web_search tool; None = search unavailable.
    search_url: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    /// TypeSafe System One client for the `decide` tool; None = no API key
    /// configured, which leaves the tool registered but inert (it explains
    /// how to enable it rather than erroring cryptically).
    typesafe:
        std::sync::Arc<std::sync::Mutex<Option<std::sync::Arc<rift_typesafe::TypeSafeClient>>>>,
    /// Shared LSP manager: per-language diagnostics servers queried after
    /// write/edit. None = disabled or never installed — the edit result is
    /// then byte-identical to a no-LSP session.
    lsp: std::sync::Arc<std::sync::Mutex<Option<std::sync::Arc<crate::lsp::LspManager>>>>,
    /// ± preview of the change the LAST successful write/edit applied. The
    /// agent loop takes it right after the call and surfaces it as an
    /// EditDiff event, so frontends can show what actually changed.
    last_diff: LastDiffSlot,
}

/// What the most recent successful write/edit applied: the capped ± preview
/// every frontend shows, plus the full before/after text for frontends that
/// render their own diff (ACP's `diff` tool-call content).
#[derive(Debug, Clone)]
pub struct AppliedEdit {
    pub path: PathBuf,
    /// Capped ± preview lines.
    pub diff: Vec<String>,
    /// The file's text before the change; None = the file was created.
    pub old: Option<String>,
    /// The text that was written.
    pub new: String,
}

/// The most recent write/edit, until the agent loop takes it.
type LastDiffSlot = std::sync::Arc<std::sync::Mutex<Option<AppliedEdit>>>;

/// The "always allow" pattern offered for a command: program + subcommand
/// when the second token looks like one (`git push …` → `git push *`),
/// otherwise just the program (`python x.py` → `python *`). Deliberately
/// prefix-shaped — narrow enough to mean something, broad enough to stop
/// re-prompting on every flag variation.
fn allow_pattern_for(command: &str) -> String {
    let mut it = command.split_whitespace();
    match (it.next(), it.next()) {
        (Some(a), Some(b)) if !b.starts_with('-') && !b.contains(['/', '\\', '.', '=']) => {
            format!("{a} {b} *")
        }
        (Some(a), _) => format!("{a} *"),
        _ => "*".into(),
    }
}

impl ToolCtx {
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self::with_extra_deny(cwd, &[])
    }

    /// `extra_deny`: additional bash glob patterns from user config.
    pub fn with_extra_deny(cwd: impl Into<PathBuf>, extra_deny: &[String]) -> Self {
        let perms = crate::config::Permissions {
            bash_deny: extra_deny.to_vec(),
            ..Default::default()
        };
        let rules = crate::permissions::RuleSet::compile(&perms, BASH_DENY_BUILTIN, &mut vec![]);
        Self {
            cwd: cwd.into(),
            rules: std::sync::Arc::new(std::sync::Mutex::new(rules)),
            journal: std::sync::Arc::new(std::sync::Mutex::new(vec![])),
            checkpoints: Default::default(),
            turn: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            ask: None,
            plan: std::sync::Arc::new(std::sync::Mutex::new(vec![])),
            approve: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            approved_kinds: std::sync::Arc::new(std::sync::Mutex::new(
                std::collections::HashSet::new(),
            )),
            bg: crate::tasks::BgTasks::default(),
            subagent: std::sync::Arc::new(std::sync::RwLock::new(None)),
            hooks: std::sync::Arc::new(std::sync::Mutex::new(vec![])),
            bash_wrapper: std::sync::Arc::new(std::sync::Mutex::new(None)),
            sandbox: std::sync::Arc::new(std::sync::Mutex::new(
                crate::sandbox::SandboxPolicy::default(),
            )),
            edit_review: std::sync::Arc::new(std::sync::Mutex::new(None)),
            search_url: std::sync::Arc::new(std::sync::Mutex::new(None)),
            typesafe: std::sync::Arc::new(std::sync::Mutex::new(None)),
            lsp: std::sync::Arc::new(std::sync::Mutex::new(None)),
            last_diff: std::sync::Arc::new(std::sync::Mutex::new(None)),
        }
    }

    /// Record a just-applied write/edit (see `last_diff`): the ± preview
    /// and the full before/after text (`old` None = new file).
    fn record_last_diff(&self, path: &Path, diff: Vec<String>, old: Option<&str>, new: &str) {
        if let Ok(mut d) = self.last_diff.lock() {
            *d = Some(AppliedEdit {
                path: path.to_path_buf(),
                diff,
                old: old.map(str::to_string),
                new: new.to_string(),
            });
        }
    }

    /// Take the pending change preview, leaving None.
    pub fn take_last_diff(&self) -> Option<(PathBuf, Vec<String>)> {
        self.take_last_edit().map(|e| (e.path, e.diff))
    }

    /// Take the pending change with its full before/after text, leaving None.
    pub fn take_last_edit(&self) -> Option<AppliedEdit> {
        self.last_diff.lock().ok().and_then(|mut d| d.take())
    }

    /// Set/clear the SearXNG endpoint (startup, /search, /config reload).
    pub fn set_search_url(&self, url: Option<String>) {
        if let Ok(mut u) = self.search_url.lock() {
            *u = url
                .map(|u| u.trim_end_matches('/').to_string())
                .filter(|u| !u.is_empty());
        }
    }

    pub fn search_url(&self) -> Option<String> {
        self.search_url.lock().ok().and_then(|u| u.clone())
    }

    /// Install/clear the TypeSafe client (startup and /config reload).
    pub fn set_typesafe(&self, client: Option<std::sync::Arc<rift_typesafe::TypeSafeClient>>) {
        if let Ok(mut c) = self.typesafe.lock() {
            *c = client;
        }
    }

    pub fn typesafe(&self) -> Option<std::sync::Arc<rift_typesafe::TypeSafeClient>> {
        self.typesafe.lock().ok().and_then(|c| c.clone())
    }

    /// Install the LSP manager (startup; None disables).
    pub fn set_lsp(&self, mgr: Option<std::sync::Arc<crate::lsp::LspManager>>) {
        if let Ok(mut l) = self.lsp.lock() {
            *l = mgr;
        }
    }

    pub fn lsp(&self) -> Option<std::sync::Arc<crate::lsp::LspManager>> {
        self.lsp.lock().ok().and_then(|l| l.clone())
    }

    /// LSP diagnostics for a just-edited file, formatted for the tool
    /// result. None whenever anything is off/missing/slow — an LSP failure
    /// must never affect the edit itself.
    pub(crate) async fn lsp_diagnostics(&self, path: &Path, text: &str) -> Option<String> {
        self.lsp()?.diagnostics(path, text).await
    }

    /// Set/clear the sandbox wrapper (startup, /config reload).
    pub fn set_bash_wrapper(&self, wrapper: Option<String>) {
        if let Ok(mut w) = self.bash_wrapper.lock() {
            *w = wrapper.filter(|t| t.contains("{cmd}"));
        }
    }

    pub fn bash_wrapper(&self) -> Option<String> {
        self.bash_wrapper.lock().ok().and_then(|w| w.clone())
    }

    /// The command bash actually executes: the raw command (what the deny
    /// list and approval saw) routed through the sandbox wrapper when one
    /// is configured. The bash tool builds its process with `bash_command`;
    /// this is the wrapper substitution on its own, for the tests.
    #[cfg(test)]
    pub(crate) fn effective_command(&self, command: &str) -> String {
        match self.bash_wrapper() {
            Some(tpl) => wrap_sandbox(&tpl, command, &self.cwd),
            None => command.to_string(),
        }
    }

    /// Set the built-in sandbox policy. `set_permissions` does this as part
    /// of applying a config; this is for callers that carry a policy
    /// without one (swarm candidates, tests).
    pub fn set_sandbox(&self, policy: crate::sandbox::SandboxPolicy) {
        if let Ok(mut p) = self.sandbox.lock() {
            *p = policy;
        }
    }

    /// The built-in sandbox policy. A poisoned lock reads as the strictest
    /// answer available — sandbox on — never as "off".
    pub fn sandbox_policy(&self) -> crate::sandbox::SandboxPolicy {
        match self.sandbox.lock() {
            Ok(p) => p.clone(),
            Err(_) => crate::sandbox::SandboxPolicy::workspace(),
        }
    }

    /// The sandbox state as the user should see it (`/permissions`,
    /// startup): what is enforced on this machine, or why nothing is.
    pub fn sandbox_status(&self) -> crate::sandbox::Status {
        crate::sandbox::status(
            &self.sandbox_policy(),
            self.bash_wrapper().as_deref(),
            &self.cwd,
        )
    }

    /// `command` as a confined `sh -c` when the built-in sandbox is in
    /// effect. `Ok(None)` = it is not (sandbox off, or `bash_wrapper` set —
    /// the two are alternatives and the wrapper wins), so the caller spawns
    /// the way it always did. `Err` = the sandbox is on and cannot be
    /// enforced here: the command must NOT run. Every shell spawn rift
    /// makes on the model's behalf goes through this.
    pub(crate) fn sandboxed_command(
        &self,
        command: &str,
    ) -> Result<Option<tokio::process::Command>> {
        self.confine(command, self.bash_wrapper().is_some())
    }

    /// `sandboxed_command` with the wrapper question already answered, so
    /// a caller that read the wrapper acts on that one reading (a config
    /// reload in between must not open a gap where neither applies).
    fn confine(&self, command: &str, wrapper_set: bool) -> Result<Option<tokio::process::Command>> {
        use crate::sandbox::Plan;
        let policy = self.sandbox_policy();
        match crate::sandbox::plan(&policy, wrapper_set, &crate::sandbox::probe()) {
            Plan::Direct | Plan::Wrapper => Ok(None),
            Plan::Refuse(why) => bail!("{}", crate::sandbox::refusal(&policy, &why)),
            Plan::Confine(_) => crate::sandbox::confined_shell(&policy, &self.cwd, command)
                .map(Some)
                .map_err(|e| anyhow!("{}", crate::sandbox::refusal(&policy, &format!("{e:#}")))),
        }
    }

    /// The process the bash tool spawns for `command`, and whether it is
    /// confined by the built-in sandbox: through the wrapper when one is
    /// configured, else confined when the sandbox is on, else directly.
    /// (The deny list and approval already saw the RAW command.)
    pub(crate) fn bash_command(&self, command: &str) -> Result<(tokio::process::Command, bool)> {
        if let Some(tpl) = self.bash_wrapper() {
            return Ok((
                shell_command(&wrap_sandbox(&tpl, command, &self.cwd)),
                false,
            ));
        }
        Ok(match self.confine(command, false)? {
            Some(cmd) => (cmd, true),
            None => (shell_command(command), false),
        })
    }

    /// Replace the post_edit hook commands (startup, /config reload).
    pub fn set_post_edit_hooks(&self, hooks: &[String]) {
        if let Ok(mut h) = self.hooks.lock() {
            *h = hooks.to_vec();
        }
    }

    pub fn post_edit_hooks(&self) -> Vec<String> {
        self.hooks.lock().map(|h| h.clone()).unwrap_or_default()
    }

    /// The session's background task registry.
    pub fn bg(&self) -> &crate::tasks::BgTasks {
        &self.bg
    }

    /// Install the sub-agent handle (frontends call this once on the root
    /// ctx; it's what makes the `agent` tool usable).
    pub fn set_subagent(&self, handle: crate::subagent::SubAgentHandle) {
        if let Ok(mut h) = self.subagent.write() {
            *h = Some(handle);
        }
    }

    /// Update the live client/cfg ONLY where a handle is installed —
    /// run_turn calls this so /model & /host switches propagate without
    /// enabling delegation in ctxs that never had it (sub-agents, swarm
    /// candidates). The routing parts (factory, roles) are startup-fixed.
    pub fn refresh_subagent(
        &self,
        client: std::sync::Arc<dyn rift_provider::Provider>,
        cfg: crate::agent::AgentConfig,
    ) {
        if let Ok(mut h) = self.subagent.write() {
            if let Some(h) = h.as_mut() {
                h.client = client;
                h.cfg = cfg;
            }
        }
    }

    pub fn subagent_handle(&self) -> Option<crate::subagent::SubAgentHandle> {
        self.subagent.read().ok()?.clone()
    }

    /// The ctx a sub-agent works in: same cwd, permission policy (deny list,
    /// approval mode + one shared "always allow" set), ask channel, and task
    /// registry — but its own plan, undo journal, and NO sub-agent handle.
    pub fn subagent_ctx(&self) -> ToolCtx {
        ToolCtx {
            cwd: self.cwd.clone(),
            rules: self.rules.clone(),
            journal: std::sync::Arc::new(std::sync::Mutex::new(vec![])),
            // No snapshots of its own: it shares the parent's working tree,
            // so the parent's turn snapshots are what record its changes (a
            // background sub-agent is recorded only while a turn is running).
            checkpoints: Default::default(),
            turn: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1)),
            ask: self.ask.clone(),
            plan: std::sync::Arc::new(std::sync::Mutex::new(vec![])),
            approve: self.approve.clone(),
            approved_kinds: self.approved_kinds.clone(),
            bg: self.bg.clone(),
            subagent: std::sync::Arc::new(std::sync::RwLock::new(None)),
            // Sub-agents edit files too — the same verification applies.
            hooks: self.hooks.clone(),
            bash_wrapper: self.bash_wrapper.clone(),
            // One policy for the whole session: a sub-agent's commands are
            // confined exactly like the root's.
            sandbox: self.sandbox.clone(),
            // Sub-agent edits go through the same interactive diff review.
            edit_review: self.edit_review.clone(),
            // Research sub-agents search too.
            search_url: self.search_url.clone(),
            // Sub-agents get the same typed-decision budget as the root.
            typesafe: self.typesafe.clone(),
            // Sub-agent edits get the same diagnostics (same workspace root).
            lsp: self.lsp.clone(),
            // Own slot: a child's edits surface through its own loop.
            last_diff: std::sync::Arc::new(std::sync::Mutex::new(None)),
        }
    }

    /// Run the post_edit hooks after a successful write/edit. Returns a
    /// report to append to the tool result when any hook fails — that puts
    /// broken builds/tests in front of the model in the same tool result,
    /// so it fixes them before moving on. Successes only log.
    pub(crate) async fn run_post_edit_hooks(&self, edited: &Path) -> Option<String> {
        const HOOK_TIMEOUT_SECS: u64 = 120;
        const HOOK_OUTPUT_CAP: usize = 4000;
        let hooks = self.post_edit_hooks();
        if hooks.is_empty() {
            return None;
        }
        let mut failures = String::new();
        // Hooks that did not run at all because the sandbox is on and
        // cannot be enforced — reported, but not as a broken build.
        let mut refused = String::new();
        let mut any_confined = false;
        for hook in hooks {
            // Hooks never routed through bash_wrapper; with the built-in
            // sandbox on they are confined like any other command.
            let mut cmd = match self.sandboxed_command(&hook) {
                Ok(Some(cmd)) => {
                    any_confined = true;
                    cmd
                }
                Ok(None) => shell_command(&hook),
                Err(e) => {
                    refused.push_str(&format!("\n\n[post-edit hook NOT RUN: {hook}]\n{e:#}"));
                    continue;
                }
            };
            cmd.current_dir(&self.cwd)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .kill_on_drop(true);
            let outcome = async {
                let out = cmd.output().await?;
                anyhow::Ok(out)
            };
            let result =
                tokio::time::timeout(Duration::from_secs(HOOK_TIMEOUT_SECS), outcome).await;
            match result {
                Ok(Ok(out)) if out.status.success() => {
                    self.bg
                        .emit(crate::agent::AgentEvent::Info(format!("hook ✓ {hook}")));
                }
                Ok(Ok(out)) => {
                    self.bg
                        .emit(crate::agent::AgentEvent::Info(format!("hook ✗ {hook}")));
                    let mut text = String::new();
                    text.push_str(&strip_ansi(&String::from_utf8_lossy(&out.stdout)));
                    let err = strip_ansi(&String::from_utf8_lossy(&out.stderr));
                    if !err.trim().is_empty() {
                        if !text.trim().is_empty() {
                            text.push('\n');
                        }
                        text.push_str(&err);
                    }
                    failures.push_str(&format!(
                        "\n\n[post-edit hook FAILED (exit {}): {hook}]\n{}",
                        out.status.code().unwrap_or(-1),
                        truncate_middle(text.trim(), HOOK_OUTPUT_CAP)
                    ));
                }
                Ok(Err(e)) => {
                    failures.push_str(&format!(
                        "\n\n[post-edit hook FAILED to run: {hook}]\n{e:#}"
                    ));
                }
                Err(_) => {
                    failures.push_str(&format!(
                        "\n\n[post-edit hook TIMED OUT after {HOOK_TIMEOUT_SECS}s: {hook}]"
                    ));
                }
            }
        }
        if failures.is_empty() && refused.is_empty() {
            return None;
        }
        let mut report = format!("{failures}{refused}");
        if !failures.is_empty() {
            if any_confined {
                if let Some(hint) = crate::sandbox::denial_hint(&failures, &self.cwd) {
                    report.push_str(&format!("\n\n{hint}"));
                }
            }
            report.push_str(&format!(
                "\n\nThe edit to {} is applied, but the checks above now fail — fix them before moving on.",
                edited.display()
            ));
        } else {
            report.push_str(&format!(
                "\n\nThe edit to {} is applied. Its post-edit checks did not run — that is the \
                 sandbox configuration, not your edit; tell the user and carry on.",
                edited.display()
            ));
        }
        Some(report)
    }

    /// Require user approval before write/edit/bash execute. Only effective
    /// when an interactive frontend is attached via `with_interaction`.
    pub fn with_approval(self, approve: bool) -> Self {
        self.set_approval(approve);
        self
    }

    /// Flip approval mode at runtime (/approve, /config reload).
    pub fn set_approval(&self, on: bool) {
        self.approve.store(on, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn approval_enabled(&self) -> bool {
        self.approve.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Rebuild the whole rule set from config (startup, /config reload),
    /// and apply the config's built-in sandbox policy with it — one call,
    /// so no caller can load new rules and leave a stale sandbox setting
    /// behind. Returned warnings name any malformed rules that were skipped.
    pub fn set_permissions(&self, perms: &crate::config::Permissions) -> Vec<String> {
        let mut warnings = vec![];
        let rules = crate::permissions::RuleSet::compile(perms, BASH_DENY_BUILTIN, &mut warnings);
        if let Ok(mut r) = self.rules.lock() {
            *r = rules;
        }
        self.set_sandbox(perms.sandbox_policy());
        warnings
    }

    /// Add one bash allow pattern at runtime (the "always allow" choice).
    pub fn add_allow_pattern(&self, pattern: &str) {
        self.add_allow_rule(&format!("Bash({pattern})"));
    }

    /// Add one `Tool(pattern)` allow rule at runtime.
    pub fn add_allow_rule(&self, rule: &str) {
        if let Ok(mut r) = self.rules.lock() {
            r.add_allow(rule);
        }
    }

    /// The active user rules — (allow, ask, deny), built-ins excluded — for
    /// /permissions.
    pub fn permission_rules(&self) -> (Vec<String>, Vec<String>, Vec<String>) {
        self.rules
            .lock()
            .map(|r| r.user_rules())
            .unwrap_or_default()
    }

    /// The active allow rules (for /yolo's summary line).
    pub fn user_allow_patterns(&self) -> Vec<String> {
        self.permission_rules().0
    }

    /// What the rules say about a path-taking tool call; None = no rule.
    fn path_decision(
        &self,
        tool: &str,
        path: &Path,
    ) -> Option<(crate::permissions::Decision, String)> {
        self.rules.lock().ok()?.decide_path(tool, path, &self.cwd)
    }

    /// A copy of the current rules, for blocking walkers (grep/glob) that
    /// filter files off the async runtime.
    pub(crate) fn rules_snapshot(&self) -> crate::permissions::RuleSet {
        self.rules.lock().map(|r| r.clone()).unwrap_or_default()
    }

    /// Deny-rule enforcement for read-side tools (read/ls/grep/glob/outline)
    /// — `Read(~/.ssh/**)` blocks before the resource is touched. Allow/ask
    /// rules don't apply to reads (they never prompt).
    pub(crate) fn check_read_allowed(&self, tool: &str, path: &Path) -> Result<()> {
        if let Some((crate::permissions::Decision::Deny, rule)) = self.path_decision(tool, path) {
            bail!("{} blocked by permission rule '{rule}'", path.display());
        }
        Ok(())
    }

    /// Deny-rule gate for listing a directory: denied when the directory
    /// itself OR its arbitrary children are covered — `Read(secrets/**)`
    /// must refuse `ls secrets`, not just reads inside it.
    pub(crate) fn check_list_allowed(&self, tool: &str, dir: &Path) -> Result<()> {
        self.check_read_allowed(tool, dir)?;
        // A probe child no real rule names specifically: any `dir/**`-shaped
        // deny matches it, a single-file deny doesn't.
        if let Some((crate::permissions::Decision::Deny, rule)) =
            self.path_decision(tool, &dir.join("\u{1}"))
        {
            bail!("{} blocked by permission rule '{rule}'", dir.display());
        }
        Ok(())
    }

    /// Deny-rule enforcement for URL tools (fetch/web_fetch). URLs match
    /// as written and normalized (scheme+host lowercased, default port
    /// stripped) — `HTTPS://X.INTERNAL:443/a` can't evade `*://*.internal/*`.
    pub(crate) fn check_url_allowed(&self, tool: &str, url: &str) -> Result<()> {
        let candidates = crate::permissions::url_candidates(url);
        let decision = self
            .rules
            .lock()
            .ok()
            .and_then(|r| r.decide(tool, &candidates));
        if let Some((crate::permissions::Decision::Deny, rule)) = decision {
            bail!("{url} blocked by permission rule '{rule}'");
        }
        Ok(())
    }

    /// The chained segments of a shell command, whitespace-normalized —
    /// permission checks run per segment so `git status && curl evil` is
    /// judged as two commands. Deny, ask and allow all read the SAME
    /// normalization: expansions the shell turns into whitespace at run time
    /// (`git${IFS}push`) fold to spaces first, and `$` splits a segment, so
    /// an ask/deny rule can't be evaded the way a literal match could.
    fn bash_segments(command: &str) -> Vec<String> {
        let expanded = command
            .replace("${IFS}", " ")
            .replace("$IFS", " ")
            .replace("$@", " ")
            .replace("$*", " ");
        expanded
            .split(['&', '|', ';', '\n', '(', ')', '`', '$'])
            .map(|seg| seg.split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|seg| !seg.is_empty())
            .collect()
    }

    /// Is every chained segment of `command` pre-approved? Requires ALL
    /// segments to match — `git status && curl evil` must still prompt when
    /// only `git status` is allowed. (Deny is checked separately and wins.)
    fn bash_allowed(&self, command: &str) -> bool {
        let Ok(rules) = self.rules.lock() else {
            return false;
        };
        if !rules.has_bash_allow() {
            return false;
        }
        let segments = Self::bash_segments(command);
        !segments.is_empty() && segments.iter().all(|seg| rules.bash_allow_match(seg))
    }

    /// The first ask rule any chained segment of `command` matches — a hit
    /// forces a prompt whenever approval mode is on.
    fn bash_ask_rule(&self, command: &str) -> Option<String> {
        let rules = self.rules.lock().ok()?;
        Self::bash_segments(command)
            .iter()
            .find_map(|seg| rules.bash_ask_match(seg))
    }

    /// Approval gate for bash, with Claude Code-style allow tracking: an
    /// allow-listed command runs silently; otherwise the prompt offers a
    /// persistent "always allow '<pattern>'" (saved to the user config)
    /// alongside once/session/deny. An ask rule (`Bash(git push *)` in
    /// permissions.ask) forces the prompt while approval mode is on.
    ///
    /// Approval OFF (/yolo, the editors' auto-approve) means exactly that:
    /// nothing prompts, ask rules included. It is an all-or-nothing switch —
    /// a mode that still interrupted for *some* actions was the worst of
    /// both (you stop trusting it, but you also stop reading the prompts).
    /// `deny` is unaffected: it refuses without ever asking, and the bash
    /// tool checks it before this gate.
    pub(crate) async fn check_bash_approval(&self, command: &str) -> Result<()> {
        if !self.approval_enabled() {
            return Ok(());
        }
        let forced = self.bash_ask_rule(command);
        if forced.is_none() {
            if self
                .approved_kinds
                .lock()
                .map(|k| k.contains("bash"))
                .unwrap_or(false)
            {
                return Ok(());
            }
            if self.bash_allowed(command) {
                return Ok(());
            }
        }
        // Approval requires an interactive user; without one the mode is
        // moot — except an ask rule, which explicitly demands a human.
        let Some(ask) = &self.ask else {
            return match forced {
                Some(rule) => bail!(
                    "command requires interactive approval (permission rule '{rule}') and no user is attached"
                ),
                None => Ok(()),
            };
        };
        let pattern = allow_pattern_for(command);
        let preview: String = command.chars().take(120).collect();
        let always = format!("always allow '{pattern}'");
        let session = "allow all bash this session".to_string();
        // A forced ask prompts every time by design — "always/session"
        // grants would be overridden by the ask rule anyway, so don't offer
        // choices that can't stick.
        let choices = match &forced {
            Some(_) => vec!["allow once".into(), "deny".into()],
            None => vec![
                "allow once".into(),
                always.clone(),
                session.clone(),
                "deny".into(),
            ],
        };
        let question = match &forced {
            Some(rule) => format!("Allow bash ('{rule}'): {preview}"),
            None => format!("Allow bash: {preview}"),
        };
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let _ = ask.send(AskRequest {
            question,
            detail: vec![],
            choices,
            reply: reply_tx,
        });
        match reply_rx.await.as_deref() {
            Ok("allow once") => Ok(()),
            Ok(a) if a == always => {
                self.add_allow_pattern(&pattern);
                // Persistence failure must not fail the approved command —
                // the in-memory allow already covers this session.
                let _ = crate::config::append_user_bash_allow(&pattern);
                Ok(())
            }
            Ok(a) if a == session => {
                if let Ok(mut kinds) = self.approved_kinds.lock() {
                    kinds.insert("bash".to_string());
                }
                Ok(())
            }
            _ => bail!(
                "the user DENIED this bash action. Do not retry it; ask them how to proceed or choose another approach."
            ),
        }
    }

    /// Gate a mutating action behind user approval. Returns Err when denied —
    /// the model sees that as a tool error and adjusts course. `detail`
    /// lines (the pending diff) render above the question, diff-colored.
    /// `path` (write/edit) is judged against the permission rules first:
    /// deny bails, allow skips the prompt, ask forces it while approval is
    /// on. Approval OFF means nothing prompts (see check_bash_approval).
    async fn check_approval(
        &self,
        kind: &str,
        path: Option<&Path>,
        summary: &str,
        detail: Vec<String>,
    ) -> Result<()> {
        use crate::permissions::Decision;
        let decision = path.and_then(|p| self.path_decision(kind, p));
        let forced = match &decision {
            // Deny is checked before the approval mode: it refuses outright
            // rather than prompting, so auto-approve never reaches it.
            Some((Decision::Deny, rule)) => {
                bail!("this {kind} was blocked by permission rule '{rule}'")
            }
            Some((Decision::Allow, _)) => return Ok(()),
            Some((Decision::Ask, rule)) => Some(rule.clone()),
            None => None,
        };
        if !self.approval_enabled() {
            return Ok(());
        }
        if forced.is_none()
            && self
                .approved_kinds
                .lock()
                .map(|k| k.contains(kind))
                .unwrap_or(false)
        {
            return Ok(());
        }
        // Approval requires an interactive user; without one the mode is
        // moot — except an ask rule, which explicitly demands a human.
        let Some(ask) = &self.ask else {
            return match forced {
                Some(rule) => bail!(
                    "this {kind} requires interactive approval (permission rule '{rule}') and no user is attached"
                ),
                None => Ok(()),
            };
        };
        let session = format!("always allow {kind} this session");
        // Persistent grant scoped to the file's work area, e.g. Edit(src/**).
        let persist_rule = path.map(|p| crate::permissions::suggest_edit_rule(p, &self.cwd));
        let persist = persist_rule.as_ref().map(|r| format!("always allow '{r}'"));
        let mut choices = vec!["allow".to_string()];
        if forced.is_none() {
            choices.push(session.clone());
            if let Some(p) = &persist {
                choices.push(p.clone());
            }
        }
        choices.push("deny".into());
        let question = match &forced {
            Some(rule) => format!("Allow {kind} ('{rule}'): {summary}"),
            None => format!("Allow {kind}: {summary}"),
        };
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let _ = ask.send(AskRequest {
            question,
            detail,
            choices,
            reply: reply_tx,
        });
        match reply_rx.await.as_deref() {
            Ok("allow") => Ok(()),
            Ok(a) if a == session => {
                if let Ok(mut kinds) = self.approved_kinds.lock() {
                    kinds.insert(kind.to_string());
                }
                Ok(())
            }
            Ok(a) if persist.as_deref() == Some(a) => {
                let rule = persist_rule.unwrap_or_default();
                self.add_allow_rule(&rule);
                // Persistence failure must not fail the approved action —
                // the in-memory allow already covers this session.
                let _ = crate::config::append_user_permission_rule("allow", &rule);
                Ok(())
            }
            _ => bail!("the user DENIED this {kind} action. Do not retry it; ask them how to proceed or choose another approach."),
        }
    }

    /// Stop asking about `kind` ("write" / "edit" / "bash") for the rest of
    /// the session — what the "always allow … this session" answer to an
    /// approval prompt records. For frontends whose diff review has its own
    /// "always allow" choice (ACP): a review reply can only apply or deny.
    /// Permission rules are untouched: deny still refuses, ask still prompts.
    pub fn approve_kind_for_session(&self, kind: &str) {
        if let Ok(mut kinds) = self.approved_kinds.lock() {
            kinds.insert(kind.to_string());
        }
    }

    /// Install the interactive diff-review channel (serve mode / VS Code).
    pub fn set_edit_review(
        &self,
        tx: Option<tokio::sync::mpsc::UnboundedSender<EditReviewRequest>>,
    ) {
        if let Ok(mut r) = self.edit_review.lock() {
            *r = tx;
        }
    }

    /// Gate a write/edit behind interactive diff review when a review
    /// channel is installed, else the plain approval prompt. Returns the
    /// content to apply: the proposal, or the reviewer's accepted-hunk
    /// subset of it. Err = denied/blocked.
    pub(crate) async fn review_edit(
        &self,
        kind: &str,
        path: &Path,
        old: &str,
        new: &str,
        summary: &str,
        detail: Vec<String>,
    ) -> Result<String> {
        use crate::permissions::Decision;
        let review_tx = self.edit_review.lock().ok().and_then(|r| r.clone());
        let Some(review_tx) = review_tx else {
            self.check_approval(kind, Some(path), summary, detail)
                .await?;
            return Ok(new.to_string());
        };
        // Rules first, same order as the plain gate.
        let decision = self.path_decision(kind, path);
        let forced = match &decision {
            Some((Decision::Deny, rule)) => {
                bail!("this {kind} was blocked by permission rule '{rule}'")
            }
            Some((Decision::Allow, _)) => return Ok(new.to_string()),
            Some((Decision::Ask, rule)) => Some(rule.clone()),
            None => None,
        };
        // Auto-approve: apply without raising a review at all, so the
        // frontend is never left holding a diff nobody will decide.
        if !self.approval_enabled() {
            return Ok(new.to_string());
        }
        if forced.is_none()
            && self
                .approved_kinds
                .lock()
                .map(|k| k.contains(kind))
                .unwrap_or(false)
        {
            return Ok(new.to_string());
        }
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let sent = review_tx.send(EditReviewRequest {
            tool: kind.to_string(),
            path: path.to_path_buf(),
            old: old.to_string(),
            new: new.to_string(),
            reply: reply_tx,
        });
        if sent.is_err() {
            // Reviewer went away (extension closed): fall back to the ask
            // prompt rather than silently applying.
            self.check_approval(kind, Some(path), summary, detail)
                .await?;
            return Ok(new.to_string());
        }
        match reply_rx.await {
            Ok(EditReviewReply::Apply(content)) => Ok(content),
            Ok(EditReviewReply::Deny) | Err(_) => bail!(
                "the user DENIED this {kind} action in review. Do not retry it; ask them how to proceed or choose another approach."
            ),
        }
    }

    pub fn plan_snapshot(&self) -> Vec<PlanItem> {
        self.plan.lock().map(|p| p.clone()).unwrap_or_default()
    }

    pub fn clear_plan(&self) {
        if let Ok(mut p) = self.plan.lock() {
            p.clear();
        }
    }

    /// Attach an interactive frontend that can answer `ask_user` questions.
    /// Without one (headless, swarm candidates) the tool reports itself
    /// unavailable so the model proceeds on its own judgment.
    pub fn with_interaction(mut self, ask: tokio::sync::mpsc::UnboundedSender<AskRequest>) -> Self {
        self.ask = Some(ask);
        self
    }

    /// User-configured deny rules (without the built-ins).
    pub fn user_deny_patterns(&self) -> Vec<String> {
        self.permission_rules().2
    }

    fn bash_denied(&self, command: &str) -> bool {
        let Ok(rules) = self.rules.lock() else {
            return false;
        };
        // Match every chained segment, not just the whole string — otherwise
        // `true && sudo …` or `echo x; rm -rf /` sails past patterns anchored
        // at the start (see bash_segments for the shared normalization).
        // Still best-effort (heavy quoting can evade it); approval mode is
        // the real gate.
        Self::bash_segments(command)
            .iter()
            .any(|seg| rules.bash_deny_match(seg).is_some())
    }

    /// Mark the start of a new agent turn; edits recorded after this group
    /// under the new turn for `undo_last_turn`.
    pub fn begin_turn(&self) {
        self.turn.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    /// The current turn number (checkpoint id) — /rewind targets these.
    pub fn current_turn(&self) -> u64 {
        self.turn.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn record_edit(&self, path: PathBuf, prior: Option<Vec<u8>>) {
        // How many turns back /undo and /rewind can reach. Bounds journal
        // memory: a long session rewriting large files would otherwise hold
        // every prior version until exit.
        const UNDO_KEEP_TURNS: u64 = 20;
        let turn = self.turn.load(std::sync::atomic::Ordering::SeqCst);
        if let Ok(mut j) = self.journal.lock() {
            j.retain(|r| r.turn + UNDO_KEEP_TURNS > turn);
            // One snapshot per (turn, path) is enough — the FIRST prior state
            // of the turn is what undo must restore.
            if !j.iter().any(|r| r.turn == turn && r.path == path) {
                j.push(EditRecord { path, prior, turn });
            }
        }
    }

    /// Revert every file the write/edit tools touched in the most recent turn
    /// that made changes. Returns the restored paths (empty = nothing to undo).
    pub fn undo_last_turn(&self) -> Result<Vec<PathBuf>> {
        let records: Vec<EditRecord> = {
            let mut j = self
                .journal
                .lock()
                .map_err(|_| anyhow!("edit journal poisoned"))?;
            let Some(last_turn) = j.iter().map(|r| r.turn).max() else {
                return Ok(vec![]);
            };
            let taken = j.iter().filter(|r| r.turn == last_turn).cloned().collect();
            j.retain(|r| r.turn != last_turn);
            taken
        };
        let mut restored = Vec::with_capacity(records.len());
        for rec in records {
            match &rec.prior {
                Some(content) => std::fs::write(&rec.path, content)
                    .with_context(|| format!("restoring {}", rec.path.display()))?,
                None => {
                    let _ = std::fs::remove_file(&rec.path);
                }
            }
            restored.push(rec.path);
        }
        Ok(restored)
    }

    /// Restore every write/edit made AFTER `target` turn (the /rewind
    /// machinery): for each touched file, the earliest snapshot past the
    /// target is its pre-rewind state. Like Claude Code's checkpoints, this
    /// covers the write/edit tools — changes made via bash (git, formatters,
    /// scripts) are outside the journal.
    pub fn undo_to_turn(&self, target: u64) -> Result<Vec<PathBuf>> {
        let records: Vec<EditRecord> = {
            let mut j = self
                .journal
                .lock()
                .map_err(|_| anyhow!("edit journal poisoned"))?;
            let taken = j.iter().filter(|r| r.turn > target).cloned().collect();
            j.retain(|r| r.turn <= target);
            taken
        };
        let mut earliest: std::collections::HashMap<PathBuf, EditRecord> =
            std::collections::HashMap::new();
        for rec in records {
            let replace = earliest
                .get(&rec.path)
                .map(|e| rec.turn < e.turn)
                .unwrap_or(true);
            if replace {
                earliest.insert(rec.path.clone(), rec);
            }
        }
        let mut restored = Vec::with_capacity(earliest.len());
        for (path, rec) in earliest {
            match &rec.prior {
                Some(content) => std::fs::write(&path, content)
                    .with_context(|| format!("restoring {}", path.display()))?,
                None => {
                    let _ = std::fs::remove_file(&path);
                }
            }
            restored.push(path);
        }
        restored.sort();
        Ok(restored)
    }

    fn resolve(&self, path: &str) -> PathBuf {
        let p = Path::new(path);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            self.cwd.join(p)
        }
    }
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    fn parameters(&self) -> Value;
    async fn execute(&self, args: &Map<String, Value>, ctx: &ToolCtx) -> Result<String>;
}

pub struct ToolRegistry {
    tools: Vec<Box<dyn Tool>>,
}

impl ToolRegistry {
    pub fn standard() -> Self {
        Self {
            tools: vec![
                Box::new(ReadTool),
                Box::new(WriteTool),
                Box::new(EditTool),
                Box::new(BashTool),
                Box::new(LsTool),
                Box::new(GrepTool),
                Box::new(GlobTool),
                Box::new(OutlineTool),
                Box::new(RepoMapTool),
                Box::new(PlanTool),
                Box::new(TaskTool),
                Box::new(RememberTool),
                Box::new(FetchTool),
                Box::new(WebSearchTool),
                Box::new(DecideTool),
            ],
        }
    }

    /// Add a tool (e.g. from an MCP server) to the registry.
    pub fn register(&mut self, tool: Box<dyn Tool>) {
        self.tools.push(tool);
    }

    /// Keep only the named tools (persona whitelists). Unknown names are
    /// ignored — a typo narrows the set rather than erroring the spawn.
    pub fn retain_tools(&mut self, allowed: &[String]) {
        self.tools.retain(|t| allowed.iter().any(|a| a == t.name()));
    }

    pub fn get(&self, name: &str) -> Option<&dyn Tool> {
        self.tools
            .iter()
            .find(|t| t.name() == name)
            .map(|t| t.as_ref())
    }

    pub fn names(&self) -> Vec<String> {
        self.tools.iter().map(|t| t.name().to_string()).collect()
    }

    pub fn tool_defs(&self) -> Vec<ToolDef> {
        let lean = std::env::var("RIFT_TOOL_SCHEMA").is_ok_and(|v| v.eq_ignore_ascii_case("lean"));
        self.tools
            .iter()
            .map(|t| {
                if lean {
                    lean_def(t.name(), t.description(), t.parameters())
                } else {
                    ToolDef::function(t.name(), t.description(), t.parameters())
                }
            })
            .collect()
    }

    /// Local models frequently hallucinate tool names from their finetuning
    /// data (`read_file` instead of `read`, etc). Map the common variants to
    /// our canonical names instead of failing the call.
    pub fn resolve_alias<'a>(&self, name: &'a str) -> &'a str {
        resolve_alias_impl(name)
    }
}

/// The `RIFT_TOOL_SCHEMA=lean` variant for tool-schema A/B on the bench
/// matrix (ROADMAP v1.8): tool description cut to its first sentence,
/// per-parameter descriptions dropped. Richer schemas may help one family
/// and hurt another — more tokens, more places for a small model to
/// hallucinate — so both variants are measurable without a rebuild.
fn lean_def(name: &str, description: &str, mut parameters: serde_json::Value) -> ToolDef {
    let first = match description.find(". ") {
        Some(end) => &description[..=end],
        None => description,
    };
    strip_schema_annotations(&mut parameters);
    ToolDef::function(name, first.trim(), parameters)
}

/// Remove `description`/`examples` annotations from every schema node,
/// recursively. Only nodes that carry a `type` are schema nodes — a
/// `properties` map is not, so a parameter that happens to be NAMED
/// "description" survives.
fn strip_schema_annotations(v: &mut serde_json::Value) {
    match v {
        serde_json::Value::Object(map) => {
            if map.contains_key("type") {
                map.remove("description");
                map.remove("examples");
            }
            for (_, val) in map.iter_mut() {
                strip_schema_annotations(val);
            }
        }
        serde_json::Value::Array(items) => {
            for val in items {
                strip_schema_annotations(val);
            }
        }
        _ => {}
    }
}

fn resolve_alias_impl(name: &str) -> &str {
    match name {
        "read_file" | "readfile" | "open_file" | "view_file" | "cat" | "view" => "read",
        "write_file" | "create_file" | "save_file" | "write_to_file" => "write",
        "edit_file" | "str_replace" | "replace_in_file" | "apply_edit" => "edit",
        "run_command" | "execute" | "execute_command" | "shell" | "run_shell_command"
        | "terminal" | "run_bash" | "exec" => "bash",
        "list_files" | "list_directory" | "list_dir" | "dir" => "ls",
        "search" | "search_files" | "grep_search" | "code_search" | "search_code" => "grep",
        "find_files" | "file_glob" | "file_search" => "glob",
        "skeleton" | "file_outline" | "symbols" | "get_outline" => "outline",
        "repo_overview" | "project_map" | "codebase_map" => "repo_map",
        "internet_search" | "google" | "web" | "duckduckgo" | "search_web" => "web_search",
        "web_fetch" | "http_get" | "get_url" | "fetch_url" | "curl" | "wget" => "fetch",
        "tasks" | "bg" | "task_status" | "check_task" | "background_task" | "task_output" => "task",
        "Task" | "subagent" | "sub_agent" | "spawn_agent" | "delegate" | "dispatch_agent" => {
            "agent"
        }
        other => other,
    }
}

fn req_str<'a>(args: &'a Map<String, Value>, key: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("missing required string parameter '{key}'"))
}

fn opt_u64(args: &Map<String, Value>, key: &str) -> Option<u64> {
    args.get(key).and_then(|v| {
        v.as_u64()
            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
    })
}

fn looks_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(8192).any(|&b| b == 0)
}

/// Remove ANSI escape sequences (CSI + OSC) and stray control characters
/// from command output, keeping newlines and tabs.
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => match chars.peek() {
                Some('[') => {
                    chars.next();
                    for n in chars.by_ref() {
                        if ('@'..='~').contains(&n) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(n) = chars.next() {
                        if n == '\x07' || (n == '\x1b' && chars.peek() == Some(&'\\')) {
                            if n == '\x1b' {
                                chars.next();
                            }
                            break;
                        }
                    }
                }
                _ => {
                    chars.next();
                }
            },
            '\n' | '\t' => out.push(c),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Largest index <= max that lands on a char boundary.
fn floor_boundary(s: &str, max: usize) -> usize {
    if max >= s.len() {
        return s.len();
    }
    let mut i = max;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Smallest index >= min that lands on a char boundary.
fn ceil_boundary(s: &str, min: usize) -> usize {
    let mut i = min.min(s.len());
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

fn truncate_middle(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let head = &s[..floor_boundary(s, max / 2)];
    let tail = &s[ceil_boundary(s, s.len() - max / 2)..];
    format!(
        "{head}\n... [output truncated: {} of {} bytes shown] ...\n{tail}",
        max,
        s.len()
    )
}

/// When a path doesn't exist, find real files with the same (or similar)
/// name so the model can correct itself in one step instead of exploring.
fn suggest_similar_paths(cwd: &Path, missing: &Path) -> Vec<String> {
    let Some(want) = missing.file_name().and_then(|n| n.to_str()) else {
        return vec![];
    };
    let want_lower = want.to_lowercase();
    let stem_lower = missing
        .file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.to_lowercase())
        .unwrap_or_else(|| want_lower.clone());
    let mut exact = vec![];
    let mut close = vec![];
    for entry in ignore::WalkBuilder::new(cwd).build().take(5000).flatten() {
        let Some(name) = entry.file_name().to_str() else {
            continue;
        };
        let name_lower = name.to_lowercase();
        let shown = entry
            .path()
            .strip_prefix(cwd)
            .unwrap_or(entry.path())
            .display()
            .to_string();
        if name_lower == want_lower {
            exact.push(shown);
        } else if name_lower.contains(&stem_lower) && entry.file_type().is_some_and(|t| t.is_file())
        {
            close.push(shown);
        }
        if exact.len() >= 5 {
            break;
        }
    }
    exact.extend(close);
    exact.truncate(5);
    exact
}

// The similar-path walk is synchronous directory I/O (up to 5000 entries) —
// run it off the async runtime like the grep/glob walks, or a bad path on a
// big repo / network drive stalls the whole event loop.
async fn enoent_hint(cwd: &Path, path: &Path) -> String {
    let cwd = cwd.to_path_buf();
    let missing = path.to_path_buf();
    let found = tokio::task::spawn_blocking(move || suggest_similar_paths(&cwd, &missing))
        .await
        .unwrap_or_default();
    if found.is_empty() {
        format!(
            "{} does not exist. Use ls or glob to find the right path.",
            path.display()
        )
    } else {
        format!(
            "{} does not exist. Did you mean: {}?",
            path.display(),
            found.join(", ")
        )
    }
}

/// Character-bigram Dice similarity — cheap, no deps, good enough to point
/// the model at the line it was probably trying to edit.
fn bigram_similarity(a: &str, b: &str) -> f64 {
    fn bigrams(s: &str) -> Vec<(char, char)> {
        let chars: Vec<char> = s.chars().collect();
        chars.windows(2).map(|w| (w[0], w[1])).collect()
    }
    let (mut a_grams, b_grams) = (bigrams(a), bigrams(b));
    if a_grams.is_empty() || b_grams.is_empty() {
        return 0.0;
    }
    let total = a_grams.len() + b_grams.len();
    let mut hits = 0usize;
    for g in &b_grams {
        if let Some(pos) = a_grams.iter().position(|x| x == g) {
            a_grams.swap_remove(pos);
            hits += 1;
        }
    }
    (2.0 * hits as f64) / total as f64
}

/// Best-matching line in `text` for the first substantial line of `target`.
fn closest_line(text: &str, target: &str) -> Option<(usize, String)> {
    let probe = target.lines().map(str::trim).find(|l| l.len() >= 8)?;
    let mut best: Option<(f64, usize, &str)> = None;
    for (i, line) in text.lines().enumerate() {
        let score = bigram_similarity(line.trim(), probe);
        if score > best.map_or(0.5, |(s, _, _)| s) {
            best = Some((score, i + 1, line));
        }
    }
    best.map(|(_, no, line)| {
        let line = line.trim();
        let cut = floor_boundary(line, 120);
        (no, line[..cut].to_string())
    })
}

#[cfg(test)]
mod sandbox_tests;
#[cfg(test)]
mod tests;
