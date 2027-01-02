//! What changed this turn, by content.
//!
//! A baseline is taken just before the first tool call that could modify
//! files. Later snapshots are compared with it, so a check's result can be
//! tied to the exact contents it ran against, and edits made by shell
//! commands or sub-agents count as well as `write`/`edit`. In a git
//! repository git names the candidates; elsewhere (and for a sub-agent,
//! whose siblings edit the same checkout) only the files this agent's own
//! tools touched are considered.

use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Past this many dirty files, tracking them costs more than it is worth.
const MAX_FILES: usize = 4000;
/// Files larger than this are identified by size and modification time.
const MAX_HASHED_BYTES: u64 = 8 << 20;
/// Already-dirty files whose text is kept so a review sees only this turn.
const MAX_KEPT_BYTES: usize = 256 << 10;
const MAX_KEPT_TOTAL: usize = 4 << 20;
const GIT_TIMEOUT: Duration = Duration::from_secs(10);
/// Git's built-in empty tree, the base in a repository with no commits.
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// Absolute path → content hash; `None` = the file does not exist.
pub(crate) type Snapshot = BTreeMap<PathBuf, Option<u64>>;

#[derive(Debug, Clone)]
pub(crate) struct GitBase {
    pub root: PathBuf,
    pub commit: String,
}

#[derive(Debug, Default)]
pub(crate) struct Workspace {
    /// `None` outside git, or when only touched files are tracked.
    pub git: Option<GitBase>,
    baseline: Snapshot,
    /// Text of files that were already modified when the turn began.
    kept: BTreeMap<PathBuf, Vec<u8>>,
}

impl Workspace {
    /// Record the state before the agent changes anything. `None` when git
    /// is too slow or the tree too dirty to follow; the gates then stay off.
    pub async fn begin(cwd: &Path, touched_only: bool) -> Option<Self> {
        if touched_only {
            return Some(Self::default());
        }
        let Some(root) = git(cwd, &["rev-parse", "--show-toplevel"]).await? else {
            return Some(Self::default());
        };
        let root = PathBuf::from(String::from_utf8_lossy(&root).trim_end());
        let commit = match git(&root, &["rev-parse", "--verify", "-q", "HEAD"]).await? {
            Some(c) => String::from_utf8_lossy(&c).trim().to_string(),
            None => EMPTY_TREE.to_string(),
        };
        // Use the spelling of the path the tools use (git resolves links).
        let root = spell_like(cwd, root);
        let base = GitBase { root, commit };
        let paths = dirty_paths(&base).await?;
        let (baseline, kept) = tokio::task::spawn_blocking(move || {
            let mut kept = BTreeMap::new();
            let mut total = 0;
            for p in &paths {
                let small = std::fs::metadata(p)
                    .is_ok_and(|m| m.is_file() && m.len() < MAX_KEPT_BYTES as u64);
                if small && total < MAX_KEPT_TOTAL {
                    if let Ok(bytes) = std::fs::read(p) {
                        total += bytes.len();
                        kept.insert(p.clone(), bytes);
                    }
                }
            }
            (hash_all(paths), kept)
        })
        .await
        .ok()?;
        Some(Self {
            git: Some(base),
            baseline,
            kept,
        })
    }

    /// A tool is about to write this file. Outside git this is the only way
    /// to learn what it held before.
    pub fn touch(&mut self, path: &Path) {
        if self.git.is_none() && !self.baseline.contains_key(path) {
            self.baseline.insert(path.to_path_buf(), hash_file(path));
            if let Ok(bytes) = std::fs::read(path) {
                if bytes.len() < MAX_KEPT_BYTES {
                    self.kept.insert(path.to_path_buf(), bytes);
                }
            }
        }
    }

    /// Files whose content differs from the baseline, with their content now.
    pub async fn changed(&self) -> Option<Snapshot> {
        let mut paths = match &self.git {
            Some(base) => dirty_paths(base).await?,
            None => vec![],
        };
        // Dirty before the turn and clean now is a change too.
        paths.extend(self.baseline.keys().cloned());
        paths.sort();
        paths.dedup();
        let now = tokio::task::spawn_blocking(move || hash_all(paths))
            .await
            .ok()?;
        Some(
            now.into_iter()
                .filter(|(p, h)| match self.baseline.get(p) {
                    Some(before) => before != h,
                    None => true,
                })
                .collect(),
        )
    }

    /// The file's content before this turn; `None` = it did not exist (or
    /// was not kept).
    pub async fn before(&self, path: &Path) -> Option<Vec<u8>> {
        if let Some(bytes) = self.kept.get(path) {
            return Some(bytes.clone());
        }
        if self.baseline.contains_key(path) {
            return None;
        }
        let base = self.git.as_ref()?;
        let rel = relative(&base.root, path);
        git(&base.root, &["show", &format!("{}:{rel}", base.commit)]).await?
    }
}

/// `path` relative to `root`, with forward slashes.
pub(crate) fn relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Git prints its root with links resolved and, on Windows, forward slashes.
/// When `cwd` is the same directory or below it, derive the root from `cwd`
/// instead so paths compare equal to the ones the tools produce.
fn spell_like(cwd: &Path, root: PathBuf) -> PathBuf {
    let (Ok(real_cwd), Ok(real_root)) = (cwd.canonicalize(), root.canonicalize()) else {
        return root;
    };
    let Ok(below) = real_cwd.strip_prefix(&real_root) else {
        return root;
    };
    let mut out = cwd.to_path_buf();
    for _ in below.components() {
        if !out.pop() {
            return root;
        }
    }
    match out.canonicalize() {
        Ok(p) if p == real_root => out,
        _ => root,
    }
}

/// Files that differ from the base commit, plus untracked ones.
async fn dirty_paths(base: &GitBase) -> Option<Vec<PathBuf>> {
    let tracked = git(
        &base.root,
        &[
            "diff",
            "--name-only",
            "--no-renames",
            "--no-ext-diff",
            "-z",
            &base.commit,
            "--",
        ],
    )
    .await??;
    let untracked = git(
        &base.root,
        &["ls-files", "--others", "--exclude-standard", "-z"],
    )
    .await??;
    let mut out = vec![];
    for name in tracked
        .split(|b| *b == 0)
        .chain(untracked.split(|b| *b == 0))
    {
        if name.is_empty() {
            continue;
        }
        if out.len() >= MAX_FILES {
            return None;
        }
        // Component by component, so Windows gets its own separators.
        let mut p = base.root.clone();
        p.extend(String::from_utf8_lossy(name).split('/'));
        out.push(p);
    }
    Some(out)
}

/// Run git. Outer `None` = it could not run or timed out; inner `None` = it
/// exited non-zero.
pub(crate) async fn git(dir: &Path, args: &[&str]) -> Option<Option<Vec<u8>>> {
    let run = tokio::process::Command::new("git")
        // Never start a hook-like helper or contend for the index lock.
        .args(["-c", "core.fsmonitor=false"])
        .args(args)
        .current_dir(dir)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(GIT_TIMEOUT, run).await {
        Ok(Ok(out)) => Some(out.status.success().then_some(out.stdout)),
        // No git on this machine: the same as not being in a repository.
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => Some(None),
        _ => None,
    }
}

fn hash_all(paths: Vec<PathBuf>) -> Snapshot {
    paths
        .into_iter()
        .map(|p| {
            let h = hash_file(&p);
            (p, h)
        })
        .collect()
}

fn hash_file(path: &Path) -> Option<u64> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    if meta.is_symlink() {
        std::fs::read_link(path).ok()?.hash(&mut h);
    } else if meta.is_dir() {
        // A nested repository shows up as a directory; its content is its own.
        0u8.hash(&mut h);
    } else if meta.len() > MAX_HASHED_BYTES {
        meta.len().hash(&mut h);
        meta.modified().ok().hash(&mut h);
    } else {
        std::fs::read(path).ok()?.hash(&mut h);
    }
    Some(h.finish())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn temp_dir(name: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rift-modulator-{name}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    pub(crate) fn run_git(dir: &Path, args: &[&str]) {
        let ok = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(ok.status.success(), "git {args:?}: {ok:?}");
    }

    fn names(root: &Path, s: &Snapshot) -> Vec<String> {
        s.keys().map(|p| relative(root, p)).collect()
    }

    #[tokio::test]
    async fn git_changes_are_measured_from_the_start_of_the_turn() {
        let dir = temp_dir("git");
        run_git(&dir, &["init", "-q"]);
        for f in ["a.rs", "b.rs", "c.rs"] {
            std::fs::write(dir.join(f), "one\n").unwrap();
        }
        std::fs::write(dir.join(".gitignore"), "target/\n").unwrap();
        run_git(&dir, &["add", "."]);
        run_git(&dir, &["commit", "-qm", "x"]);
        // Somebody else's unfinished work.
        std::fs::write(dir.join("b.rs"), "theirs\n").unwrap();

        let ws = Workspace::begin(&dir, false).await.unwrap();
        assert!(ws.changed().await.unwrap().is_empty());

        std::fs::write(dir.join("a.rs"), "two\n").unwrap();
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/new.rs"), "new\n").unwrap();
        std::fs::create_dir_all(dir.join("target")).unwrap();
        std::fs::write(dir.join("target/x"), "ignored").unwrap();
        let first = ws.changed().await.unwrap();
        assert_eq!(names(&dir, &first), vec!["a.rs", "src/new.rs"]);

        // Committing does not hide the work, and content decides equality.
        run_git(&dir, &["add", "a.rs"]);
        run_git(&dir, &["commit", "-qm", "y"]);
        assert_eq!(ws.changed().await.unwrap(), first);
        std::fs::write(dir.join("a.rs"), "three\n").unwrap();
        assert_ne!(ws.changed().await.unwrap(), first);

        // Undoing everything leaves nothing to check.
        std::fs::write(dir.join("a.rs"), "one\n").unwrap();
        std::fs::remove_file(dir.join("src/new.rs")).unwrap();
        assert!(ws.changed().await.unwrap().is_empty());

        // Previously dirty files are compared with what they held then.
        std::fs::write(dir.join("b.rs"), "mine\n").unwrap();
        assert_eq!(names(&dir, &ws.changed().await.unwrap()), vec!["b.rs"]);
        assert_eq!(ws.before(&dir.join("b.rs")).await.unwrap(), b"theirs\n");
        assert_eq!(ws.before(&dir.join("c.rs")).await.unwrap(), b"one\n");
        assert!(ws.before(&dir.join("nope.rs")).await.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_repository_without_commits_works() {
        let dir = temp_dir("unborn");
        run_git(&dir, &["init", "-q"]);
        std::fs::write(dir.join("old.py"), "x\n").unwrap();
        let ws = Workspace::begin(&dir, false).await.unwrap();
        std::fs::write(dir.join("new.py"), "x\n").unwrap();
        assert_eq!(names(&dir, &ws.changed().await.unwrap()), vec!["new.py"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn without_git_only_touched_files_count() {
        let dir = temp_dir("plain");
        let mut ws = Workspace::begin(&dir, true).await.unwrap();
        let (a, b) = (dir.join("a.py"), dir.join("b.py"));
        ws.touch(&a);
        std::fs::write(&a, "x").unwrap();
        std::fs::write(&b, "sibling agent").unwrap();
        ws.touch(&a);
        assert_eq!(names(&dir, &ws.changed().await.unwrap()), vec!["a.py"]);
        std::fs::remove_file(&a).unwrap();
        assert!(ws.changed().await.unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
