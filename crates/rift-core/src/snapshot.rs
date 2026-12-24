//! Working-tree snapshots: what lets `/undo` and `/rewind` put back
//! everything a turn changed — a formatter run, `sed -i`, `git mv`, `rm`, a
//! codegen script — and not only what the write/edit tools touched.
//!
//! A snapshot is a git *tree object* in a **shadow repository** under the
//! user data dir (`~/.local/share/rift/snapshots/<key>/`, keyed by a hash of
//! the project root). It is driven with `GIT_DIR=<shadow>` and
//! `GIT_WORK_TREE=<project root>` and has its own index. The project's own
//! `.git` — index, HEAD, refs, stash, config — is never written; the user's
//! git is asked three read-only questions about it (where the repository's
//! top is, which exclude files apply, which files it tracks despite an
//! ignore rule). Rules this module holds itself to:
//!
//! - **Isolated from the user's git setup.** Every shadow command runs with
//!   the global and system config switched off (environment) *and* the
//!   settings that matter pinned with `-c` (so an old git that ignores the
//!   environment variables is covered too): no hooks, no fsmonitor, no
//!   autocrlf. `info/attributes` in the shadow outranks any in-tree
//!   `.gitattributes`, switching off every conversion (text/eol, filters,
//!   ident, working-tree-encoding) — a snapshot is byte-exact.
//! - **Ignore rules are respected.** In-tree `.gitignore` files apply through
//!   the work tree; the project's `.git/info/exclude` and the user's global
//!   excludes file are copied into a per-session excludes file. Ignored files
//!   are never snapshotted, so a restore can never touch or delete them —
//!   except the ones the project's repository tracks anyway, which are taken
//!   in by name. `.git/` (git skips it itself), `.rift/` and other VCS
//!   stores are always out.
//! - **A restore only touches paths a rewound turn changed**, each put back
//!   to how it was when the first rewound turn that touched it started. git
//!   performs the working-tree update itself (a two-tree `read-tree -u
//!   --reset` from "now" to "now with those paths put back"), so deletions,
//!   file/directory swaps and read-only files go through git's own checkout
//!   code, which never writes outside the work tree. Paths behind a symlink
//!   or junction are left alone.
//! - **A file is only ever deleted when the snapshots prove a rewound turn
//!   created it.** `git add -A` is all-or-nothing, so a path missing from a
//!   turn's start snapshot either did not exist or was ignored; the second
//!   case is checked against the ignore rules as they were at the turn's
//!   start, and such paths are left alone.
//! - **Nothing is destroyed that the store does not hold.** The state just
//!   before a restore is snapshotted first, and a restore that would have to
//!   remove or overwrite something outside that snapshot or outside its plan
//!   (an ignored file that took a deleted file's name, files made since in a
//!   directory that would have to go) leaves the path alone and reports it.
//! - **Bounded cost.** A project's first snapshot hashes the whole tree, so
//!   it runs in the background at startup behind a file-count/size ceiling;
//!   every git command has a time budget; breaking either turns snapshots off
//!   for the session with one note. Old objects are pruned by age and the
//!   store is capped.
//!
//! Known limits. A restore does less than one might hope in these cases:
//! ignored files and the contents of nested git repositories are not
//! snapshotted; empty directories are not tracked by git; changes made while
//! no turn is running (the user's own edits, background tasks) belong to no
//! turn and are left alone. And it does more in one: a snapshot sees the
//! tree, not who changed it, so whatever else writes to the project *while a
//! turn runs* (an editor, a watcher, a second session) counts as that turn's
//! change and is reverted with it.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Tunable cost guards (see [`SnapshotOptions`]). The defaults are sized so
/// that the first snapshot of a project at the ceiling finishes inside the
/// cold budget on a slow disk.
#[derive(Debug, Clone)]
pub struct Limits {
    /// A project's first snapshot is refused above this many files…
    pub max_files: u64,
    /// …or this many bytes (both counted outside ignore rules).
    pub max_bytes: u64,
    /// Time budget for the git commands of a first (cold) snapshot.
    pub cold_budget: Duration,
    /// Time budget for every other git command.
    pub op_budget: Duration,
    /// How long to wait for another snapshot/restore on the same project
    /// (this process or another rift session) before giving up for now.
    pub lock_wait: Duration,
    /// Ceiling on one project's shadow repository on disk. Past it the
    /// daily housekeeping prunes harder, then starts the store over.
    pub store_cap: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_files: 50_000,
            max_bytes: 1 << 30,
            cold_budget: Duration::from_secs(180),
            op_budget: Duration::from_secs(10),
            lock_wait: Duration::from_secs(5),
            store_cap: 2 << 30,
        }
    }
}

/// Loose objects nothing references any more are pruned after this long.
const OBJECT_KEEP_DAYS: u64 = 14;
/// A project's whole shadow repository is dropped after this long unused.
const PROJECT_IDLE_DAYS: u64 = 30;
/// Housekeeping runs at most this often per project.
const MAINTAIN_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
/// Consecutive failed snapshots before the session gives up on them.
const MAX_STRIKES: u32 = 3;

/// How to open a project's snapshot store.
#[derive(Debug, Clone)]
pub struct SnapshotOptions {
    /// Directory holding one shadow repository per project
    /// (`<data dir>/rift/snapshots`).
    pub base: PathBuf,
    /// `"snapshots": true` — also snapshot a directory that is not inside a
    /// git repository (root = the working directory). Off by default: with
    /// no ignore rules to go by, "the whole tree" has no natural bound.
    pub force: bool,
    pub limits: Limits,
    /// Fold the project's `.git/info/exclude` and the user's global excludes
    /// file into the snapshot ignore rules.
    pub user_excludes: bool,
    /// The git executable.
    pub git: String,
    /// Extra environment for every git child, applied *before* the isolation
    /// overrides — tests stage a hostile user environment with it.
    pub ambient_env: Vec<(String, String)>,
    /// Leave the global/system config visible to the shadow commands, so
    /// only the `-c` pins and `info/attributes` stand between a hostile
    /// config and the snapshot (what a pre-2.32 git would rely on).
    #[cfg(test)]
    pub(crate) no_env_isolation: bool,
}

impl SnapshotOptions {
    pub fn new(base: impl Into<PathBuf>) -> Self {
        Self {
            base: base.into(),
            force: false,
            limits: Limits::default(),
            user_excludes: true,
            git: "git".into(),
            ambient_env: vec![],
            #[cfg(test)]
            no_env_isolation: false,
        }
    }
}

/// Why a project has no snapshot store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unavailable {
    /// No usable `git` on PATH.
    GitMissing,
    /// The working directory is not inside a git repository (and snapshots
    /// were not forced on).
    NotARepository,
    Failed(String),
}

impl std::fmt::Display for Unavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Unavailable::GitMissing => write!(f, "git is not installed"),
            Unavailable::NotARepository => write!(f, "not inside a git repository"),
            Unavailable::Failed(why) => write!(f, "{why}"),
        }
    }
}

/// A snapshot: the id of a tree object in the shadow repository.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TreeId(String);

impl TreeId {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Abbreviated id for messages.
    pub fn short(&self) -> &str {
        &self.0[..self.0.len().min(10)]
    }

    fn parse(text: &str) -> Option<Self> {
        let t = text.trim();
        let hex = matches!(t.len(), 40 | 64) && t.bytes().all(|b| b.is_ascii_hexdigit());
        hex.then(|| Self(t.to_string()))
    }
}

/// One side of a changed path: file mode and blob id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    mode: String,
    oid: String,
}

/// git's mode for a nested repository ("gitlink"). Its contents are not in
/// the snapshot, so a restore never touches it.
const GITLINK: &str = "160000";

/// One path that differs between a turn's start and end snapshots.
#[derive(Debug, Clone)]
pub(crate) struct Change {
    /// Path relative to the root, as git spells it (`/` separators, raw bytes).
    pub(crate) path: Vec<u8>,
    /// How the path was when the turn started; `None` = not in the snapshot.
    pub(crate) before: Option<Entry>,
    /// Missing from the start snapshot because an ignore rule hid it, not
    /// because it did not exist — it must never be deleted.
    pub(crate) protected: bool,
}

/// What a restore should do with one path.
#[derive(Debug, Clone)]
pub(crate) struct RestoreItem {
    pub(crate) path: Vec<u8>,
    pub(crate) target: Option<Entry>,
    pub(crate) protected: bool,
}

/// What a restore did with one path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Changed since — the earlier content is back.
    Restored,
    /// Deleted since — brought back.
    Recreated,
    /// Created since — removed again.
    Removed,
    /// Left in place: it only looks new because an ignore rule changed.
    Kept,
    /// A nested git repository — outside the snapshots.
    Skipped,
    /// Reached through a symlink or junction: restoring it would write
    /// through the link, possibly outside the project. Left as it is.
    Linked,
    /// Not restored: putting it back would destroy something no snapshot
    /// holds or no rewound turn created (an ignored file in its place,
    /// files made since in a directory that would have to go).
    Obstructed,
}

impl Outcome {
    /// The path was actually changed on disk by the restore.
    pub fn changed(self) -> bool {
        matches!(
            self,
            Outcome::Restored | Outcome::Recreated | Outcome::Removed
        )
    }
}

pub(crate) struct Applied {
    pub(crate) items: Vec<(Outcome, Vec<u8>)>,
    /// The tree just before the restore.
    pub(crate) pre: TreeId,
    /// Which of the probed paths the snapshots track.
    pub(crate) tracked: HashSet<Vec<u8>>,
}

/// A snapshot that could not be taken.
#[derive(Debug, Clone)]
pub enum SnapError {
    /// Snapshots are off for the rest of the session.
    Disabled(String),
    /// Not right now (another snapshot is running, or a transient git
    /// failure) — the next turn tries again.
    Unavailable(String),
}

impl std::fmt::Display for SnapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SnapError::Disabled(why) | SnapError::Unavailable(why) => write!(f, "{why}"),
        }
    }
}

/// A restore that did not go through.
#[derive(Debug)]
pub(crate) enum RestoreError {
    /// Refused before anything was touched — the caller may fall back to
    /// the edit journal.
    Unavailable(String),
    /// git failed while updating the working tree; some paths may already
    /// have been put back.
    Failed(String),
}

/// A project's snapshot store. Cheap to clone; all clones share one handle.
#[derive(Clone)]
pub struct Snapshots(Arc<Inner>);

struct Inner {
    root: PathBuf,
    /// The root is the top of a git repository of the user's.
    in_repo: bool,
    git_dir: PathBuf,
    /// The project's own `info/exclude`, when it is a git repository.
    project_exclude: Option<PathBuf>,
    /// This session's excludes file (`core.excludesFile` for the shadow).
    excludes: PathBuf,
    opts: SnapshotOptions,
    gate: Gate,
    status: Mutex<Status>,
}

#[derive(Default)]
struct Status {
    prepared: bool,
    /// This session's ignore rules, as written to `excludes` — kept so the
    /// file can be put back if it disappears (a wiped data dir must not
    /// silently drop the rules a later restore relies on).
    rules: String,
    disabled: Option<String>,
    /// One-time message for the frontend.
    note: Option<String>,
    building_noted: bool,
    strikes: u32,
    /// The repository's tracked-but-ignored files have been taken in.
    seeded: bool,
}

impl Drop for Inner {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.excludes);
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// In-process mutual exclusion with a deadline (std's Mutex has none):
/// the startup warm-up, the per-turn snapshots and a restore take turns.
#[derive(Default)]
struct Gate {
    busy: Mutex<bool>,
    freed: Condvar,
}

struct GateGuard<'a>(&'a Gate);

impl Gate {
    fn enter(&self, wait: Duration) -> Option<GateGuard<'_>> {
        let deadline = Instant::now() + wait;
        let mut busy = lock(&self.busy);
        while *busy {
            let left = deadline.checked_duration_since(Instant::now())?;
            busy = self
                .freed
                .wait_timeout(busy, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        *busy = true;
        Some(GateGuard(self))
    }
}

impl Drop for GateGuard<'_> {
    fn drop(&mut self) {
        *lock(&self.0.busy) = false;
        self.0.freed.notify_one();
    }
}

/// Cross-process lock on one shadow repository: a file created with
/// `create_new`, holding the time until which its owner may keep working
/// and the owner's token. A crashed owner's lock is taken over once that
/// time has passed. Two sessions can in principle both take over the same
/// stale lock; the worst that follows is a failed snapshot or a snapshot
/// index that has to be rebuilt (see `index_unusable`) — never a wrong
/// tree, since git checksums the index it reads.
struct StoreLock {
    path: PathBuf,
    token: String,
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

impl StoreLock {
    fn acquire(git_dir: &Path, wait: Duration, hold: Duration) -> Option<Self> {
        let path = git_dir.join("rift.lock");
        let token = format!(
            "{}-{}",
            std::process::id(),
            SESSION_SEQ.fetch_add(1, Ordering::SeqCst)
        );
        let deadline = Instant::now() + wait;
        loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut f) => {
                    let _ = write!(f, "{} {token}", now_ms() + hold.as_millis());
                    return Some(Self { path, token });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    if Self::stale(&path) {
                        let _ = std::fs::remove_file(&path);
                        continue;
                    }
                }
                // Windows refuses to create a file whose deletion is still
                // going through ("access denied": the last holder is
                // releasing it while a waiter or a virus scanner has it
                // open). That passes in a moment — wait as for a held lock.
                Err(_) if git_dir.is_dir() => {}
                // The store itself is gone.
                Err(_) => return None,
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Past its owner's deadline — or never filled in and old.
    fn stale(path: &Path) -> bool {
        let until = std::fs::read_to_string(path)
            .ok()
            .and_then(|t| t.split_whitespace().next()?.parse::<u128>().ok());
        match until {
            Some(until) => now_ms() > until + 2_000,
            None => std::fs::metadata(path)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > Duration::from_secs(30)),
        }
    }

    /// Was the lock taken over as stale while we held it? Only a lock file
    /// that names another owner says so: one that cannot be read just now
    /// (a scanner has it open) is still ours, and must still be released.
    fn taken_over(&self) -> bool {
        std::fs::read_to_string(&self.path)
            .ok()
            .and_then(|t| t.split_whitespace().nth(1).map(|owner| owner != self.token))
            .unwrap_or(false)
    }

    /// Push the deadline out before starting a command of `hold` length.
    fn extend(&self, hold: Duration) {
        if !self.taken_over() {
            let _ = std::fs::write(
                &self.path,
                format!("{} {}", now_ms() + hold.as_millis(), self.token),
            );
        }
    }
}

impl Drop for StoreLock {
    fn drop(&mut self) {
        if !self.taken_over() {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Both locks, held for the length of one snapshot/restore/housekeeping run.
struct Held<'a> {
    _gate: GateGuard<'a>,
    store: StoreLock,
}

struct GitOut {
    ok: bool,
    stdout: Vec<u8>,
    stderr: String,
}

enum GitErr {
    Spawn(std::io::Error),
    Timeout,
}

/// Environment a parent process may have set that would redirect a git
/// child somewhere else (rift started from a git hook or alias, say).
const SCRUBBED_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
    "GIT_CEILING_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_SHALLOW_FILE",
    "GIT_GRAFT_FILE",
    "GIT_REPLACE_REF_BASE",
    "GIT_QUARANTINE_PATH",
    "GIT_ATTR_SOURCE",
    "GIT_GLOB_PATHSPECS",
    // (`check-ignore` refuses to run with literal pathspecs.)
    "GIT_LITERAL_PATHSPECS",
    "GIT_NOGLOB_PATHSPECS",
    "GIT_ICASE_PATHSPECS",
    "GIT_DEFAULT_HASH",
    "GIT_DEFAULT_REF_FORMAT",
    "GIT_INDEX_VERSION",
    "GIT_EXTERNAL_DIFF",
    "GIT_TRACE",
    "GIT_TRACE2",
];

/// Settings pinned on every shadow command. `-c` outranks every config
/// file, so these hold even where the environment isolation does not.
const PINNED_CONFIG: &[&str] = &[
    // The shadow is created bare (no work tree of its own) and pointed at
    // the project with GIT_WORK_TREE.
    "core.bare=false",
    // Byte-exact: no line-ending conversion in either direction.
    "core.autocrlf=false",
    "core.safecrlf=false",
    // Nothing of the user's may run or be consulted.
    "core.fsmonitor=false",
    "core.untrackedCache=false",
    "core.sparseCheckout=false",
    "core.splitIndex=false",
    "feature.manyFiles=false",
    // The stat cache must be trusted exactly as far as git's default.
    "core.ignoreStat=false",
    "core.checkStat=default",
    // Windows: paths past MAX_PATH, and the lstat cache Git for Windows
    // normally enables from the system config we switch off.
    "core.longpaths=true",
    "core.fscache=true",
    "core.quotePath=false",
    // Snapshots are unreferenced objects; only this module prunes them.
    "gc.auto=0",
    "maintenance.auto=false",
    "advice.addEmbeddedRepo=false",
];

/// `info/attributes` outranks every in-tree `.gitattributes`: no text/eol
/// conversion, no clean/smudge filter (git-lfs included), no `$Id$`
/// expansion, no re-encoding. (`working-tree-encoding` must be reset with
/// `!`: git rejects the `-` form for it.)
const ATTRIBUTES: &str = "* -text -eol -crlf -filter -ident !working-tree-encoding -diff -merge\n";

/// Always outside the snapshots: rift's own state, and the stores of other
/// version-control systems (restoring half of one would corrupt it). `.git`
/// needs no entry — git never adds it.
const ALWAYS_EXCLUDED: &[&str] = &[".rift/", ".hg/", ".svn/", ".jj/", ".sl/"];

static SESSION_SEQ: AtomicU64 = AtomicU64::new(0);

impl Snapshots {
    /// Locate the project root for `cwd` and set up a handle on its shadow
    /// repository. Cheap (one `git rev-parse`): the repository itself is
    /// created on first use, off the startup path.
    pub fn open(cwd: &Path, opts: SnapshotOptions) -> Result<Self, Unavailable> {
        let cwd = std::path::absolute(cwd)
            .map_err(|e| Unavailable::Failed(format!("cannot resolve {}: {e}", cwd.display())))?;
        // The user's own git, with their config: it decides what counts as
        // their repository (safe.directory and friends). Read-only.
        let mut probe = Command::new(&opts.git);
        for (k, v) in &opts.ambient_env {
            probe.env(k, v);
        }
        probe.arg("-C").arg(&cwd).args([
            "rev-parse",
            "--show-toplevel",
            "--git-path",
            "info/exclude",
        ]);
        let found = match run_command(probe, None, Duration::from_secs(10)) {
            Err(GitErr::Spawn(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(Unavailable::GitMissing)
            }
            Err(GitErr::Spawn(e)) => {
                return Err(Unavailable::Failed(format!("cannot run git: {e}")))
            }
            Err(GitErr::Timeout) => {
                return Err(Unavailable::Failed("git did not answer in time".into()))
            }
            Ok(out) if out.ok => {
                let text = String::from_utf8_lossy(&out.stdout).to_string();
                let mut lines = text.lines();
                let top = lines.next().unwrap_or("").trim().to_string();
                let exclude = lines.next().map(|l| l.trim().to_string());
                (!top.is_empty()).then_some((top, exclude))
            }
            Ok(_) => None,
        };
        let (root, project_exclude, in_repo) = match found {
            Some((top, exclude)) => {
                let root = tidy(Path::new(&top));
                let exclude = exclude.filter(|e| !e.is_empty()).map(|e| {
                    let p = PathBuf::from(e);
                    if p.is_absolute() {
                        p
                    } else {
                        cwd.join(p)
                    }
                });
                (root, exclude, true)
            }
            None if opts.force => (tidy(&cwd), None, false),
            None => return Err(Unavailable::NotARepository),
        };
        // An MSYS git on Windows answers with /c/… paths the OS cannot open.
        if !root.is_dir() {
            return Err(Unavailable::Failed(format!(
                "git reported an unusable project root ({})",
                root.display()
            )));
        }
        if root.parent().is_none() {
            return Err(Unavailable::Failed(format!(
                "refusing to snapshot a filesystem root ({})",
                root.display()
            )));
        }
        // Forced on outside a repository there are no ignore rules to keep
        // the home directory's contents out.
        if !in_repo && is_home(&root) {
            return Err(Unavailable::Failed(
                "refusing to snapshot the home directory".into(),
            ));
        }
        let base = std::path::absolute(&opts.base)
            .map(|b| tidy(&b))
            .map_err(|e| Unavailable::Failed(format!("bad snapshot directory: {e}")))?;
        let git_dir = base.join(root_key(&root));
        let session = format!(
            "{}-{}-{}",
            std::process::id(),
            now_ms(),
            SESSION_SEQ.fetch_add(1, Ordering::SeqCst)
        );
        let excludes = git_dir.join("sessions").join(format!("{session}.exclude"));
        Ok(Self(Arc::new(Inner {
            root,
            in_repo,
            git_dir,
            project_exclude,
            excludes,
            opts,
            gate: Gate::default(),
            status: Mutex::new(Status::default()),
        })))
    }

    /// The directory the snapshots cover.
    pub fn root(&self) -> &Path {
        &self.0.root
    }

    /// The shadow repository.
    pub fn git_dir(&self) -> &Path {
        &self.0.git_dir
    }

    /// Why snapshots are off for the rest of this session, if they are.
    pub fn disabled(&self) -> Option<String> {
        lock(&self.0.status).disabled.clone()
    }

    /// A message the frontend should show once (snapshots turned off, or
    /// the first snapshot still being built).
    pub fn take_note(&self) -> Option<String> {
        lock(&self.0.status).note.take()
    }

    /// A turn's first tool went ahead without its start snapshot, which
    /// was not ready in time. Said once per session.
    pub(crate) fn note_not_ready(&self) {
        let mut st = lock(&self.0.status);
        if !st.building_noted && st.disabled.is_none() {
            st.building_noted = true;
            st.note = Some(
                "snapshots: this turn's snapshot was not ready when its first tool ran, so /undo \
                 and /rewind cover only the turn's write/edit changes. (Said once: it can happen \
                 again while a project's first snapshot is being built, or on a busy disk.)"
                    .into(),
            );
        }
    }

    /// Build the project's snapshot state in the background, so the first
    /// turn finds a warm index, and do the daily housekeeping. The first
    /// snapshot of a project hashes every file; this is what keeps that
    /// cost out of a turn.
    pub fn prewarm(&self) {
        let me = self.clone();
        let _ = std::thread::Builder::new()
            .name("rift-snapshots".into())
            .spawn(move || {
                let _ = me.snapshot();
                me.maintain();
            });
    }

    /// Snapshot the working tree as it is now.
    pub fn snapshot(&self) -> Result<TreeId, SnapError> {
        if let Some(why) = self.disabled() {
            return Err(SnapError::Disabled(why));
        }
        let held = self.hold()?;
        self.snapshot_held(&held)
    }

    /// The paths that differ between a turn's start and end snapshots, each
    /// with its state at the start.
    pub(crate) fn changes(&self, start: &TreeId, end: &TreeId) -> Result<Vec<Change>, SnapError> {
        if start == end {
            return Ok(vec![]);
        }
        let out = self
            .shadow(&[
                "diff-tree",
                "-r",
                "--no-renames",
                "--raw",
                "--no-abbrev",
                "-z",
                start.as_str(),
                end.as_str(),
            ])
            .run(None)
            .map_err(|e| SnapError::Unavailable(self.describe(&e)))?;
        if !out.ok {
            return Err(SnapError::Unavailable(first_line(&out.stderr)));
        }
        let mut changes = parse_raw_diff(&out.stdout)
            .ok_or_else(|| SnapError::Unavailable("unreadable diff-tree output".into()))?;
        // "Created by this turn" must mean exactly that before a rewind may
        // delete the file. A path can also show up as new because it was
        // ignored when the turn started and is tracked now: the turn
        // changed a .gitignore, or another session with different rules
        // added it to the shared index. So every new path is checked
        // against the ignore rules as they were at the turn's start;
        // whatever those hid is not ours to delete. Unsure = protected.
        let added: Vec<Vec<u8>> = changes
            .iter()
            .filter(|c| c.before.is_none())
            .map(|c| c.path.clone())
            .collect();
        if !added.is_empty() {
            let rules_changed = changes
                .iter()
                .any(|c| c.path.rsplit(|b| *b == b'/').next() == Some(b".gitignore".as_slice()));
            let hidden = if rules_changed {
                self.ignored_under(start, &added)
            } else {
                // The .gitignore files on disk are the ones the turn
                // started with: ask about the real tree.
                self.ignored(
                    self.shadow(&["check-ignore", "--no-index", "-z", "--stdin"]),
                    &added,
                )
            };
            for c in changes.iter_mut().filter(|c| c.before.is_none()) {
                c.protected = match &hidden {
                    Some(set) => set.contains(&c.path),
                    None => true,
                };
            }
        }
        Ok(changes)
    }

    /// Put the planned paths back. `probe` paths are looked up in the
    /// snapshot index on the way (the caller decides from that which
    /// journal records the snapshots already cover).
    pub(crate) fn restore(
        &self,
        plan: &[RestoreItem],
        probe: &[Vec<u8>],
    ) -> Result<Applied, RestoreError> {
        if let Some(why) = self.disabled() {
            return Err(RestoreError::Unavailable(why));
        }
        if !self.0.git_dir.join("HEAD").is_file() {
            return Err(RestoreError::Unavailable(
                "the snapshot store is missing".into(),
            ));
        }
        let held = self
            .hold()
            .map_err(|e| RestoreError::Unavailable(e.to_string()))?;
        // The state right now — both the base git diffs against and the way
        // back from this restore.
        let pre = self
            .snapshot_held(&held)
            .map_err(|e| RestoreError::Unavailable(e.to_string()))?;
        let listing = self
            .shadow(&["ls-files", "-s", "-z"])
            .held(&held)
            .run(None)
            .map_err(|e| RestoreError::Unavailable(self.describe(&e)))?;
        if !listing.ok {
            return Err(RestoreError::Unavailable(first_line(&listing.stderr)));
        }
        let wanted: HashSet<&[u8]> = plan
            .iter()
            .map(|p| p.path.as_slice())
            .chain(probe.iter().map(|p| p.as_slice()))
            .collect();
        let mut current: HashMap<Vec<u8>, Entry> = HashMap::new();
        for rec in listing.stdout.split(|b| *b == 0).filter(|r| !r.is_empty()) {
            let Some(tab) = rec.iter().position(|b| *b == b'\t') else {
                continue;
            };
            let path = &rec[tab + 1..];
            if !wanted.contains(path) {
                continue;
            }
            let meta = String::from_utf8_lossy(&rec[..tab]).to_string();
            let mut parts = meta.split(' ');
            if let (Some(mode), Some(oid)) = (parts.next(), parts.next()) {
                current.insert(
                    path.to_vec(),
                    Entry {
                        mode: mode.to_string(),
                        oid: oid.to_string(),
                    },
                );
            }
        }
        let tracked: HashSet<Vec<u8>> = probe
            .iter()
            .filter(|p| current.contains_key(p.as_slice()))
            .cloned()
            .collect();

        let mut items: Vec<(Outcome, Vec<u8>)> = vec![];
        // (path, entry to put in its place; None = remove)
        let mut edits: Vec<(&[u8], Option<&Entry>)> = vec![];
        let mut links: HashMap<Vec<u8>, bool> = HashMap::new();
        for item in plan {
            let now = current.get(&item.path);
            let nested = now.is_some_and(|e| e.mode == GITLINK)
                || item.target.as_ref().is_some_and(|e| e.mode == GITLINK);
            let outcome = match (now, &item.target) {
                _ if nested => {
                    if now == item.target.as_ref() {
                        continue;
                    }
                    Outcome::Skipped
                }
                // Never write or delete through a link: what is behind it
                // may be outside the project. (git itself does not walk
                // into symlinks; on Windows it does walk into junctions.)
                _ if self.behind_link(&item.path, &mut links) => {
                    if now == item.target.as_ref() {
                        continue;
                    }
                    Outcome::Linked
                }
                (None, None) => continue,
                (Some(_), None) if item.protected => Outcome::Kept,
                (Some(_), None) => Outcome::Removed,
                (Some(now), Some(target)) if now == target => continue,
                (Some(_), Some(_)) => Outcome::Restored,
                (None, Some(_)) => Outcome::Recreated,
            };
            if outcome.changed() {
                edits.push((&item.path, item.target.as_ref()));
            }
            items.push((outcome, item.path.clone()));
        }
        // A restore may only overwrite or delete what the snapshot just
        // taken holds, and only what the plan names. Putting a file back
        // can ask for more than that — a directory standing in its place
        // has to go, with everything in it; a file may sit where a parent
        // directory is needed; an ignored file may have taken the name.
        // Wherever something outside the plan would be lost, the path is
        // left alone and reported.
        let removals: HashSet<&[u8]> = edits
            .iter()
            .filter(|(_, target)| target.is_none())
            .map(|(path, _)| *path)
            .collect();
        let blocked: HashSet<&[u8]> = edits
            .iter()
            .filter(|(path, target)| {
                target.is_some() && self.obstructed(path, current.contains_key(*path), &removals)
            })
            .map(|(path, _)| *path)
            .collect();
        if !blocked.is_empty() {
            edits.retain(|(path, _)| !blocked.contains(path));
            for (outcome, path) in items.iter_mut() {
                if blocked.contains(path.as_slice()) {
                    *outcome = Outcome::Obstructed;
                }
            }
        }
        items.sort_by(|a, b| a.1.cmp(&b.1));
        if edits.is_empty() {
            return Ok(Applied {
                items,
                pre,
                tracked,
            });
        }

        // Refuse cleanly — before the working tree is touched — if any
        // content this restore needs is gone (pruned, or the store damaged).
        let mut needed: Vec<&str> = edits
            .iter()
            .filter_map(|(_, e)| e.map(|e| e.oid.as_str()))
            .collect();
        needed.sort_unstable();
        needed.dedup();
        if !needed.is_empty() {
            let input = needed.join("\n") + "\n";
            let check = self
                .shadow(&["cat-file", "--batch-check"])
                .held(&held)
                .run(Some(input.into_bytes()))
                .map_err(|e| RestoreError::Unavailable(self.describe(&e)))?;
            let text = String::from_utf8_lossy(&check.stdout);
            let intact = check.ok
                && text.lines().count() == needed.len()
                && text.lines().all(|l| l.split(' ').nth(1) == Some("blob"));
            if !intact {
                return Err(RestoreError::Unavailable(
                    "the snapshot's file contents are no longer in the store (pruned or damaged)"
                        .into(),
                ));
            }
        }

        // The tree to arrive at: "now" with just these paths put back,
        // built in a scratch copy of the index so the real one keeps
        // describing the working tree until git has updated it.
        let scratch = self.scratch_path("restore.index");
        let cleanup = |err: RestoreError| {
            let _ = std::fs::remove_file(&scratch);
            err
        };
        if let Some(dir) = scratch.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        std::fs::copy(self.index(), &scratch).map_err(|e| {
            cleanup(RestoreError::Unavailable(format!(
                "cannot stage the restore: {e}"
            )))
        })?;
        let zero = "0".repeat(pre.as_str().len());
        let mut info: Vec<u8> = vec![];
        // Removals first: a file may be giving way to a directory.
        for (path, _) in edits.iter().filter(|(_, e)| e.is_none()) {
            info.extend_from_slice(format!("0 {zero}\t").as_bytes());
            info.extend_from_slice(path);
            info.push(0);
        }
        for (path, entry) in &edits {
            if let Some(entry) = entry {
                info.extend_from_slice(format!("{} {}\t", entry.mode, entry.oid).as_bytes());
                info.extend_from_slice(path);
                info.push(0);
            }
        }
        let staged = self
            .shadow(&["update-index", "-z", "--index-info"])
            .held(&held)
            .index(&scratch)
            .run(Some(info))
            .map_err(|e| cleanup(RestoreError::Unavailable(self.describe(&e))))?;
        if !staged.ok {
            return Err(cleanup(RestoreError::Unavailable(first_line(
                &staged.stderr,
            ))));
        }
        let written = self
            .shadow(&["write-tree"])
            .held(&held)
            .index(&scratch)
            .run(None)
            .map_err(|e| cleanup(RestoreError::Unavailable(self.describe(&e))))?;
        let _ = std::fs::remove_file(&scratch);
        let goal = written
            .ok
            .then(|| TreeId::parse(&String::from_utf8_lossy(&written.stdout)))
            .flatten()
            .ok_or_else(|| RestoreError::Unavailable(first_line(&written.stderr)))?;

        // Two-tree update from "now" to the goal: git computes exactly which
        // files to rewrite and which to delete, and leaves every path the
        // two trees agree on alone — whatever the working tree holds there.
        // From here on a failure can leave the tree half-way: the error
        // says where the state before the attempt is kept.
        let partway = |why: String| {
            RestoreError::Failed(format!(
                "{why} — some files may already be restored; {}",
                self.way_back(&pre)
            ))
        };
        let moved = self
            .shadow(&["read-tree", "--reset", "-u", pre.as_str(), goal.as_str()])
            .held(&held)
            .run(None)
            .map_err(|e| partway(self.describe(&e)))?;
        if !moved.ok {
            return Err(partway(format!(
                "git could not update the working tree: {}",
                moved.stderr.trim()
            )));
        }
        Ok(Applied {
            items,
            pre,
            tracked,
        })
    }

    /// How to get at the state a restore replaced (or was replacing when
    /// it failed): told to the user with every restore.
    pub(crate) fn way_back(&self, pre: &TreeId) -> String {
        format!(
            "the state before this attempt is snapshot {id}: `git --git-dir \"{}\" show \
             {id}:<file>` gets a file back from it",
            self.0.git_dir.display(),
            id = pre.short()
        )
    }

    /// Would putting a file back at `rel` destroy anything besides the
    /// planned `removals`? `tracked` = the snapshot index has a file there
    /// now (which the restore then simply replaces).
    fn obstructed(&self, rel: &[u8], tracked: bool, removals: &HashSet<&[u8]>) -> bool {
        // A file where a parent directory has to be.
        let cuts = rel
            .iter()
            .enumerate()
            .filter(|(_, b)| **b == b'/')
            .map(|(i, _)| i);
        for cut in cuts {
            let dir = &rel[..cut];
            let in_the_way = std::fs::symlink_metadata(self.abs(dir))
                .map(|m| !m.is_dir())
                .unwrap_or(false);
            if in_the_way && !removals.contains(dir) {
                return true;
            }
        }
        let abs = self.abs(rel);
        match std::fs::symlink_metadata(&abs) {
            Err(_) => false,
            // A directory where the file has to be: it may go only if
            // nothing but planned removals is in it.
            Ok(meta) if meta.is_dir() => !self.only_planned_below(rel, removals),
            Ok(_) if tracked => false,
            // A file the snapshots do not know (ignored, typically) has
            // taken the name — unless that is merely another spelling of a
            // file on its way out (a case-only rename on a file system
            // that folds case).
            Ok(_) => {
                let exact = abs
                    .parent()
                    .and_then(|dir| std::fs::read_dir(dir).ok())
                    .map(|entries| {
                        entries
                            .flatten()
                            .any(|e| Some(e.file_name().as_os_str()) == abs.file_name())
                    })
                    .unwrap_or(true);
                let folded = String::from_utf8_lossy(rel).to_lowercase();
                exact
                    || !removals
                        .iter()
                        .any(|r| String::from_utf8_lossy(r).to_lowercase() == folded)
            }
        }
    }

    /// Is every file below the directory `dir` a planned removal?
    fn only_planned_below(&self, dir: &[u8], removals: &HashSet<&[u8]>) -> bool {
        let Ok(entries) = std::fs::read_dir(self.abs(dir)) else {
            return false;
        };
        for entry in entries {
            let Ok(entry) = entry else {
                return false;
            };
            let Ok(kind) = entry.file_type() else {
                return false;
            };
            let mut rel = dir.to_vec();
            rel.push(b'/');
            rel.extend_from_slice(&os_to_bytes(&entry.file_name()));
            let fine = if kind.is_dir() {
                self.only_planned_below(&rel, removals)
            } else {
                removals.contains(rel.as_slice())
            };
            if !fine {
                return false;
            }
        }
        true
    }

    /// Is one of the directories leading to `rel` a symlink or a junction?
    /// `seen` caches the answer per directory across one restore.
    fn behind_link(&self, rel: &[u8], seen: &mut HashMap<Vec<u8>, bool>) -> bool {
        let cuts = rel
            .iter()
            .enumerate()
            .filter(|(_, b)| **b == b'/')
            .map(|(i, _)| i);
        for cut in cuts {
            let dir = &rel[..cut];
            let linked = match seen.get(dir) {
                Some(known) => *known,
                None => {
                    let linked = std::fs::symlink_metadata(self.abs(dir))
                        .map(|m| m.file_type().is_symlink())
                        .unwrap_or(false);
                    seen.insert(dir.to_vec(), linked);
                    linked
                }
            };
            if linked {
                return true;
            }
        }
        false
    }

    /// `rel` (git spelling) as an absolute path under the root.
    pub(crate) fn abs(&self, rel: &[u8]) -> PathBuf {
        let mut p = self.0.root.clone();
        for part in rel.split(|b| *b == b'/').filter(|s| !s.is_empty()) {
            p.push(os_from_bytes(part));
        }
        p
    }

    /// `path` relative to the root, in git spelling — `None` if it lies
    /// outside. Compared as written first (case-insensitively on Windows);
    /// if that fails, by real location, so the same directory reached under
    /// another spelling (a symlinked checkout, a Windows short name) still
    /// counts as inside.
    pub(crate) fn rel(&self, path: &Path) -> Option<Vec<u8>> {
        relative_to(&self.0.root, &tidy(path)).or_else(|| {
            let root = std::fs::canonicalize(&self.0.root).ok()?;
            relative_to(&root, &real_path(path)?)
        })
    }

    // ---- internals ------------------------------------------------------

    fn index(&self) -> PathBuf {
        self.0.git_dir.join("index")
    }

    fn scratch_path(&self, name: &str) -> PathBuf {
        self.0.git_dir.join("tmp").join(format!(
            "{}-{}-{name}",
            std::process::id(),
            SESSION_SEQ.fetch_add(1, Ordering::SeqCst)
        ))
    }

    fn describe(&self, err: &GitErr) -> String {
        match err {
            GitErr::Spawn(e) => format!("cannot run git: {e}"),
            GitErr::Timeout => "git ran past its time budget".into(),
        }
    }

    fn disable(&self, why: impl Into<String>) -> SnapError {
        let why = why.into();
        let mut st = lock(&self.0.status);
        if st.disabled.is_none() {
            st.disabled = Some(why.clone());
            st.note = Some(format!(
                "snapshots are off for the rest of this session: {why}. \
                 /undo and /rewind now cover write/edit changes only (bash-made changes are not tracked)."
            ));
        }
        SnapError::Disabled(why)
    }

    /// A failure that may well not repeat (a file vanished mid-scan); three
    /// in a row is a pattern, and snapshots stop.
    fn strike(&self, why: String) -> SnapError {
        let strikes = {
            let mut st = lock(&self.0.status);
            st.strikes += 1;
            st.strikes
        };
        if strikes >= MAX_STRIKES {
            self.disable(format!("snapshots keep failing ({why})"))
        } else {
            SnapError::Unavailable(why)
        }
    }

    /// Take both locks, and set the store up on first use.
    fn hold(&self) -> Result<Held<'_>, SnapError> {
        let wait = self.0.opts.limits.lock_wait;
        let busy = || {
            let mut st = lock(&self.0.status);
            if !st.building_noted && !st.prepared_and_warm(&self.index()) {
                st.building_noted = true;
                st.note = Some(
                    "snapshots: the first snapshot of this project is still being built in the \
                     background — until it is done, /undo and /rewind cover write/edit changes only."
                        .into(),
                );
            }
            SnapError::Unavailable("the snapshot store is busy".into())
        };
        let gate = self.0.gate.enter(wait).ok_or_else(busy)?;
        std::fs::create_dir_all(&self.0.git_dir)
            .map_err(|e| self.disable(format!("cannot create the snapshot store: {e}")))?;
        let store = StoreLock::acquire(&self.0.git_dir, wait, self.0.opts.limits.op_budget)
            .ok_or_else(busy)?;
        let held = Held { _gate: gate, store };
        // Under the store lock a leftover index.lock can only belong to a
        // git that was killed (time budget) or died with its session.
        let _ = std::fs::remove_file(self.0.git_dir.join("index.lock"));
        // First use — or the store was deleted under us: (re)create it.
        if !lock(&self.0.status).prepared || !self.0.git_dir.join("HEAD").is_file() {
            self.prepare(&held).map_err(|why| self.disable(why))?;
            let mut st = lock(&self.0.status);
            st.prepared = true;
            st.seeded = false;
        }
        if !self.0.excludes.is_file() {
            let rules = lock(&self.0.status).rules.clone();
            self.write_rules(&rules).map_err(|why| self.disable(why))?;
        }
        Ok(held)
    }

    /// Create (or adopt) the shadow repository and write this session's
    /// ignore rules.
    fn prepare(&self, held: &Held<'_>) -> Result<(), String> {
        let dir = &self.0.git_dir;
        #[cfg(unix)]
        {
            // The store holds copies of project files; keep it private.
            use std::os::unix::fs::PermissionsExt;
            if let Some(base) = dir.parent() {
                let _ = std::fs::set_permissions(base, std::fs::Permissions::from_mode(0o700));
            }
        }
        let home = dir.join("home");
        std::fs::create_dir_all(&home).map_err(|e| format!("cannot set up the store: {e}"))?;
        let empty = home.join("gitconfig");
        if !empty.exists() {
            std::fs::write(&empty, "").map_err(|e| format!("cannot set up the store: {e}"))?;
        }
        if !dir.join("HEAD").is_file() {
            let mut init = Command::new(&self.0.opts.git);
            self.isolate(&mut init);
            init.args(["-c", "init.defaultRefFormat=files"])
                .args(["init", "--quiet", "--bare", "--template="])
                .arg(dir);
            held.store.extend(self.0.opts.limits.op_budget);
            match run_command(init, None, self.0.opts.limits.op_budget) {
                Ok(out) if out.ok => {}
                Ok(out) => return Err(format!("git init failed: {}", first_line(&out.stderr))),
                Err(e) => return Err(self.describe(&e)),
            }
        }
        let info = dir.join("info");
        std::fs::create_dir_all(&info).map_err(|e| format!("cannot set up the store: {e}"))?;
        let attributes = info.join("attributes");
        if std::fs::read_to_string(&attributes).ok().as_deref() != Some(ATTRIBUTES) {
            std::fs::write(&attributes, ATTRIBUTES)
                .map_err(|e| format!("cannot set up the store: {e}"))?;
        }
        let _ = std::fs::write(dir.join("rift-root"), self.0.root.display().to_string());
        let _ = std::fs::write(dir.join("last-used"), now_ms().to_string());

        let mut rules = String::from("# rift snapshot ignore rules for one session\n");
        for pattern in ALWAYS_EXCLUDED {
            rules.push_str(pattern);
            rules.push('\n');
        }
        // A store that lives inside the project (a dotfiles repository in
        // the home directory, say) must not snapshot itself.
        if let Some(base) = dir.parent() {
            if let Some(rel) = self.rel(base) {
                rules.push('/');
                rules.push_str(&escape_pattern(&String::from_utf8_lossy(&rel)));
                rules.push_str("/\n");
            }
        }
        if self.0.opts.user_excludes {
            let global = self.user_excludes_file();
            for file in self.0.project_exclude.iter().chain(global.iter()) {
                if let Ok(text) = std::fs::read_to_string(file) {
                    rules.push_str(&format!("# from {}\n", file.display()));
                    rules.push_str(&text);
                    if !text.ends_with('\n') {
                        rules.push('\n');
                    }
                }
            }
        }
        // Rules added during the session (unborn nested repositories) carry
        // over a re-prepare.
        let mut st = lock(&self.0.status);
        for line in st
            .rules
            .lines()
            .filter(|l| l.starts_with("#+ "))
            .map(String::from)
            .collect::<Vec<_>>()
        {
            rules.push_str(&line);
            rules.push('\n');
            rules.push_str(&line[3..]);
            rules.push('\n');
        }
        st.rules = rules.clone();
        drop(st);
        self.write_rules(&rules)
    }

    fn write_rules(&self, rules: &str) -> Result<(), String> {
        if let Some(parent) = self.0.excludes.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("cannot write the snapshot ignore rules: {e}"))?;
        }
        std::fs::write(&self.0.excludes, rules)
            .map_err(|e| format!("cannot write the snapshot ignore rules: {e}"))
    }

    /// Ignore one more directory for the rest of the session.
    fn add_rule(&self, rule: &str) -> Result<(), String> {
        let rules = {
            let mut st = lock(&self.0.status);
            // The "#+" comment marks the rule as session-added (see prepare).
            st.rules.push_str(&format!("#+ {rule}\n{rule}\n"));
            st.rules.clone()
        };
        self.write_rules(&rules)
    }

    /// The user's global excludes file: `core.excludesFile` as their own
    /// git resolves it, else git's default location.
    fn user_excludes_file(&self) -> Option<PathBuf> {
        let mut cmd = Command::new(&self.0.opts.git);
        for (k, v) in &self.0.opts.ambient_env {
            cmd.env(k, v);
        }
        cmd.arg("-C")
            .arg(&self.0.root)
            .args(["config", "--path", "--get", "core.excludesFile"]);
        let configured = run_command(cmd, None, self.0.opts.limits.op_budget)
            .ok()
            .filter(|o| o.ok)
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|p| !p.is_empty())
            .map(PathBuf::from);
        configured.or_else(|| crate::paths::config_dir().map(|d| d.join("git/ignore")))
    }

    /// Cut a git child off from the user's and the system's configuration.
    fn isolate(&self, cmd: &mut Command) {
        for (k, v) in &self.0.opts.ambient_env {
            cmd.env(k, v);
        }
        for var in SCRUBBED_ENV {
            cmd.env_remove(var);
        }
        cmd.env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("LC_ALL", "C");
        #[cfg(test)]
        if self.0.opts.no_env_isolation {
            return;
        }
        let home = self.0.git_dir.join("home");
        let empty = home.join("gitconfig");
        cmd.env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", &empty)
            .env("GIT_CONFIG_SYSTEM", &empty)
            .env("GIT_ATTR_NOSYSTEM", "1")
            // Belt and braces for a git too old to know GIT_CONFIG_GLOBAL:
            // with no home there is no ~/.gitconfig to find.
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &home);
    }

    /// A git command against the shadow repository.
    fn shadow(&self, args: &[&str]) -> Call<'_> {
        Call {
            snaps: self,
            args: args.iter().map(|a| a.to_string()).collect(),
            extra_config: vec![],
            index: self.index(),
            work_tree: self.0.root.clone(),
            budget: self.0.opts.limits.op_budget,
            held: None,
        }
    }

    fn snapshot_held(&self, held: &Held<'_>) -> Result<TreeId, SnapError> {
        let limits = &self.0.opts.limits;
        let mut cold = !self.index().is_file();
        if cold {
            // The walk below is not a git command; keep the lock ours.
            held.store.extend(limits.cold_budget);
            self.preflight().map_err(|why| self.disable(why))?;
        }
        let (mut retried, mut rebuilt) = (false, false);
        for _ in 0..16 {
            let budget = if cold {
                limits.cold_budget
            } else {
                limits.op_budget
            };
            if !std::mem::replace(&mut lock(&self.0.status).seeded, true) {
                self.include_tracked_ignored(held, budget);
            }
            let mut add = self.shadow(&["add", "-A"]).held(held).budget(budget);
            if cold {
                // Stream blobs into one pack instead of one file each —
                // several times faster where creating files is slow
                // (Windows), and only ever done for the first snapshot.
                add = add.config("core.bigFileThreshold=1");
            }
            let out = match add.run(None) {
                Ok(out) => out,
                Err(GitErr::Timeout) => {
                    return Err(self.disable(format!(
                        "snapshotting {} took longer than {}s",
                        self.0.root.display(),
                        budget.as_secs()
                    )))
                }
                Err(e) => return Err(self.disable(self.describe(&e))),
            };
            if out.ok {
                let tree = self
                    .shadow(&["write-tree"])
                    .held(held)
                    .budget(budget)
                    .run(None);
                return match tree {
                    Ok(t) if t.ok => match TreeId::parse(&String::from_utf8_lossy(&t.stdout)) {
                        Some(id) => {
                            lock(&self.0.status).strikes = 0;
                            Ok(id)
                        }
                        None => Err(self.strike("git write-tree gave no tree id".into())),
                    },
                    Ok(t) => Err(self.strike(first_line(&t.stderr))),
                    Err(GitErr::Timeout) => Err(self.disable(format!(
                        "snapshotting {} took longer than {}s",
                        self.0.root.display(),
                        budget.as_secs()
                    ))),
                    Err(e) => Err(self.disable(self.describe(&e))),
                };
            }
            // An unborn nested repository makes `git add` fail outright;
            // each one found is ignored for the session and the add retried.
            if let Some(dir) = unborn_repository(&out.stderr) {
                let rule = format!("/{}/", escape_pattern(dir.trim_end_matches('/')));
                if self.add_rule(&rule).is_ok() {
                    continue;
                }
            }
            // A damaged index would fail every snapshot from here on. It is
            // only a cache of the working tree: start it over.
            if !rebuilt && index_unusable(&out.stderr) {
                rebuilt = true;
                cold = true;
                let _ = std::fs::remove_file(self.index());
                lock(&self.0.status).seeded = false;
                continue;
            }
            // Files come and go under a running build; one immediate retry
            // rides that out.
            if !retried {
                retried = true;
                continue;
            }
            return Err(self.strike(first_line(&out.stderr)));
        }
        Err(self.strike("too many unborn nested repositories".into()))
    }

    /// Files the project's repository tracks although an ignore rule
    /// matches them (somebody force-added them). `git add -A` passes those
    /// by, yet they are tracked work like any other — so once per session
    /// they are put into the snapshot index by name; from then on git keeps
    /// following them. Best effort: on any trouble they simply stay out.
    fn include_tracked_ignored(&self, held: &Held<'_>, budget: Duration) {
        if !self.0.in_repo {
            return;
        }
        let limits = &self.0.opts.limits;
        // The user's own git reads their index. Nothing is written, and
        // nothing of theirs is run: reading an index would otherwise start
        // a configured fsmonitor hook.
        let mut probe = Command::new(&self.0.opts.git);
        for (k, v) in &self.0.opts.ambient_env {
            probe.env(k, v);
        }
        probe
            .env("GIT_OPTIONAL_LOCKS", "0")
            .arg("-C")
            .arg(&self.0.root)
            .args(["-c", "core.fsmonitor=false", "-c"])
            .arg(config_path(
                "core.hooksPath",
                &self.0.git_dir.join("no-hooks"),
            ))
            .args([
                "ls-files",
                "-z",
                "--cached",
                "--ignored",
                "--exclude-standard",
            ]);
        held.store.extend(limits.op_budget + Duration::from_secs(5));
        let Ok(listed) = run_command(probe, None, limits.op_budget) else {
            return;
        };
        if !listed.ok {
            return;
        }
        let mut links: HashMap<Vec<u8>, bool> = HashMap::new();
        let (mut input, mut files, mut bytes) = (Vec::<u8>::new(), 0u64, 0u64);
        for path in listed.stdout.split(|b| *b == 0).filter(|p| !p.is_empty()) {
            let Ok(meta) = std::fs::symlink_metadata(self.abs(path)) else {
                continue;
            };
            if meta.is_dir() || always_excluded(path) || self.behind_link(path, &mut links) {
                continue;
            }
            files += 1;
            bytes += meta.len();
            // The same ceilings as for the tree itself (a committed
            // node_modules is not worth a second copy).
            if files > limits.max_files || bytes > limits.max_bytes {
                return;
            }
            input.extend_from_slice(path);
            input.push(0);
        }
        if input.is_empty() {
            return;
        }
        let added = self
            .shadow(&["update-index", "--add", "-z", "--stdin"])
            .held(held)
            .budget(budget)
            .run(Some(input));
        if added.is_err() {
            // Killed on the time budget: its lock must not block what follows.
            let _ = std::fs::remove_file(self.0.git_dir.join("index.lock"));
        }
    }

    /// Before a project's first snapshot: is the tree small enough to hash
    /// and store at all? Counts what `git add -A` would take in — files
    /// outside the ignore rules, nested repositories skipped — and stops at
    /// the ceiling.
    fn preflight(&self) -> Result<(), String> {
        let limits = &self.0.opts.limits;
        let mut walk = ignore::WalkBuilder::new(&self.0.root);
        walk.hidden(false)
            .parents(false)
            .ignore(false)
            .git_global(false)
            .git_exclude(false)
            .git_ignore(true)
            .require_git(false)
            .follow_links(false);
        let _ = walk.add_ignore(&self.0.excludes);
        walk.filter_entry(|e| {
            if e.file_name() == ".git" {
                return false;
            }
            let is_dir = e.file_type().is_some_and(|t| t.is_dir());
            !(is_dir && e.depth() > 0 && e.path().join(".git").exists())
        });
        let (mut files, mut bytes) = (0u64, 0u64);
        for entry in walk.build().flatten() {
            if entry.file_type().is_some_and(|t| t.is_dir()) {
                continue;
            }
            files += 1;
            bytes += entry.metadata().map(|m| m.len()).unwrap_or(0);
            if files > limits.max_files {
                return Err(format!(
                    "{} has more than {} files outside its ignore rules",
                    self.0.root.display(),
                    limits.max_files
                ));
            }
            if bytes > limits.max_bytes {
                return Err(format!(
                    "{} holds more than {} MB outside its ignore rules",
                    self.0.root.display(),
                    limits.max_bytes >> 20
                ));
            }
        }
        Ok(())
    }

    /// Which of `paths` the ignore rules of `tree` hide. The rules are
    /// evaluated in a scratch work tree holding nothing but that tree's
    /// `.gitignore` files, so what is on disk now cannot leak in. `None` =
    /// could not tell (callers then protect every path).
    fn ignored_under(&self, tree: &TreeId, paths: &[Vec<u8>]) -> Option<HashSet<Vec<u8>>> {
        if paths.is_empty() {
            return Some(HashSet::new());
        }
        let scratch = self.scratch_path("rules");
        let work = scratch.join("tree");
        let index = scratch.join("index");
        std::fs::create_dir_all(&work).ok()?;
        let result = (|| {
            let listing = self
                .shadow(&["ls-tree", "-r", "-z", tree.as_str()])
                .run(None)
                .ok()
                .filter(|o| o.ok)?;
            let mut rule_files: Vec<u8> = vec![];
            for rec in listing.stdout.split(|b| *b == 0) {
                let Some(tab) = rec.iter().position(|b| *b == b'\t') else {
                    continue;
                };
                let (meta, path) = (&rec[..tab], &rec[tab + 1..]);
                let regular = meta.starts_with(b"100644 ") || meta.starts_with(b"100755 ");
                if regular && path.rsplit(|b| *b == b'/').next() == Some(b".gitignore".as_slice()) {
                    rule_files.extend_from_slice(path);
                    rule_files.push(0);
                }
            }
            if !rule_files.is_empty() {
                self.shadow(&["read-tree", tree.as_str()])
                    .index(&index)
                    .work_tree(&work)
                    .run(None)
                    .ok()
                    .filter(|o| o.ok)?;
                self.shadow(&["checkout-index", "-z", "--stdin"])
                    .index(&index)
                    .work_tree(&work)
                    .run(Some(rule_files))
                    .ok()
                    .filter(|o| o.ok)?;
            }
            self.ignored(
                self.shadow(&["check-ignore", "--no-index", "-z", "--stdin"])
                    .index(&index)
                    .work_tree(&work),
                paths,
            )
        })();
        let _ = std::fs::remove_dir_all(&scratch);
        result
    }

    /// Run a prepared `check-ignore --stdin -z` over `paths`: the ones it
    /// reports as ignored, or `None` if it could not tell.
    fn ignored(&self, check: Call<'_>, paths: &[Vec<u8>]) -> Option<HashSet<Vec<u8>>> {
        let mut input: Vec<u8> = vec![];
        for p in paths {
            // check-ignore reads pathspecs: keep a leading ':' from being
            // taken for pathspec magic.
            if p.starts_with(b":") {
                input.extend_from_slice(b"./");
            }
            input.extend_from_slice(p);
            input.push(0);
        }
        let out = check.run(Some(input)).ok()?;
        // Exit 1 = "none of them is ignored"; a failure says why on stderr.
        if !out.ok && !out.stderr.trim().is_empty() {
            return None;
        }
        Some(
            out.stdout
                .split(|b| *b == 0)
                .filter(|p| !p.is_empty())
                .map(|p| p.strip_prefix(b"./").unwrap_or(p).to_vec())
                .collect(),
        )
    }

    /// Daily housekeeping: prune objects no recent snapshot references,
    /// keep the store under its cap, clear leftovers, and drop the stores
    /// of projects that have not been opened for a month.
    fn maintain(&self) {
        let dir = &self.0.git_dir;
        let stamp = dir.join("maintained");
        if age_of(&stamp).is_some_and(|age| age < MAINTAIN_EVERY) {
            return;
        }
        {
            let Ok(held) = self.hold() else { return };
            let _ = std::fs::write(&stamp, now_ms().to_string());
            let budget = self.0.opts.limits.cold_budget;
            // Unreferenced-but-recent objects — and everything reachable
            // from them — survive a prune, and the index is a root, so
            // every snapshot younger than the cutoff stays whole.
            let prune = |days: u64| {
                let expire = format!("--expire={days}.days.ago");
                let _ = self
                    .shadow(&["prune", expire.as_str()])
                    .held(&held)
                    .budget(budget)
                    .run(None);
            };
            prune(OBJECT_KEEP_DAYS);
            let cap = self.0.opts.limits.store_cap;
            if dir_size(&dir.join("objects")) > cap {
                prune(1);
            }
            if dir_size(&dir.join("objects")) > cap {
                // Still over: start the store again from nothing. Sessions
                // holding older snapshots find them gone and fall back to
                // the edit journal.
                let _ = std::fs::remove_file(self.index());
                let _ = std::fs::remove_dir_all(dir.join("objects"));
                let _ = std::fs::create_dir_all(dir.join("objects/info"));
                let _ = std::fs::create_dir_all(dir.join("objects/pack"));
            }
            let day = Duration::from_secs(24 * 60 * 60);
            clear_older(&dir.join("tmp"), day);
            clear_older(&dir.join("sessions"), day * PROJECT_IDLE_DAYS as u32);
        }
        // Other projects' stores, unused for a month.
        let Some(base) = dir.parent() else { return };
        let Ok(entries) = std::fs::read_dir(base) else {
            return;
        };
        let idle = Duration::from_secs(PROJECT_IDLE_DAYS * 24 * 60 * 60);
        for entry in entries.flatten() {
            let other = entry.path();
            if other == *dir || !other.join("rift-root").is_file() {
                continue;
            }
            let unused = age_of(&other.join("last-used")).is_some_and(|age| age > idle);
            let lock_file = other.join("rift.lock");
            let locked = lock_file.exists() && !StoreLock::stale(&lock_file);
            if unused && !locked {
                let _ = std::fs::remove_dir_all(&other);
            }
        }
    }
}

impl Status {
    /// The first snapshot exists — a busy store is then just contention.
    fn prepared_and_warm(&self, index: &Path) -> bool {
        self.prepared && index.is_file()
    }
}

/// One shadow git invocation.
struct Call<'a> {
    snaps: &'a Snapshots,
    args: Vec<String>,
    extra_config: Vec<String>,
    index: PathBuf,
    work_tree: PathBuf,
    budget: Duration,
    held: Option<&'a StoreLock>,
}

impl<'a> Call<'a> {
    fn held(mut self, held: &'a Held<'_>) -> Self {
        self.held = Some(&held.store);
        self
    }

    fn budget(mut self, budget: Duration) -> Self {
        self.budget = budget;
        self
    }

    fn config(mut self, setting: &str) -> Self {
        self.extra_config.push(setting.to_string());
        self
    }

    fn index(mut self, index: &Path) -> Self {
        self.index = index.to_path_buf();
        self
    }

    fn work_tree(mut self, dir: &Path) -> Self {
        self.work_tree = dir.to_path_buf();
        self
    }

    fn run(self, stdin: Option<Vec<u8>>) -> Result<GitOut, GitErr> {
        let inner = &self.snaps.0;
        let mut cmd = Command::new(&inner.opts.git);
        self.snaps.isolate(&mut cmd);
        cmd.env("GIT_DIR", &inner.git_dir)
            .env("GIT_WORK_TREE", &self.work_tree)
            .env("GIT_INDEX_FILE", &self.index)
            .current_dir(&self.work_tree);
        for setting in PINNED_CONFIG {
            cmd.args(["-c", setting]);
        }
        // Paths that do not exist: no hooks directory, no attributes file.
        cmd.arg("-c")
            .arg(config_path(
                "core.hooksPath",
                &inner.git_dir.join("no-hooks"),
            ))
            .arg("-c")
            .arg(config_path(
                "core.attributesFile",
                &inner.git_dir.join("no-attributes"),
            ))
            .arg("-c")
            .arg(config_path("core.excludesFile", &inner.excludes));
        for setting in &self.extra_config {
            cmd.args(["-c", setting]);
        }
        cmd.args(&self.args);
        if let Some(lock) = self.held {
            lock.extend(self.budget + Duration::from_secs(5));
        }
        run_command(cmd, stdin, self.budget)
    }
}

/// `key=<path>` for `-c`, with forward slashes (git reads both on Windows,
/// and a backslash never needs second-guessing this way).
fn config_path(key: &str, path: &Path) -> String {
    format!("{key}={}", path.to_string_lossy().replace('\\', "/"))
}

/// Run a command to completion within `budget`, feeding `stdin` and
/// collecting both output streams; past the budget the child is killed.
fn run_command(
    mut cmd: Command,
    stdin: Option<Vec<u8>>,
    budget: Duration,
) -> Result<GitOut, GitErr> {
    cmd.stdin(if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        // No console window flashing up when rift itself has none (the
        // desktop app, the VS Code extension).
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn().map_err(GitErr::Spawn)?;
    let deadline = Instant::now() + budget;
    let (tx, rx) = std::sync::mpsc::channel::<(bool, Vec<u8>)>();
    let mut pending = 0;
    if let Some(mut out) = child.stdout.take() {
        pending += 1;
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut buf = vec![];
            let _ = out.read_to_end(&mut buf);
            let _ = tx.send((false, buf));
        });
    }
    if let Some(mut err) = child.stderr.take() {
        pending += 1;
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut buf = vec![];
            let _ = err.read_to_end(&mut buf);
            let _ = tx.send((true, buf));
        });
    }
    drop(tx);
    if let (Some(mut pipe), Some(input)) = (child.stdin.take(), stdin) {
        std::thread::spawn(move || {
            let _ = pipe.write_all(&input);
        });
    }
    let (mut stdout, mut stderr) = (vec![], vec![]);
    let kill = |child: &mut std::process::Child| {
        let _ = child.kill();
        let _ = child.wait();
        GitErr::Timeout
    };
    // Both pipes close when the child exits, so waiting on them is waiting
    // on the child — without polling.
    while pending > 0 {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok((true, buf)) => stderr = buf,
            Ok((false, buf)) => stdout = buf,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => return Err(kill(&mut child)),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
        pending -= 1;
    }
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => return Err(kill(&mut child)),
            Ok(None) => std::thread::sleep(Duration::from_millis(1)),
            Err(e) => return Err(GitErr::Spawn(e)),
        }
    };
    Ok(GitOut {
        ok: status.success(),
        stdout,
        stderr: String::from_utf8_lossy(&stderr).to_string(),
    })
}

/// `git diff-tree --raw -z` output → changes. Each record is
/// `:<old mode> <new mode> <old id> <new id> <status>\0<path>\0`.
fn parse_raw_diff(buf: &[u8]) -> Option<Vec<Change>> {
    let mut out = vec![];
    let mut fields = buf.split(|b| *b == 0);
    while let Some(meta) = fields.next() {
        if meta.is_empty() {
            continue;
        }
        let meta = std::str::from_utf8(meta).ok()?.strip_prefix(':')?;
        let mut parts = meta.split(' ');
        let (old_mode, _new_mode, old_id) = (parts.next()?, parts.next()?, parts.next()?);
        let path = fields.next().filter(|p| !p.is_empty())?;
        let before = (!old_mode.trim_matches('0').is_empty()).then(|| Entry {
            mode: old_mode.to_string(),
            oid: old_id.to_string(),
        });
        out.push(Change {
            path: path.to_vec(),
            before,
            protected: false,
        });
    }
    Some(out)
}

/// The directory git names in "error: 'dir/' does not have a commit checked
/// out" — a nested repository with no commit yet, which `git add` cannot
/// record and will not skip.
fn unborn_repository(stderr: &str) -> Option<&str> {
    stderr.lines().find_map(|line| {
        let rest = line.strip_prefix("error: '")?;
        let (dir, tail) = rest.split_once('\'')?;
        tail.contains("does not have a commit checked out")
            .then_some(dir)
    })
}

/// Does git's complaint say the index file itself is damaged?
fn index_unusable(stderr: &str) -> bool {
    [
        "index file corrupt",
        "index file smaller than expected",
        "bad signature",
        "bad index",
        "index uses",
    ]
    .iter()
    .any(|sign| stderr.contains(sign))
}

/// Is `path` inside a directory the snapshots never look into
/// ([`ALWAYS_EXCLUDED`])?
fn always_excluded(path: &[u8]) -> bool {
    let mut parts: Vec<&[u8]> = path.split(|b| *b == b'/').collect();
    parts.pop();
    parts.iter().any(|dir| {
        ALWAYS_EXCLUDED
            .iter()
            .any(|rule| rule.trim_end_matches('/').as_bytes() == *dir)
    })
}

/// Escape the characters a gitignore pattern treats specially, so a
/// directory name is matched literally.
fn escape_pattern(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for c in path.chars() {
        if matches!(c, '\\' | '*' | '?' | '[' | ']' | '!' | '#' | ' ') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn first_line(text: &str) -> String {
    let line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    if line.is_empty() {
        "git failed without a message".into()
    } else {
        line.trim().to_string()
    }
}

/// Lexically normalized path: `.` dropped, `..` resolved, native separators.
fn tidy(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// `path` below `root`, as a git-spelled relative path.
fn relative_to(root: &Path, path: &Path) -> Option<Vec<u8>> {
    let mut rest = path.components();
    for want in root.components() {
        let have = rest.next()?;
        let same = if cfg!(windows) {
            have.as_os_str()
                .to_string_lossy()
                .eq_ignore_ascii_case(&want.as_os_str().to_string_lossy())
        } else {
            have == want
        };
        if !same {
            return None;
        }
    }
    let mut out: Vec<u8> = vec![];
    for part in rest {
        if !out.is_empty() {
            out.push(b'/');
        }
        out.extend_from_slice(&os_to_bytes(part.as_os_str()));
    }
    (!out.is_empty()).then_some(out)
}

/// Where `path` really is: its deepest existing ancestor canonicalized,
/// the rest appended (the file itself may be gone by now).
fn real_path(path: &Path) -> Option<PathBuf> {
    let path = tidy(path);
    let mut missing: Vec<std::ffi::OsString> = vec![];
    let mut at = path.as_path();
    loop {
        if let Ok(mut real) = std::fs::canonicalize(at) {
            for part in missing.iter().rev() {
                real.push(part);
            }
            return Some(real);
        }
        missing.push(at.file_name()?.to_os_string());
        at = at.parent()?;
    }
}

fn is_home(root: &Path) -> bool {
    crate::paths::home_dir().is_some_and(|home| tidy(&home) == *root)
}

/// FNV-1a over the normalized root path — stable, dependency-free naming
/// for the per-project store (same scheme as the outline cache).
fn root_key(root: &Path) -> String {
    let mut text = root.to_string_lossy().replace('\\', "/");
    if cfg!(windows) {
        text = text.to_lowercase();
    }
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in text.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

fn age_of(path: &Path) -> Option<Duration> {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
}

fn dir_size(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|e| match e.metadata() {
            Ok(m) if m.is_dir() => dir_size(&e.path()),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
        .sum()
}

/// Remove the entries of `dir` not modified for `older`.
fn clear_older(dir: &Path, older: Duration) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if age_of(&path).is_some_and(|age| age > older) {
            let _ = if path.is_dir() {
                std::fs::remove_dir_all(&path)
            } else {
                std::fs::remove_file(&path)
            };
        }
    }
}

#[cfg(unix)]
fn os_from_bytes(bytes: &[u8]) -> std::ffi::OsString {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::OsStr::from_bytes(bytes).to_os_string()
}

#[cfg(not(unix))]
fn os_from_bytes(bytes: &[u8]) -> std::ffi::OsString {
    String::from_utf8_lossy(bytes).to_string().into()
}

#[cfg(unix)]
fn os_to_bytes(s: &std::ffi::OsStr) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    s.as_bytes().to_vec()
}

#[cfg(not(unix))]
fn os_to_bytes(s: &std::ffi::OsStr) -> Vec<u8> {
    s.to_string_lossy().as_bytes().to_vec()
}

#[cfg(test)]
mod tests;
