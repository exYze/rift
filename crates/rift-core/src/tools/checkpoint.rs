//! Turn checkpoints: ties the per-turn working-tree snapshots
//! (crate::snapshot) to the write/edit journal and implements the `/undo`
//! and `/rewind` file restores on top of both.
//!
//! Every turn gets a snapshot when it starts and — if it ran any tool —
//! another when it ends; the difference is "what this turn changed", each
//! path remembered with its state at the turn's start. A restore puts those
//! paths back and nothing else, so edits the user made by hand between
//! turns survive, exactly as they do with the journal.
//!
//! The journal keeps recording regardless. It is the fallback whenever the
//! snapshots cannot answer (git missing, snapshots off, a turn without a
//! complete record), and it still covers what the snapshots do not: files
//! outside the project root, ignored files, and the insides of nested
//! repositories that the write/edit tools touched.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};

use super::{EditRecord, ToolCtx};
use crate::snapshot::{Change, Outcome, RestoreError, RestoreItem, SnapError, Snapshots, TreeId};

/// How many turns back the snapshot records reach — the journal's window.
const KEEP_TURNS: u64 = 20;
/// File lines listed in a restore report before "(+N more)".
const REPORT_MAX_FILES: usize = 40;

/// Per-session snapshot state, shared by every clone of a [`ToolCtx`].
/// Sub-agent and swarm contexts get an empty one: their work happens inside
/// the parent's turn (covered by its snapshots) or in a worktree of their
/// own.
#[derive(Default)]
pub(super) struct Checkpoints {
    engine: Option<Snapshots>,
    turns: Vec<TurnRecord>,
    /// Test override for [`START_SNAPSHOT_WAIT`].
    wait: Option<Duration>,
    /// The last start snapshot was not ready in time. Until one is again,
    /// turns wait only [`LATE_SNAPSHOT_WAIT`] for theirs.
    late: bool,
}

/// How long a turn's first tool call waits for the turn's start snapshot.
/// The snapshot has been running since the turn began, alongside the
/// model's reply, so the wait is normally nil; this bounds the bad case.
const START_SNAPSHOT_WAIT: Duration = Duration::from_secs(3);

/// The same, while snapshots keep coming late (a first snapshot still
/// being built, a store another process holds): whatever is slow is
/// probably still slow, and must not cost every turn the full wait.
const LATE_SNAPSHOT_WAIT: Duration = Duration::from_millis(250);

struct TurnRecord {
    turn: u64,
    /// The tree as the turn found it (`None` for a turn that ran no tool:
    /// it changed nothing, and needs no snapshot to say so).
    start: Option<TreeId>,
    /// What the turn changed. `None` until its end snapshot is in — and for
    /// good if that one failed, which leaves the turn to the journal.
    changes: Option<Vec<Change>>,
}

/// A turn-start snapshot still being taken (it runs alongside the model's
/// first reply and is awaited before the first tool call).
pub(crate) struct PendingSnapshot {
    pub(crate) turn: u64,
    pub(crate) done: tokio::sync::oneshot::Receiver<Result<TreeId, SnapError>>,
}

/// Run a snapshot job off the async runtime. A plain thread, not the
/// runtime's blocking pool: the pool is waited for at shutdown, and quitting
/// rift must not hang on a git that is still hashing.
fn in_background<T: Send + 'static>(
    job: impl FnOnce() -> T + Send + 'static,
) -> Option<tokio::sync::oneshot::Receiver<T>> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("rift-snapshot".into())
        .spawn(move || {
            let _ = tx.send(job());
        })
        .ok()?;
    Some(rx)
}

/// Which mechanism a restore went through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mechanism {
    /// Working-tree snapshots: everything the turn(s) changed, bash included.
    Snapshot,
    /// The write/edit journal only.
    Journal,
}

/// What `/undo` or `/rewind` did to the files.
#[derive(Debug, Clone)]
pub struct Restore {
    pub mechanism: Mechanism,
    /// Every path acted on (or deliberately left alone), sorted.
    pub files: Vec<(Outcome, PathBuf)>,
    /// Snapshot of the state just before the restore, and the store it is
    /// in — the way back from a restore.
    pub pre_restore: Option<(String, PathBuf)>,
    /// Why the snapshots were not used although they are on.
    pub fallback: Option<String>,
    /// Rewound turns that have no snapshot (it failed, or the store was
    /// busy): only their write/edit changes could be restored.
    pub turns_without_snapshot: usize,
}

impl Restore {
    fn journal(paths: Vec<PathBuf>, fallback: Option<String>) -> Self {
        Self {
            mechanism: Mechanism::Journal,
            files: paths.into_iter().map(|p| (Outcome::Restored, p)).collect(),
            pre_restore: None,
            fallback,
            turns_without_snapshot: 0,
        }
    }

    /// Nothing was restored, removed or left in place.
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Paths whose content was put back or that were removed.
    pub fn changed(&self) -> usize {
        self.files.iter().filter(|(o, _)| o.changed()).count()
    }

    fn file_lines(&self, span: &str) -> String {
        let mut out = String::new();
        for (outcome, path) in self.files.iter().take(REPORT_MAX_FILES) {
            let path = path.display();
            let line = match outcome {
                Outcome::Restored => format!("  ~ {path}"),
                Outcome::Recreated => format!("  + {path}  (deleted {span} — brought back)"),
                Outcome::Removed => format!("  - {path}  (created {span} — removed)"),
                Outcome::Kept => format!(
                    "  = {path}  (left in place: an ignore rule hid it before, so its earlier state is unknown)"
                ),
                Outcome::Skipped => {
                    format!("  ? {path}  (nested git repository — not snapshotted, left as it is)")
                }
                Outcome::Linked => {
                    format!("  ? {path}  (behind a symlink or junction — left as it is)")
                }
                Outcome::Obstructed => format!(
                    "  ! {path}  (NOT restored: something no snapshot covers is in its place)"
                ),
            };
            out.push_str(&line);
            out.push('\n');
        }
        if self.files.len() > REPORT_MAX_FILES {
            out.push_str(&format!(
                "  (+{} more)\n",
                self.files.len() - REPORT_MAX_FILES
            ));
        }
        out
    }

    fn snapshot_footer(&self, what: &str) -> String {
        let mut out =
            String::from("(bash-made changes included; ignored files are not snapshotted)");
        if let Some((id, store)) = &self.pre_restore {
            out.push_str(&format!(
                "\n(the state just before this {what} is snapshot {id}: \
                 `git --git-dir \"{}\" show {id}:<file>` gets a file back from it)",
                store.display()
            ));
        }
        out
    }

    fn fallback_line(&self, what: &str) -> String {
        match &self.fallback {
            Some(why) => format!("\n(snapshots did not cover this {what}: {why})"),
            None => String::new(),
        }
    }

    /// The transcript text for a completed `/undo`.
    pub fn undo_report(&self) -> String {
        match self.mechanism {
            Mechanism::Snapshot => format!(
                "restored to pre-turn state from the turn's snapshot:\n{}{}",
                self.file_lines("in the turn"),
                self.snapshot_footer("undo")
            ),
            Mechanism::Journal => {
                let mut out = String::from("restored to pre-turn state:\n");
                for (_, p) in &self.files {
                    out.push_str(&format!("  {}\n", p.display()));
                }
                out.push_str("(note: changes made via bash are not tracked)");
                out.push_str(&self.fallback_line("undo"));
                out
            }
        }
    }

    /// The transcript text for a completed `/rewind n`.
    pub fn rewind_report(&self, n: usize) -> String {
        let mut msg = format!("⏪ rewound {n} turn(s)");
        match self.mechanism {
            Mechanism::Snapshot => {
                if self.files.is_empty() {
                    msg.push_str(" — no file changes to restore\n");
                } else {
                    msg.push_str(&format!(
                        " — working tree restored from snapshots, {} file(s):\n{}",
                        self.changed(),
                        self.file_lines("since")
                    ));
                }
                msg.push_str(&self.snapshot_footer("rewind"));
                if self.turns_without_snapshot > 0 {
                    msg.push_str(&format!(
                        "\n({} of the rewound turns had no snapshot — of those, only write/edit \
                         changes were restored)",
                        self.turns_without_snapshot
                    ));
                }
            }
            Mechanism::Journal => {
                if self.files.is_empty() {
                    msg.push_str(" — no write/edit changes to restore");
                } else {
                    msg.push_str(&format!(" — restored {} file(s):", self.files.len()));
                    for (_, p) in &self.files {
                        msg.push_str(&format!("\n  {}", p.display()));
                    }
                }
                msg.push_str(
                    "\n(bash-made changes are outside the journal — check /diff if the turn ran scripts)",
                );
                msg.push_str(&self.fallback_line("rewind"));
            }
        }
        msg
    }
}

/// Put one journal record back: the prior content, or gone if the file did
/// not exist before.
fn apply_record(rec: &EditRecord) -> Result<()> {
    match &rec.prior {
        Some(content) => std::fs::write(&rec.path, content)
            .with_context(|| format!("restoring {}", rec.path.display())),
        None => {
            let _ = std::fs::remove_file(&rec.path);
            Ok(())
        }
    }
}

impl ToolCtx {
    fn checkpoints(&self) -> std::sync::MutexGuard<'_, Checkpoints> {
        self.checkpoints.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Turn working-tree snapshots on for this session: from the next turn
    /// on, `/undo` and `/rewind` restore from them.
    pub fn enable_snapshots(&self, engine: Snapshots) {
        self.checkpoints().engine = Some(engine);
    }

    /// The session's snapshot store, if snapshots are on.
    pub fn snapshots(&self) -> Option<Snapshots> {
        self.checkpoints().engine.clone()
    }

    /// A one-time message from the snapshot store (turned off, or still
    /// building its first snapshot).
    pub(crate) fn take_snapshot_note(&self) -> Option<String> {
        self.snapshots().and_then(|e| e.take_note())
    }

    /// Start snapshotting the tree as the turn that `begin_turn` just
    /// opened finds it. Runs in the background, alongside the model's
    /// first reply.
    pub(crate) fn begin_turn_snapshot(&self) -> Option<PendingSnapshot> {
        let engine = self.snapshots()?;
        if engine.disabled().is_some() {
            return None;
        }
        Some(PendingSnapshot {
            turn: self.current_turn(),
            done: in_background(move || engine.snapshot())?,
        })
    }

    /// How long a first tool call may wait for the start snapshot.
    pub(crate) fn snapshot_wait(&self) -> Duration {
        let cp = self.checkpoints();
        let wait = cp.wait.unwrap_or(START_SNAPSHOT_WAIT);
        if cp.late {
            wait.min(LATE_SNAPSHOT_WAIT)
        } else {
            wait
        }
    }

    #[cfg(test)]
    pub(crate) fn set_snapshot_wait(&self, wait: Duration) {
        self.checkpoints().wait = Some(wait);
    }

    /// Record a turn's start snapshot once it is in.
    pub(crate) fn record_turn_start(&self, turn: u64, start: TreeId) {
        self.checkpoints().late = false;
        self.push_turn_record(TurnRecord {
            turn,
            start: Some(start),
            changes: None,
        });
    }

    /// Record the current turn as one that ran no tool, and so changed
    /// nothing. No snapshot needed.
    pub(crate) fn record_idle_turn(&self) {
        if self.snapshots().is_some_and(|e| e.disabled().is_none()) {
            self.push_turn_record(TurnRecord {
                turn: self.current_turn(),
                start: None,
                changes: Some(vec![]),
            });
        }
    }

    fn push_turn_record(&self, record: TurnRecord) {
        let mut cp = self.checkpoints();
        let turn = record.turn;
        cp.turns
            .retain(|r| r.turn + KEEP_TURNS > turn && r.turn != turn);
        cp.turns.push(record);
    }

    /// The turn's first tool is going ahead without a start snapshot.
    pub(crate) fn note_snapshot_not_ready(&self) {
        self.checkpoints().late = true;
        if let Some(engine) = self.snapshots() {
            engine.note_not_ready();
        }
    }

    /// Close the current turn's record: snapshot the tree again and keep
    /// what differs from its start. Without a start snapshot there is
    /// nothing to compare with, and the turn stays with the journal.
    pub(crate) async fn end_turn_snapshot(&self) {
        let turn = self.current_turn();
        let (engine, start) = {
            let cp = self.checkpoints();
            let Some(engine) = cp.engine.clone() else {
                return;
            };
            let start = cp
                .turns
                .iter()
                .find(|r| r.turn == turn && r.changes.is_none())
                .and_then(|r| r.start.clone());
            let Some(start) = start else {
                return;
            };
            (engine, start)
        };
        let Some(task) = in_background(move || {
            let end = engine.snapshot()?;
            engine.changes(&start, &end)
        }) else {
            return;
        };
        if let Ok(Ok(changes)) = task.await {
            if let Some(rec) = self.checkpoints().turns.iter_mut().find(|r| r.turn == turn) {
                rec.changes = Some(changes);
            }
        }
    }

    /// Mark turns as having nothing (left) to restore — they were undone or
    /// rewound. The record stays, so a later rewind across the same turn
    /// numbers still finds every turn accounted for.
    fn settle_turns(&self, in_range: &dyn Fn(u64) -> bool) {
        for rec in self.checkpoints().turns.iter_mut() {
            if in_range(rec.turn) {
                rec.changes = Some(vec![]);
            }
        }
    }

    /// The journal's records for the turns in range, earliest per path —
    /// the state each file had before the first of those turns touched it.
    fn journal_records(&self, in_range: &dyn Fn(u64) -> bool) -> Result<Vec<EditRecord>> {
        let journal = self
            .journal
            .lock()
            .map_err(|_| anyhow!("edit journal poisoned"))?;
        let mut earliest: HashMap<PathBuf, EditRecord> = HashMap::new();
        for rec in journal.iter().filter(|r| in_range(r.turn)) {
            let replace = earliest
                .get(&rec.path)
                .map(|e| rec.turn < e.turn)
                .unwrap_or(true);
            if replace {
                earliest.insert(rec.path.clone(), rec.clone());
            }
        }
        let mut out: Vec<EditRecord> = earliest.into_values().collect();
        out.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(out)
    }

    /// Restore what the turns in range changed, from the snapshots, plus
    /// whatever only the journal knows about. `blind` = turns in range
    /// that have no complete snapshot record; for those the journal is all
    /// there is.
    fn restore_from_snapshots(
        &self,
        engine: &Snapshots,
        in_range: &dyn Fn(u64) -> bool,
        blind: &HashSet<u64>,
    ) -> Result<Restore, RestoreError> {
        // Each path goes back to its state at the start of the first turn
        // in range that changed it.
        let mut plan: Vec<RestoreItem> = vec![];
        let mut planned: HashMap<Vec<u8>, u64> = HashMap::new();
        {
            let cp = self.checkpoints();
            let mut records: Vec<&TurnRecord> =
                cp.turns.iter().filter(|r| in_range(r.turn)).collect();
            records.sort_by_key(|r| r.turn);
            for rec in records {
                for change in rec.changes.iter().flatten() {
                    if !planned.contains_key(&change.path) {
                        planned.insert(change.path.clone(), rec.turn);
                        plan.push(RestoreItem {
                            path: change.path.clone(),
                            target: change.before.clone(),
                            protected: change.protected,
                        });
                    }
                }
            }
        }
        let journal = self
            .journal_records(in_range)
            .map_err(|e| RestoreError::Unavailable(format!("{e:#}")))?;
        let probe: Vec<Vec<u8>> = journal
            .iter()
            .filter_map(|r| engine.rel(&r.path))
            .filter(|rel| !planned.contains_key(rel))
            .collect();

        if plan.is_empty() && journal.is_empty() {
            // The turns changed nothing: nothing to touch, nothing to keep.
            self.settle_turns(in_range);
            return Ok(Restore {
                mechanism: Mechanism::Snapshot,
                files: vec![],
                pre_restore: None,
                fallback: None,
                turns_without_snapshot: blind.len(),
            });
        }
        let applied = engine.restore(&plan, &probe)?;

        // The snapshots have done their part; from here on the turns count
        // as restored.
        if let Ok(mut j) = self.journal.lock() {
            j.retain(|r| !in_range(r.turn));
        }
        self.settle_turns(in_range);
        let outcomes: HashMap<&[u8], Outcome> = applied
            .items
            .iter()
            .map(|(o, p)| (p.as_slice(), *o))
            .collect();
        // Then the journal's part — the records the snapshots do not answer
        // for. The journal knows those exactly.
        let mut files: Vec<(Outcome, PathBuf)> = vec![];
        let mut by_journal: HashSet<Vec<u8>> = HashSet::new();
        let mut failed: Option<String> = None;
        for rec in &journal {
            let rel = engine.rel(&rec.path);
            let from_journal = match &rel {
                // Outside the project root.
                None => true,
                Some(rel) => match (outcomes.get(rel.as_slice()), planned.get(rel)) {
                    // Paths the restore had to leave alone for want of
                    // knowledge: ignored before, in a nested repository,
                    // behind a link.
                    (Some(Outcome::Kept | Outcome::Skipped | Outcome::Linked), _) => true,
                    // Something uncovered is in the way; the journal would
                    // destroy it just the same.
                    (Some(Outcome::Obstructed), _) => false,
                    // A turn without a snapshot edited the file before any
                    // snapshotted turn did: the journal's copy is the older.
                    (_, Some(turn)) => blind.contains(&rec.turn) && rec.turn < *turn,
                    // No snapshotted turn changed it. Unless a turn without
                    // a snapshot did, a tracked file is as it was (edited
                    // and put back within the turn); an untracked one is
                    // ignored, and only the journal has it.
                    (_, None) => blind.contains(&rec.turn) || !applied.tracked.contains(rel),
                },
            };
            if !from_journal {
                continue;
            }
            match apply_record(rec) {
                Ok(()) => {
                    let outcome = match rec.prior {
                        Some(_) => Outcome::Restored,
                        None => Outcome::Removed,
                    };
                    files.push((outcome, rec.path.clone()));
                    by_journal.extend(rel);
                }
                Err(e) => failed = failed.or(Some(format!("{e:#}"))),
            }
        }
        if let Some(why) = failed {
            return Err(RestoreError::Failed(format!(
                "{why} — the other files were restored; {}",
                engine.way_back(&applied.pre)
            )));
        }
        files.extend(
            applied
                .items
                .iter()
                .filter(|(_, p)| !by_journal.contains(p))
                .map(|(o, p)| (*o, engine.abs(p))),
        );
        files.sort_by(|a, b| a.1.cmp(&b.1));
        Ok(Restore {
            mechanism: Mechanism::Snapshot,
            files,
            pre_restore: Some((
                applied.pre.short().to_string(),
                engine.git_dir().to_path_buf(),
            )),
            fallback: None,
            turns_without_snapshot: blind.len(),
        })
    }

    /// `/undo`: revert what the most recent turn that changed anything did
    /// to the files. From the turn's snapshot when there is one (bash-made
    /// changes included), else from the write/edit journal exactly as
    /// [`ToolCtx::undo_last_turn`] does. An empty result = nothing to undo.
    pub fn restore_last_turn(&self) -> Result<Restore> {
        let journal_turn = self
            .journal
            .lock()
            .map_err(|_| anyhow!("edit journal poisoned"))?
            .iter()
            .map(|r| r.turn)
            .max();
        let (engine, snapshot_turn, complete) = {
            let cp = self.checkpoints();
            let snapshot_turn = cp
                .turns
                .iter()
                .filter(|r| r.changes.as_ref().is_some_and(|c| !c.is_empty()))
                .map(|r| r.turn)
                .max();
            let turn = journal_turn.max(snapshot_turn);
            let complete = cp
                .turns
                .iter()
                .any(|r| Some(r.turn) == turn && r.changes.is_some());
            (cp.engine.clone(), snapshot_turn, complete)
        };
        let Some(turn) = journal_turn.max(snapshot_turn) else {
            return Ok(Restore::journal(vec![], None));
        };
        let only = |t: u64| t == turn;
        let mut fallback = None;
        if let Some(engine) = engine.filter(|e| e.disabled().is_none()) {
            if complete {
                match self.restore_from_snapshots(&engine, &only, &HashSet::new()) {
                    Ok(restore) => return Ok(restore),
                    Err(RestoreError::Failed(why)) => bail!("undo stopped partway: {why}"),
                    Err(RestoreError::Unavailable(why)) => fallback = Some(why),
                }
            } else {
                fallback = Some("the turn has no complete snapshot".to_string());
            }
        }
        if journal_turn != Some(turn) {
            // Only the snapshot knew about this turn, and it cannot be used:
            // step past it rather than undo an older turn under its name.
            self.settle_turns(&only);
            bail!(
                "the last turn's changes cannot be restored ({}) and it made no write/edit \
                 changes — skipped; /undo again goes further back",
                fallback.unwrap_or_else(|| "no snapshot".into())
            );
        }
        let restored = self.undo_last_turn()?;
        self.settle_turns(&only);
        Ok(Restore::journal(restored, fallback))
    }

    /// The file side of `/rewind`: restore what every turn after `target`
    /// changed. From the snapshots (bash-made changes included) for every
    /// turn that has one, with the journal filling in for turns that do
    /// not; with no snapshot at all, from the write/edit journal exactly as
    /// [`ToolCtx::undo_to_turn`] does.
    pub fn restore_to_turn(&self, target: u64) -> Result<Restore> {
        let current = self.current_turn();
        let after = |t: u64| t > target;
        let (engine, blind) = {
            let cp = self.checkpoints();
            let blind: HashSet<u64> = (target + 1..=current)
                .filter(|t| !cp.turns.iter().any(|r| r.turn == *t && r.changes.is_some()))
                .collect();
            (cp.engine.clone(), blind)
        };
        let mut fallback = None;
        if let Some(engine) = engine.filter(|e| e.disabled().is_none()) {
            if (blind.len() as u64) < current.saturating_sub(target) {
                match self.restore_from_snapshots(&engine, &after, &blind) {
                    Ok(restore) => return Ok(restore),
                    Err(RestoreError::Failed(why)) => bail!("rewind stopped partway: {why}"),
                    Err(RestoreError::Unavailable(why)) => fallback = Some(why),
                }
            } else if current > target {
                fallback = Some("none of the rewound turns has a snapshot".to_string());
            }
        }
        let restored = self.undo_to_turn(target)?;
        self.settle_turns(&after);
        Ok(Restore::journal(restored, fallback))
    }
}
