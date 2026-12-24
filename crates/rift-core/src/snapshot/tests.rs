//! Snapshot tests. Everything runs in a scratch directory under the system
//! temp dir — a throwaway project, a throwaway snapshot store, a throwaway
//! "user" git configuration — never the real user data dir. Tests need a
//! `git` on PATH and skip themselves without one.

use super::*;
use crate::agent::{Agent, AgentConfig, AgentEvent};
use crate::tools::{Mechanism, Restore, ToolCtx, ToolRegistry};
use rift_provider::{
    ChatOutcome, ChatRequest, ChatStats, Message, ModelCapabilities, ModelEntry, Provider, Role,
    StreamDelta, ToolCall, ToolCallFunction,
};
use std::collections::{BTreeMap, VecDeque};
use tokio_util::sync::CancellationToken;

static SANDBOX_SEQ: AtomicU64 = AtomicU64::new(0);

fn git_installed() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// One scratch project (a git repository) plus the snapshot store and the
/// stand-in user environment that go with it.
struct Sandbox {
    dir: PathBuf,
    /// The project root, spelled the way git reports it.
    root: PathBuf,
    /// Where the snapshot stores go (`<data dir>/rift/snapshots`).
    base: PathBuf,
    /// The stand-in for the user's own git environment.
    env: Vec<(String, String)>,
}

impl Sandbox {
    fn new(name: &str) -> Option<Self> {
        Self::build(name, true)
    }

    /// A directory that is *not* a git repository.
    fn plain(name: &str) -> Option<Self> {
        Self::build(name, false)
    }

    fn build(name: &str, repo: bool) -> Option<Self> {
        if !git_installed() {
            eprintln!("skipped: git is not installed");
            return None;
        }
        let dir = std::env::temp_dir().join(format!(
            "rift-snap-{}-{}-{name}",
            std::process::id(),
            SANDBOX_SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let proj = dir.join("proj");
        let home = dir.join("home");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let config = dir.join("user-gitconfig");
        std::fs::write(&config, "").unwrap();
        let env = vec![
            (
                "GIT_CONFIG_GLOBAL".to_string(),
                config.display().to_string(),
            ),
            ("GIT_CONFIG_NOSYSTEM".to_string(), "1".to_string()),
            ("HOME".to_string(), home.display().to_string()),
            (
                "XDG_CONFIG_HOME".to_string(),
                home.join(".config").display().to_string(),
            ),
            // The temp dir may itself sit inside somebody's repository.
            (
                "GIT_CEILING_DIRECTORIES".to_string(),
                dir.display().to_string(),
            ),
        ];
        let mut sb = Self {
            base: dir.join("data/rift/snapshots"),
            root: tidy(&std::path::absolute(&proj).unwrap()),
            dir,
            env,
        };
        if repo {
            sb.user_git(&["init", "-q"]);
            let top = sb.user_git(&["rev-parse", "--show-toplevel"]);
            sb.root = tidy(Path::new(top.trim()));
        }
        Some(sb)
    }

    /// Run the *project's own* git (the user's view of their repository).
    fn user_git(&self, args: &[&str]) -> String {
        self.git_in(&self.root, args)
    }

    fn git_in(&self, dir: &Path, args: &[&str]) -> String {
        let mut cmd = Command::new("git");
        for (k, v) in &self.env {
            cmd.env(k, v);
        }
        let out = cmd
            .current_dir(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).to_string()
    }

    fn opts(&self) -> SnapshotOptions {
        let mut opts = SnapshotOptions::new(self.base.clone());
        opts.ambient_env = self.env.clone();
        opts.user_excludes = false;
        opts
    }

    fn open(&self) -> Snapshots {
        Snapshots::open(&self.root, self.opts()).expect("snapshot store should open")
    }

    fn path(&self, rel: &str) -> PathBuf {
        let mut p = self.root.clone();
        for part in rel.split('/') {
            p.push(part);
        }
        p
    }

    fn write(&self, rel: &str, bytes: impl AsRef<[u8]>) {
        let path = self.path(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    fn read(&self, rel: &str) -> Vec<u8> {
        std::fs::read(self.path(rel)).unwrap_or_else(|e| panic!("reading {rel}: {e}"))
    }

    fn exists(&self, rel: &str) -> bool {
        self.path(rel).exists()
    }

    /// Every file of the project (the project's `.git` aside), by relative
    /// path — two equal maps are two byte-identical trees.
    fn tree(&self) -> BTreeMap<String, Vec<u8>> {
        let mut out = files_under(&self.root);
        out.retain(|rel, _| !rel.starts_with(".git/"));
        out
    }
}

/// Every file below `dir`, by `/`-separated relative path.
fn files_under(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(dir: &Path, prefix: &str, out: &mut BTreeMap<String, Vec<u8>>) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let rel = format!("{prefix}{}", entry.file_name().to_string_lossy());
            if entry.path().is_dir() {
                walk(&entry.path(), &format!("{rel}/"), out);
            } else {
                out.insert(rel, std::fs::read(entry.path()).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, "", &mut out);
    out
}

/// git marks its object files read-only; clear that so a scratch directory
/// can be removed on every platform.
fn make_writable(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            make_writable(&path);
        } else if meta.permissions().readonly() {
            let mut perms = meta.permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            let _ = std::fs::set_permissions(&path, perms);
        }
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        make_writable(&self.dir);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Link `link` to the directory `target`: a symlink, or on Windows a
/// junction (which needs no privilege). False if the platform refuses.
fn link_dir(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).is_ok()
    }
    #[cfg(windows)]
    {
        Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }
}

/// Remove a directory link itself, never what it points at.
fn unlink_dir(link: &Path) {
    if cfg!(windows) {
        let _ = std::fs::remove_dir(link);
    } else {
        let _ = std::fs::remove_file(link);
    }
}

/// Plan "put every changed path back the way it was".
fn plan_from(changes: &[Change]) -> Vec<RestoreItem> {
    changes
        .iter()
        .map(|c| RestoreItem {
            path: c.path.clone(),
            target: c.before.clone(),
            protected: c.protected,
        })
        .collect()
}

fn outcome(applied: &Applied, rel: &str) -> Option<Outcome> {
    applied
        .items
        .iter()
        .find(|(_, p)| p.as_slice() == rel.as_bytes())
        .map(|(o, _)| *o)
}

fn paths_of(changes: &[Change]) -> Vec<String> {
    changes
        .iter()
        .map(|c| String::from_utf8_lossy(&c.path).to_string())
        .collect()
}

/// A turn at the engine level: snapshot, let `change` loose on the tree,
/// snapshot again, return what changed.
fn turn(snaps: &Snapshots, change: impl FnOnce()) -> Vec<Change> {
    let start = snaps.snapshot().expect("start snapshot");
    change();
    let end = snaps.snapshot().expect("end snapshot");
    snaps.changes(&start, &end).expect("changes")
}

/// Does the store hold this object?
fn in_store(snaps: &Snapshots, id: &str) -> bool {
    snaps
        .shadow(&["cat-file", "-e", id])
        .run(None)
        .map(|o| o.ok)
        .unwrap_or(false)
}

// ---- a scripted model, for tests through the real agent loop -------------

enum Reply {
    Call(&'static str, serde_json::Value),
    Say(&'static str),
}

/// A bash tool call, spelled for the host shell (`sh -c` / `cmd /C`).
fn bash(unix: &str, windows: &str) -> Reply {
    let command = if cfg!(windows) { windows } else { unix };
    Reply::Call("bash", serde_json::json!({ "command": command }))
}

fn write_file(path: &Path, content: &str) -> Reply {
    Reply::Call(
        "write",
        serde_json::json!({ "path": path.display().to_string(), "content": content }),
    )
}

struct Scripted(Mutex<VecDeque<Reply>>);

#[async_trait::async_trait]
impl Provider for Scripted {
    fn base_url(&self) -> &str {
        "scripted"
    }
    async fn tags(&self) -> anyhow::Result<Vec<ModelEntry>> {
        Ok(vec![])
    }
    async fn show(&self, _m: &str) -> anyhow::Result<ModelCapabilities> {
        Ok(ModelCapabilities::default())
    }
    async fn chat_stream(
        &self,
        _req: &ChatRequest,
        _on_delta: &mut (dyn FnMut(StreamDelta) + Send),
    ) -> anyhow::Result<ChatOutcome> {
        let reply = lock(&self.0).pop_front().unwrap_or(Reply::Say("done"));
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
        match reply {
            Reply::Say(text) => message.content = text.to_string(),
            Reply::Call(name, args) => {
                message.tool_calls = vec![ToolCall {
                    id: None,
                    function: ToolCallFunction {
                        index: None,
                        name: name.to_string(),
                        arguments: args.as_object().cloned().unwrap_or_default(),
                    },
                }];
            }
        }
        Ok(ChatOutcome {
            message,
            done_reason: None,
            stats: ChatStats::default(),
            truncation_suspected: false,
        })
    }
}

/// An agent working in `cwd`, following `script` (each turn consumes
/// replies up to and including its first `Say`).
fn agent_at(cwd: &Path, snapshots: Option<Snapshots>, script: Vec<Reply>) -> Agent {
    let ctx = ToolCtx::new(cwd);
    if let Some(snapshots) = snapshots {
        ctx.enable_snapshots(snapshots);
    }
    // The scripted model answers at once, so a turn's first tool call
    // arrives before a first (cold) snapshot can be done; on a loaded CI
    // machine that takes a while. Tests wait it out.
    ctx.set_snapshot_wait(Duration::from_secs(120));
    Agent::new(
        Arc::new(Scripted(Mutex::new(script.into()))),
        AgentConfig::default(),
        ToolRegistry::standard(),
        ctx,
        "system".into(),
    )
}

fn agent_in(sb: &Sandbox, snapshots: Option<Snapshots>, script: Vec<Reply>) -> Agent {
    agent_at(&sb.root, snapshots, script)
}

/// Run one turn; returns the warnings it raised. A failed tool call is a
/// broken test script, and panics.
async fn run(agent: &mut Agent, prompt: &str) -> Vec<String> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    agent
        .run_turn(prompt, &tx, &CancellationToken::new())
        .await
        .expect("turn should complete");
    let mut notes = vec![];
    while let Ok(ev) = rx.try_recv() {
        match ev {
            AgentEvent::Warning(w) => notes.push(w),
            AgentEvent::ToolResult {
                name,
                ok: false,
                preview,
            } => panic!("tool {name} failed in a test script: {preview}"),
            _ => {}
        }
    }
    notes
}

fn outcome_for(restore: &Restore, path: &Path) -> Option<Outcome> {
    restore
        .files
        .iter()
        .find(|(_, p)| p == path)
        .map(|(o, _)| *o)
}

// ---- through the agent ---------------------------------------------------

/// The headline case: one bash command modifies a file, deletes another and
/// creates a third. /rewind puts all three back exactly — including a CRLF
/// file and one without a trailing newline — and leaves ignored and
/// untouched files alone.
#[tokio::test]
async fn a_bash_turn_is_rewound_byte_for_byte() {
    let Some(sb) = Sandbox::new("bash-turn") else {
        return;
    };
    sb.write(".gitignore", "target/\n");
    sb.write("a.txt", "alpha\n");
    sb.write("b.txt", "bravo\n");
    sb.write("crlf.txt", b"one\r\ntwo\r\n");
    sb.write("nonl.txt", b"no newline at the end");
    sb.write("keep.txt", "never committed, never ignored\n");
    sb.write("target/x", "built before the turn\n");
    let before = sb.tree();

    let mut agent = agent_in(
        &sb,
        Some(sb.open()),
        vec![
            bash(
                "echo changed > a.txt; rm b.txt; echo created > c.txt; echo x > crlf.txt; \
                 echo y > nonl.txt; echo more >> target/x; echo new > target/y",
                "echo changed> a.txt& del b.txt& echo created> c.txt& echo x> crlf.txt& \
                 echo y> nonl.txt& echo more>> target\\x& echo new> target\\y",
            ),
            Reply::Say("done"),
        ],
    );
    let notes = run(&mut agent, "go").await;
    assert!(notes.is_empty(), "unexpected warnings: {notes:?}");
    // The turn really did all of it.
    assert_ne!(sb.read("a.txt"), before["a.txt"]);
    assert!(!sb.exists("b.txt"));
    assert!(sb.exists("c.txt"));
    assert_ne!(sb.read("crlf.txt"), before["crlf.txt"]);
    let ignored_after_turn = sb.read("target/x");
    assert_ne!(ignored_after_turn, before["target/x"]);

    let restore = agent.rewind(1).expect("rewind");
    assert_eq!(restore.mechanism, Mechanism::Snapshot);
    assert_eq!(sb.read("a.txt"), b"alpha\n");
    assert_eq!(sb.read("b.txt"), b"bravo\n");
    assert!(!sb.exists("c.txt"), "a file the turn created must go");
    assert_eq!(sb.read("crlf.txt"), b"one\r\ntwo\r\n");
    assert_eq!(sb.read("nonl.txt"), b"no newline at the end");
    assert_eq!(sb.read("keep.txt"), before["keep.txt"]);
    // Ignored files: not snapshotted, so not restored and not deleted —
    // neither the one that was there nor the one the turn created.
    assert_eq!(sb.read("target/x"), ignored_after_turn);
    assert!(sb.exists("target/y"));

    assert_eq!(
        outcome_for(&restore, &sb.path("a.txt")),
        Some(Outcome::Restored)
    );
    assert_eq!(
        outcome_for(&restore, &sb.path("b.txt")),
        Some(Outcome::Recreated)
    );
    assert_eq!(
        outcome_for(&restore, &sb.path("c.txt")),
        Some(Outcome::Removed)
    );
    assert_eq!(restore.files.len(), 5, "{:?}", restore.files);
    assert!(restore.pre_restore.is_some());
    let report = restore.rewind_report(1);
    assert!(
        report.contains("restored from snapshots, 5 file(s)"),
        "{report}"
    );
    assert!(report.contains("bash-made changes included"), "{report}");
    // The way back, as the report describes it: the state before the
    // rewind is a snapshot that plain git can read.
    let (id, store) = restore.pre_restore.clone().unwrap();
    assert!(report.contains(&id), "{report}");
    let shown = sb.git_in(
        &sb.dir,
        &[
            "--git-dir",
            &store.display().to_string(),
            "show",
            &format!("{id}:c.txt"),
        ],
    );
    assert!(shown.starts_with("created"), "{shown}");
    // The conversation went back with the files.
    assert_eq!(agent.messages.len(), 1);
    assert_eq!(agent.rewindable_turns(), 0);
}

/// A rewind only touches what a rewound turn changed: the user's own edits
/// made between turns, and files they created, are still there afterwards.
#[tokio::test]
async fn what_the_turn_did_not_touch_survives_a_rewind() {
    let Some(sb) = Sandbox::new("survive") else {
        return;
    };
    sb.write("a.txt", "alpha\n");
    sb.write("b.txt", "bravo\n");
    sb.write("untracked.txt", "the user's scratch notes\n");
    sb.user_git(&["add", "a.txt", "b.txt"]);
    sb.user_git(&["commit", "-q", "-m", "init"]);

    let mut agent = agent_in(
        &sb,
        Some(sb.open()),
        vec![
            bash("echo changed > a.txt", "echo changed> a.txt"),
            Reply::Say("done"),
        ],
    );
    run(&mut agent, "go").await;
    // After the turn, the user works on by hand.
    sb.write("b.txt", "bravo, edited by hand after the turn\n");
    sb.write("mine.txt", "created by hand after the turn\n");

    let restore = agent.rewind(1).expect("rewind");
    assert_eq!(restore.mechanism, Mechanism::Snapshot);
    assert_eq!(sb.read("a.txt"), b"alpha\n");
    assert_eq!(sb.read("b.txt"), b"bravo, edited by hand after the turn\n");
    assert_eq!(sb.read("mine.txt"), b"created by hand after the turn\n");
    assert_eq!(sb.read("untracked.txt"), b"the user's scratch notes\n");
    assert_eq!(restore.files.len(), 1, "{:?}", restore.files);
}

/// Three turns, each changing the tree through the shell. Returns the agent
/// and the tree as it stood before each turn.
async fn three_turns(sb: &Sandbox) -> (Agent, Vec<BTreeMap<String, Vec<u8>>>) {
    sb.write("a.txt", "zero\n");
    let mut agent = agent_in(
        sb,
        Some(sb.open()),
        vec![
            bash(
                "echo one > a.txt; echo b > b.txt",
                "echo one> a.txt& echo b> b.txt",
            ),
            Reply::Say("done"),
            bash(
                "echo two > a.txt; rm b.txt; mkdir sub; echo c > sub/c.txt",
                "echo two> a.txt& del b.txt& mkdir sub& echo c> sub\\c.txt",
            ),
            Reply::Say("done"),
            bash(
                "echo three > a.txt; echo d > d.txt; echo cc > sub/c.txt",
                "echo three> a.txt& echo d> d.txt& echo cc> sub\\c.txt",
            ),
            Reply::Say("done"),
        ],
    );
    let mut states = vec![];
    for _ in 0..3 {
        states.push(sb.tree());
        run(&mut agent, "go").await;
    }
    assert!(sb.read("sub/c.txt").starts_with(b"cc"));
    assert!(sb.exists("d.txt"));
    (agent, states)
}

#[tokio::test]
async fn rewinding_two_turns_lands_on_the_tree_before_them() {
    let Some(sb) = Sandbox::new("rewind2") else {
        return;
    };
    let (mut agent, states) = three_turns(&sb).await;
    let restore = agent.rewind(2).expect("rewind");
    assert_eq!(restore.mechanism, Mechanism::Snapshot);
    assert_eq!(sb.tree(), states[1], "must equal the tree before turn 2");
    assert!(!sb.exists("sub"), "a directory the turns created goes too");
    assert_eq!(agent.rewindable_turns(), 1);
    // …and one more lands on the very start.
    agent.rewind(1).expect("rewind");
    assert_eq!(sb.tree(), states[0]);
}

#[tokio::test]
async fn rewinding_three_turns_lands_on_the_starting_tree() {
    let Some(sb) = Sandbox::new("rewind3") else {
        return;
    };
    let (mut agent, states) = three_turns(&sb).await;
    let restore = agent.rewind(3).expect("rewind");
    assert_eq!(restore.mechanism, Mechanism::Snapshot);
    assert_eq!(sb.tree(), states[0]);
    assert_eq!(agent.messages.len(), 1);
}

/// A turn that only talked has nothing to restore, but it must not push a
/// rewind across it back onto the journal.
#[tokio::test]
async fn a_chat_only_turn_does_not_break_the_chain() {
    let Some(sb) = Sandbox::new("chat-only") else {
        return;
    };
    sb.write("a.txt", "zero\n");
    let start = sb.tree();
    let mut agent = agent_in(
        &sb,
        Some(sb.open()),
        vec![
            bash("echo one > a.txt", "echo one> a.txt"),
            Reply::Say("done"),
            Reply::Say("just talking"),
            bash("echo n > new.txt", "echo n> new.txt"),
            Reply::Say("done"),
        ],
    );
    run(&mut agent, "go").await;
    run(&mut agent, "explain (no tools)").await;
    run(&mut agent, "go").await;
    let restore = agent.rewind(3).expect("rewind");
    assert_eq!(restore.mechanism, Mechanism::Snapshot);
    assert_eq!(sb.tree(), start);
}

/// /undo steps back through the turns that changed something, most recent
/// first, and says so when nothing is left.
#[tokio::test]
async fn undo_walks_back_one_changed_turn_at_a_time() {
    let Some(sb) = Sandbox::new("undo") else {
        return;
    };
    sb.write("a.txt", "zero\n");
    let mut agent = agent_in(
        &sb,
        Some(sb.open()),
        vec![
            bash("echo one > a.txt", "echo one> a.txt"),
            Reply::Say("done"),
            bash(
                "echo two > a.txt; echo b > b.txt",
                "echo two> a.txt& echo b> b.txt",
            ),
            Reply::Say("done"),
            Reply::Say("just talking"),
        ],
    );
    run(&mut agent, "go").await;
    let after_first = sb.tree();
    run(&mut agent, "go").await;
    run(&mut agent, "explain (no tools)").await;

    let undo = agent.ctx().restore_last_turn().expect("undo");
    assert_eq!(undo.mechanism, Mechanism::Snapshot);
    assert_eq!(sb.tree(), after_first, "the second turn's changes are gone");
    let report = undo.undo_report();
    assert!(report.contains("from the turn's snapshot"), "{report}");
    assert!(report.contains("created in the turn — removed"), "{report}");

    agent.ctx().restore_last_turn().expect("undo");
    assert_eq!(sb.read("a.txt"), b"zero\n");
    assert!(agent.ctx().restore_last_turn().expect("undo").is_empty());
    // /undo leaves the conversation alone.
    assert_eq!(agent.rewindable_turns(), 3);
}

/// What only the journal knows — a write to an ignored file, a write
/// outside the project — is restored along with the snapshot's part.
#[tokio::test]
async fn journal_only_paths_ride_along_with_a_snapshot_restore() {
    let Some(sb) = Sandbox::new("ride-along") else {
        return;
    };
    sb.write(".gitignore", "target/\n");
    sb.write("a.txt", "alpha\n");
    sb.write("target/gen.txt", "generated before\n");
    let outside = sb.dir.join("outside.txt");
    std::fs::write(&outside, "outside before\n").unwrap();
    let outside_new = sb.dir.join("outside-new.txt");

    let mut agent = agent_in(
        &sb,
        Some(sb.open()),
        vec![
            write_file(&sb.path("target/gen.txt"), "generated by the turn\n"),
            write_file(&outside, "outside, by the turn\n"),
            write_file(&outside_new, "created outside by the turn\n"),
            bash("echo changed > a.txt", "echo changed> a.txt"),
            Reply::Say("done"),
        ],
    );
    run(&mut agent, "go").await;
    assert_eq!(sb.read("target/gen.txt"), b"generated by the turn\n");
    assert!(outside_new.exists());

    let undo = agent.ctx().restore_last_turn().expect("undo");
    assert_eq!(undo.mechanism, Mechanism::Snapshot);
    assert_eq!(sb.read("a.txt"), b"alpha\n");
    assert_eq!(sb.read("target/gen.txt"), b"generated before\n");
    assert_eq!(std::fs::read(&outside).unwrap(), b"outside before\n");
    assert!(!outside_new.exists());
    assert_eq!(outcome_for(&undo, &outside_new), Some(Outcome::Removed));
    assert_eq!(undo.files.len(), 4, "{:?}", undo.files);
}

/// A file changed through the shell in one turn and through the edit tools
/// in a later one goes back to how it was before the first — the journal's
/// newer, intermediate copy must not win.
#[tokio::test]
async fn the_snapshot_outranks_the_journal_for_a_file_both_know() {
    let Some(sb) = Sandbox::new("outrank") else {
        return;
    };
    sb.write("f.txt", "original\n");
    let mut agent = agent_in(
        &sb,
        Some(sb.open()),
        vec![
            bash("echo shell > f.txt", "echo shell> f.txt"),
            Reply::Say("done"),
            write_file(&sb.path("f.txt"), "edit tool\n"),
            Reply::Say("done"),
        ],
    );
    run(&mut agent, "go").await;
    run(&mut agent, "go").await;
    let restore = agent.rewind(2).expect("rewind");
    assert_eq!(restore.mechanism, Mechanism::Snapshot);
    assert_eq!(sb.read("f.txt"), b"original\n");
    assert_eq!(restore.files.len(), 1, "{:?}", restore.files);
}

/// The same, with the project reached through another path than the one
/// git reports (a symlinked or junctioned checkout): the write tool's paths
/// still count as inside the snapshot root.
#[tokio::test]
async fn a_project_reached_through_a_link_is_the_same_project() {
    let Some(sb) = Sandbox::new("alias") else {
        return;
    };
    sb.write("f.txt", "original\n");
    let link = sb.dir.join("link");
    if !link_dir(&sb.root, &link) {
        eprintln!("skipped: cannot create a directory link here");
        return;
    }
    let snaps = Snapshots::open(&link, sb.opts()).expect("open through the link");
    assert_eq!(snaps.rel(&link.join("f.txt")), Some(b"f.txt".to_vec()));
    assert_eq!(snaps.rel(&sb.path("f.txt")), Some(b"f.txt".to_vec()));
    assert_eq!(snaps.rel(&sb.dir.join("elsewhere.txt")), None);

    let mut agent = agent_at(
        &link,
        Some(snaps),
        vec![
            bash("echo shell > f.txt", "echo shell> f.txt"),
            Reply::Say("done"),
            write_file(&link.join("f.txt"), "edit tool\n"),
            Reply::Say("done"),
        ],
    );
    run(&mut agent, "go").await;
    run(&mut agent, "go").await;
    let restore = agent.rewind(2).expect("rewind");
    unlink_dir(&link);
    assert_eq!(restore.mechanism, Mechanism::Snapshot);
    assert_eq!(sb.read("f.txt"), b"original\n");
    assert_eq!(restore.files.len(), 1, "{:?}", restore.files);
}

/// A turn whose snapshot could not be taken (the store was busy) does not
/// cost the other turns theirs: the rewind uses the snapshots it has, the
/// journal for the turn without one, and says which is which.
#[tokio::test]
async fn a_turn_without_a_snapshot_is_bridged_by_the_journal() {
    let Some(sb) = Sandbox::new("bridge") else {
        return;
    };
    sb.write("a.txt", "a0\n");
    sb.write("b.txt", "b0\n");
    sb.write("c.txt", "c0\n");
    sb.write("e.txt", "e0\n");
    let mut opts = sb.opts();
    opts.limits.lock_wait = Duration::from_millis(150);
    let snaps = Snapshots::open(&sb.root, opts).unwrap();
    let mut agent = agent_in(
        &sb,
        Some(snaps.clone()),
        vec![
            bash("echo a1 > a.txt", "echo a1> a.txt"),
            Reply::Say("done"),
            // The turn without a snapshot: one edit the journal sees, one
            // shell change nothing sees, and an edit to a file that a
            // later, snapshotted turn changes again.
            write_file(&sb.path("b.txt"), "b2\n"),
            write_file(&sb.path("e.txt"), "e2\n"),
            bash("echo c2 > c.txt", "echo c2> c.txt"),
            Reply::Say("done"),
            bash(
                "echo a3 > a.txt; echo d3 > d.txt; echo e3 > e.txt",
                "echo a3> a.txt& echo d3> d.txt& echo e3> e.txt",
            ),
            Reply::Say("done"),
        ],
    );
    run(&mut agent, "go").await;
    // Another session holds the store for the whole of turn 2.
    let lock_file = snaps.git_dir().join("rift.lock");
    std::fs::write(&lock_file, (now_ms() + 600_000).to_string()).unwrap();
    run(&mut agent, "go").await;
    let after_two = sb.read("c.txt");
    std::fs::remove_file(&lock_file).unwrap();
    run(&mut agent, "go").await;

    let restore = agent.rewind(3).expect("rewind");
    assert_eq!(restore.mechanism, Mechanism::Snapshot);
    assert_eq!(restore.turns_without_snapshot, 1);
    assert_eq!(sb.read("a.txt"), b"a0\n", "from the snapshots");
    assert_eq!(sb.read("b.txt"), b"b0\n", "from the journal");
    assert_eq!(sb.read("e.txt"), b"e0\n", "the journal's copy is the older");
    assert!(!sb.exists("d.txt"), "from the snapshots");
    assert_eq!(sb.read("c.txt"), after_two, "nothing recorded this one");
    let report = restore.rewind_report(3);
    assert!(
        report.contains("1 of the rewound turns had no snapshot"),
        "{report}"
    );

    // With no snapshot for any rewound turn it is the journal alone, and
    // the report says why.
    let mut agent = agent_in(
        &sb,
        Some(snaps.clone()),
        vec![write_file(&sb.path("b.txt"), "b4\n"), Reply::Say("done")],
    );
    std::fs::write(&lock_file, (now_ms() + 600_000).to_string()).unwrap();
    run(&mut agent, "go").await;
    std::fs::remove_file(&lock_file).unwrap();
    let restore = agent.rewind(1).expect("rewind");
    assert_eq!(restore.mechanism, Mechanism::Journal);
    assert_eq!(sb.read("b.txt"), b"b0\n");
    assert!(restore
        .rewind_report(1)
        .contains("snapshots did not cover this rewind: none of the rewound turns has a snapshot"));
}

/// After a snapshot came late, turns wait only briefly for theirs — until
/// one is on time again.
#[test]
fn late_snapshots_shorten_the_wait() {
    let Some(sb) = Sandbox::new("late") else {
        return;
    };
    sb.write("a.txt", "a\n");
    let snaps = sb.open();
    let ctx = ToolCtx::new(&sb.root);
    ctx.enable_snapshots(snaps.clone());
    assert_eq!(ctx.snapshot_wait(), Duration::from_secs(3));
    ctx.note_snapshot_not_ready();
    assert_eq!(ctx.snapshot_wait(), Duration::from_millis(250));
    ctx.record_turn_start(1, snaps.snapshot().unwrap());
    assert_eq!(ctx.snapshot_wait(), Duration::from_secs(3));
}

/// A start snapshot that is not ready does not hold the turn up: the tools
/// run, the user is told once, and that turn is the journal's.
#[tokio::test]
async fn a_slow_snapshot_does_not_hold_the_turn_up() {
    let Some(sb) = Sandbox::new("slow") else {
        return;
    };
    sb.write("a.txt", "a0\n");
    sb.write("b.txt", "b0\n");
    let mut opts = sb.opts();
    opts.limits.lock_wait = Duration::from_secs(30);
    let snaps = Snapshots::open(&sb.root, opts).unwrap();
    snaps.snapshot().unwrap();
    let mut agent = agent_in(
        &sb,
        Some(snaps.clone()),
        vec![
            write_file(&sb.path("b.txt"), "b1\n"),
            bash("echo a1 > a.txt", "echo a1> a.txt"),
            Reply::Say("done"),
            write_file(&sb.path("b.txt"), "b2\n"),
            Reply::Say("done"),
        ],
    );
    agent.ctx().set_snapshot_wait(Duration::from_millis(100));
    // Somebody else holds the store: the snapshot would wait 30 s for it.
    let lock_file = snaps.git_dir().join("rift.lock");
    std::fs::write(&lock_file, (now_ms() + 600_000).to_string()).unwrap();
    let began = Instant::now();
    let notes = run(&mut agent, "go").await;
    let took = began.elapsed();
    let second = run(&mut agent, "go").await;
    std::fs::remove_file(&lock_file).unwrap();
    let ctx = agent.ctx().clone();
    // Let the two late snapshots finish before the sandbox goes away.
    let deadline = Instant::now() + Duration::from_secs(60);
    while Arc::strong_count(&snaps.0) > 2 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(ctx);

    assert!(took < Duration::from_secs(20), "the turn waited {took:?}");
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].contains("not ready"), "{notes:?}");
    assert!(second.is_empty(), "said once: {second:?}");
    assert_ne!(sb.read("a.txt"), b"a0\n");
    let restore = agent.rewind(2).expect("rewind");
    assert_eq!(restore.mechanism, Mechanism::Journal);
    assert_eq!(sb.read("b.txt"), b"b0\n");
    assert_ne!(sb.read("a.txt"), b"a0\n", "the journal never saw this one");
}

// ---- fallback to the journal ---------------------------------------------

/// No git: no snapshot store, and /undo and /rewind do what they always
/// did, with the wording they always had.
#[tokio::test]
async fn without_git_the_journal_behaves_as_before() {
    let Some(sb) = Sandbox::new("no-git") else {
        return;
    };
    let mut opts = sb.opts();
    opts.git = "rift-test-no-such-git".into();
    assert_eq!(
        Snapshots::open(&sb.root, opts).err(),
        Some(Unavailable::GitMissing)
    );

    sb.write("a.txt", "alpha\n");
    sb.write("b.txt", "bravo\n");
    let mut agent = agent_in(
        &sb,
        None,
        vec![
            write_file(&sb.path("a.txt"), "by the write tool\n"),
            bash("echo shell > b.txt", "echo shell> b.txt"),
            Reply::Say("done"),
            write_file(&sb.path("a.txt"), "second turn\n"),
            Reply::Say("done"),
        ],
    );
    run(&mut agent, "go").await;
    let shell_made = sb.read("b.txt");
    run(&mut agent, "go").await;

    let undo = agent.ctx().restore_last_turn().expect("undo");
    assert_eq!(undo.mechanism, Mechanism::Journal);
    assert_eq!(sb.read("a.txt"), b"by the write tool\n");
    // Today's text, to the letter (the frontends trim the trailing newline).
    assert_eq!(
        undo.undo_report(),
        format!(
            "restored to pre-turn state:\n  {}\n(note: changes made via bash are not tracked)",
            sb.path("a.txt").display()
        )
    );

    let restore = agent.rewind(2).expect("rewind");
    assert_eq!(restore.mechanism, Mechanism::Journal);
    assert_eq!(sb.read("a.txt"), b"alpha\n");
    assert_eq!(sb.read("b.txt"), shell_made, "bash-made changes stay");
    assert_eq!(
        restore.rewind_report(2),
        format!(
            "⏪ rewound 2 turn(s) — restored 1 file(s):\n  {}\n(bash-made changes are outside \
             the journal — check /diff if the turn ran scripts)",
            sb.path("a.txt").display()
        )
    );
    let nothing = agent.ctx().restore_to_turn(0).expect("rewind");
    assert_eq!(
        nothing.rewind_report(1),
        "⏪ rewound 1 turn(s) — no write/edit changes to restore\n(bash-made changes are outside \
         the journal — check /diff if the turn ran scripts)"
    );
    assert!(agent.ctx().restore_last_turn().expect("undo").is_empty());
}

/// Outside a git repository snapshots stay off unless asked for; asked for,
/// they work from the working directory — but never from a filesystem root.
#[test]
fn outside_a_repository_snapshots_are_opt_in() {
    let Some(sb) = Sandbox::plain("not-a-repo") else {
        return;
    };
    assert_eq!(
        Snapshots::open(&sb.root, sb.opts()).err(),
        Some(Unavailable::NotARepository)
    );
    let mut forced = sb.opts();
    forced.force = true;
    let snaps = Snapshots::open(&sb.root, forced.clone()).expect("forced on");
    assert_eq!(snaps.root(), sb.root);
    sb.write(".gitignore", "cache/\n");
    sb.write("a.txt", "alpha\n");
    sb.write("cache/blob", "cached\n");
    let changes = turn(&snaps, || {
        sb.write("a.txt", "changed\n");
        sb.write("cache/blob", "recached\n");
    });
    assert_eq!(paths_of(&changes), vec!["a.txt"]);
    snaps.restore(&plan_from(&changes), &[]).expect("restore");
    assert_eq!(sb.read("a.txt"), b"alpha\n");
    assert_eq!(sb.read("cache/blob"), b"recached\n");
    assert!(!sb.exists(".git"), "no repository appears in the project");

    let fs_root = sb.dir.ancestors().last().unwrap().to_path_buf();
    match Snapshots::open(&fs_root, forced) {
        Err(Unavailable::Failed(why)) => assert!(why.contains("filesystem root"), "{why}"),
        Err(other) => panic!("unexpected refusal: {other}"),
        // Only if the filesystem root itself is a repository's top level.
        Ok(s) => assert_ne!(s.root(), fs_root),
    }
}

/// The file-count ceiling turns snapshots off — once, with one note, and
/// without storing anything — and the session carries on with the journal.
#[tokio::test]
async fn the_size_ceiling_turns_snapshots_off_cleanly() {
    let Some(sb) = Sandbox::new("ceiling") else {
        return;
    };
    for i in 0..6 {
        sb.write(&format!("f{i}.txt"), "x\n");
    }
    let mut opts = sb.opts();
    opts.limits.max_files = 4;
    let snaps = Snapshots::open(&sb.root, opts).unwrap();
    match snaps.snapshot() {
        Err(SnapError::Disabled(why)) => assert!(why.contains("more than 4 files"), "{why}"),
        other => panic!("expected the ceiling to trip, got {other:?}"),
    }
    assert!(snaps.disabled().is_some());
    assert!(
        !snaps.git_dir().join("index").exists(),
        "nothing was stored"
    );
    let note = snaps.take_note().expect("one note");
    assert!(note.contains("off for the rest of this session"), "{note}");
    assert!(note.contains("write/edit changes only"), "{note}");
    assert!(snaps.take_note().is_none(), "the note is given once");
    assert!(matches!(snaps.snapshot(), Err(SnapError::Disabled(_))));

    // Bytes trip it too.
    let mut opts = sb.opts();
    opts.base = sb.dir.join("data2");
    opts.limits.max_bytes = 5;
    let by_size = Snapshots::open(&sb.root, opts).unwrap();
    match by_size.snapshot() {
        Err(SnapError::Disabled(why)) => assert!(why.contains("MB outside"), "{why}"),
        other => panic!("expected the size ceiling to trip, got {other:?}"),
    }

    // A session whose snapshots went off mid-way: the user is told once, in
    // the turn, and from there it is a journal session, wording included.
    let mut opts = sb.opts();
    opts.base = sb.dir.join("data3");
    opts.limits.max_files = 4;
    let mut agent = agent_in(
        &sb,
        Some(Snapshots::open(&sb.root, opts).unwrap()),
        vec![
            write_file(&sb.path("f0.txt"), "tool\n"),
            bash("echo shell > f1.txt", "echo shell> f1.txt"),
            Reply::Say("done"),
            write_file(&sb.path("f0.txt"), "tool again\n"),
            Reply::Say("done"),
        ],
    );
    let notes = run(&mut agent, "go").await;
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].contains("snapshots are off"), "{notes:?}");
    assert!(
        run(&mut agent, "go").await.is_empty(),
        "the note is not repeated"
    );
    let restore = agent.rewind(2).expect("rewind");
    assert_eq!(restore.mechanism, Mechanism::Journal);
    assert_eq!(sb.read("f0.txt"), b"x\n");
    assert_ne!(sb.read("f1.txt"), b"x\n", "bash-made changes stay");
    assert!(restore.fallback.is_none());
    assert!(!restore.rewind_report(2).contains("snapshot"));
}

/// The time budget does the same — and the killed git leaves nothing behind
/// that blocks the next session.
#[test]
fn the_time_budget_turns_snapshots_off_cleanly() {
    let Some(sb) = Sandbox::new("budget") else {
        return;
    };
    for i in 0..40 {
        sb.write(&format!("src/f{i}.txt"), format!("file {i}\n"));
    }
    let mut opts = sb.opts();
    opts.limits.cold_budget = Duration::ZERO;
    let hurried = Snapshots::open(&sb.root, opts).unwrap();
    match hurried.snapshot() {
        Err(SnapError::Disabled(why)) => assert!(why.contains("took longer"), "{why}"),
        other => panic!("expected the budget to trip, got {other:?}"),
    }
    assert!(hurried.take_note().is_some());
    drop(hurried);

    let snaps = sb.open();
    let changes = turn(&snaps, || sb.write("src/f0.txt", "changed\n"));
    assert_eq!(paths_of(&changes), vec!["src/f0.txt"]);
    snaps.restore(&plan_from(&changes), &[]).expect("restore");
    assert_eq!(sb.read("src/f0.txt"), b"file 0\n");
}

/// When the store has gone missing, a restore refuses before touching
/// anything and the journal takes over.
#[tokio::test]
async fn a_missing_store_refuses_cleanly_and_the_journal_takes_over() {
    let Some(sb) = Sandbox::new("missing-store") else {
        return;
    };
    sb.write("a.txt", "alpha\n");
    sb.write("b.txt", "bravo\n");
    let snaps = sb.open();
    let mut agent = agent_in(
        &sb,
        Some(snaps.clone()),
        vec![
            write_file(&sb.path("a.txt"), "tool\n"),
            bash("echo shell > b.txt", "echo shell> b.txt"),
            Reply::Say("done"),
        ],
    );
    run(&mut agent, "go").await;
    let shell_made = sb.read("b.txt");
    make_writable(snaps.git_dir());
    std::fs::remove_dir_all(snaps.git_dir()).unwrap();

    let undo = agent.ctx().restore_last_turn().expect("undo");
    assert_eq!(undo.mechanism, Mechanism::Journal);
    assert_eq!(sb.read("a.txt"), b"alpha\n");
    assert_eq!(sb.read("b.txt"), shell_made);
    let why = undo.fallback.clone().expect("the reason is reported");
    assert!(why.contains("missing"), "{why}");
    assert!(undo
        .undo_report()
        .contains("snapshots did not cover this undo"));
}

/// Same when only the needed file content is gone (pruned, damaged): the
/// check comes before the working tree is touched.
#[test]
fn missing_snapshot_content_is_caught_before_anything_changes() {
    let Some(sb) = Sandbox::new("missing-blob") else {
        return;
    };
    sb.write("a.txt", "one\n");
    sb.write("other.txt", "other\n");
    let snaps = sb.open();
    snaps.snapshot().unwrap();
    sb.write("a.txt", "two\n");
    let changes = turn(&snaps, || {
        sb.write("a.txt", "three\n");
        sb.write("other.txt", "other, changed\n");
    });
    // The loose object holding "two\n".
    let before = changes
        .iter()
        .find(|c| c.path == b"a.txt")
        .and_then(|c| c.before.clone())
        .unwrap();
    let object = snaps
        .git_dir()
        .join("objects")
        .join(&before.oid[..2])
        .join(&before.oid[2..]);
    assert!(object.is_file(), "expected a loose object at {object:?}");
    make_writable(object.parent().unwrap());
    std::fs::remove_file(&object).unwrap();

    match snaps.restore(&plan_from(&changes), &[]) {
        Err(RestoreError::Unavailable(why)) => assert!(why.contains("no longer"), "{why}"),
        Err(RestoreError::Failed(why)) => panic!("must refuse up front, not fail midway: {why}"),
        Ok(_) => panic!("must not restore from a damaged store"),
    }
    assert_eq!(sb.read("a.txt"), b"three\n");
    assert_eq!(sb.read("other.txt"), b"other, changed\n");
}

// ---- the user's repository and configuration -----------------------------

/// Snapshot and restore leave the project's own repository exactly as it
/// was: same index bytes, same HEAD, same refs, same status, same files
/// under .git.
#[tokio::test]
async fn the_projects_own_repository_is_never_touched() {
    let Some(sb) = Sandbox::new("own-repo") else {
        return;
    };
    sb.write("a.txt", "alpha\n");
    sb.write("b.txt", "bravo\n");
    sb.write("staged.txt", "staged, not committed\n");
    sb.write("loose.txt", "untracked\n");
    sb.write(".gitignore", "*.log\n");
    sb.write("kept.log", "tracked although ignored\n");
    sb.user_git(&["add", "a.txt", "b.txt", ".gitignore"]);
    sb.user_git(&["add", "-f", "kept.log"]);
    sb.user_git(&["commit", "-q", "-m", "init"]);
    sb.user_git(&["add", "staged.txt"]);
    sb.write("b.txt", "bravo, modified but not staged\n");

    let status = sb.user_git(&["status", "--porcelain=v1", "--branch"]);
    let head = sb.user_git(&["rev-parse", "HEAD"]);
    let refs = sb.user_git(&["for-each-ref"]);
    let stash = sb.user_git(&["stash", "list"]);
    // `git status` may itself refresh the index: take the byte-level
    // picture after it, and compare before running it again.
    let dot_git = files_under(&sb.path(".git"));

    let snaps = sb.open();
    let mut agent = agent_in(
        &sb,
        Some(snaps.clone()),
        vec![
            bash(
                "echo changed > a.txt; rm b.txt; echo new > c.txt",
                "echo changed> a.txt& del b.txt& echo new> c.txt",
            ),
            Reply::Say("done"),
        ],
    );
    run(&mut agent, "go").await;
    assert_eq!(
        files_under(&sb.path(".git")),
        dot_git,
        "taking snapshots changed the project's .git"
    );
    let restore = agent.rewind(1).expect("rewind");
    assert_eq!(restore.mechanism, Mechanism::Snapshot);
    assert_eq!(sb.read("b.txt"), b"bravo, modified but not staged\n");

    assert_eq!(
        files_under(&sb.path(".git")),
        dot_git,
        "the restore changed the project's .git"
    );
    assert_eq!(sb.user_git(&["rev-parse", "HEAD"]), head);
    assert_eq!(sb.user_git(&["for-each-ref"]), refs);
    assert_eq!(sb.user_git(&["stash", "list"]), stash);
    assert_eq!(
        sb.user_git(&["status", "--porcelain=v1", "--branch"]),
        status
    );
    // The snapshots live in the store, outside the project.
    assert!(!snaps.git_dir().starts_with(&sb.root));
    assert!(snaps.git_dir().starts_with(&sb.base));
    assert!(snaps.git_dir().join("HEAD").is_file());
}

/// A user configuration that would wreck a byte-exact copy — autocrlf, a
/// failing required filter, hooks, an fsmonitor command, a global
/// attributes file — plus an in-tree .gitattributes asking for conversion:
/// none of it reaches the store. Checked twice: with the user's config
/// hidden from git (the normal way), and with it fully visible, where only
/// the pinned `-c` settings and the store's own attributes stand in the way.
#[test]
fn hostile_git_configuration_cannot_alter_a_snapshot() {
    for visible in [false, true] {
        let Some(sb) = Sandbox::new(if visible { "hostile-seen" } else { "hostile" }) else {
            return;
        };
        let slashed = |p: &Path| p.display().to_string().replace('\\', "/");
        let marker = sb.dir.join("hook-ran");
        let hooks = sb.dir.join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let script = format!("#!/bin/sh\necho ran >> '{}'\nexit 1\n", slashed(&marker));
        for hook in [
            "post-index-change",
            "pre-commit",
            "post-checkout",
            "fsmonitor",
        ] {
            let path = hooks.join(hook);
            std::fs::write(&path, &script).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        let attributes = sb.dir.join("global-attributes");
        std::fs::write(&attributes, "* text eol=crlf\n").unwrap();
        std::fs::write(
            sb.dir.join("user-gitconfig"),
            format!(
                "[core]\n\tautocrlf = true\n\tsafecrlf = true\n\thooksPath = {}\n\
                 \tfsmonitor = {}\n\tattributesFile = {}\n\tignoreStat = true\n\
                 [filter \"evil\"]\n\tclean = exit 1\n\tsmudge = exit 1\n\trequired = true\n\
                 [commit]\n\tgpgsign = true\n",
                slashed(&hooks),
                slashed(&hooks.join("fsmonitor")),
                slashed(&attributes),
            ),
        )
        .unwrap();
        sb.write(
            ".gitattributes",
            "* text=auto eol=lf\n*.dat filter=evil\nident.txt ident\n\
             wide.txt working-tree-encoding=UTF-16\n",
        );
        let originals: Vec<(&str, Vec<u8>)> = vec![
            ("crlf.txt", b"one\r\ntwo\r\n".to_vec()),
            ("lf.txt", b"one\ntwo\n".to_vec()),
            ("mixed.txt", b"one\r\ntwo\nthree\r".to_vec()),
            ("nonl.txt", b"no newline at the end".to_vec()),
            ("bin.dat", vec![0xff, 0xfe, 0x00, b'A', 0x80, b'\r', b'\n']),
            ("ident.txt", b"$Id$\n".to_vec()),
            ("wide.txt", b"plain bytes, not UTF-16\r\n".to_vec()),
        ];
        for (name, bytes) in &originals {
            sb.write(name, bytes);
        }

        let mut opts = sb.opts();
        opts.no_env_isolation = visible;
        let snaps = Snapshots::open(&sb.root, opts).unwrap();
        let changes = turn(&snaps, || {
            for (name, _) in &originals {
                sb.write(name, b"overwritten\r\nby the turn\n");
            }
            std::fs::remove_file(sb.path("lf.txt")).unwrap();
        });
        assert_eq!(changes.len(), originals.len(), "visible={visible}");
        snaps.restore(&plan_from(&changes), &[]).expect("restore");
        for (name, bytes) in &originals {
            assert_eq!(&sb.read(name), bytes, "{name} (config visible: {visible})");
        }
        assert!(
            !marker.exists(),
            "a user hook or fsmonitor command ran (config visible: {visible})"
        );
    }
}

/// The user's ignore preferences are honoured: their global excludes file
/// and the project's .git/info/exclude keep files out of the snapshots,
/// so a restore never touches them. rift's own `.rift/` stays out too.
#[test]
fn the_users_exclude_files_are_respected() {
    let Some(sb) = Sandbox::new("excludes") else {
        return;
    };
    let global = sb.dir.join("global-ignore");
    std::fs::write(&global, "*.scratch\n").unwrap();
    std::fs::write(
        sb.dir.join("user-gitconfig"),
        format!(
            "[core]\n\texcludesFile = {}\n",
            global.display().to_string().replace('\\', "/")
        ),
    )
    .unwrap();
    std::fs::create_dir_all(sb.path(".git/info")).unwrap();
    std::fs::write(sb.path(".git/info/exclude"), "local-notes/\n").unwrap();
    sb.write("a.txt", "alpha\n");
    sb.write("old.scratch", "scratch\n");
    sb.write("local-notes/n.txt", "notes\n");
    sb.write(".rift/memory.md", "rift's own state\n");

    let mut opts = sb.opts();
    opts.user_excludes = true;
    let snaps = Snapshots::open(&sb.root, opts).unwrap();
    let changes = turn(&snaps, || {
        sb.write("a.txt", "changed\n");
        sb.write("old.scratch", "scratch, changed\n");
        sb.write("new.scratch", "new scratch\n");
        sb.write("local-notes/n.txt", "notes, changed\n");
        sb.write(".rift/memory.md", "rift's own state, changed\n");
    });
    assert_eq!(paths_of(&changes), vec!["a.txt"]);
    snaps.restore(&plan_from(&changes), &[]).expect("restore");
    assert_eq!(sb.read("a.txt"), b"alpha\n");
    assert_eq!(sb.read("old.scratch"), b"scratch, changed\n");
    assert!(sb.exists("new.scratch"));
    assert_eq!(sb.read("local-notes/n.txt"), b"notes, changed\n");
    assert_eq!(sb.read(".rift/memory.md"), b"rift's own state, changed\n");
}

/// A file the repository tracks despite an ignore rule is the user's
/// tracked work: it is snapshotted and restored. An ignored file nobody
/// tracks is not.
#[test]
fn tracked_files_hidden_by_an_ignore_rule_are_covered() {
    let Some(sb) = Sandbox::new("tracked-ignored") else {
        return;
    };
    sb.write(".gitignore", "*.log\n.rift/\n");
    sb.write("kept.log", "tracked although ignored\n");
    sb.write("also kept [1].log", "tracked, odd name\n");
    sb.write("scratch.log", "ignored and untracked\n");
    sb.write(".rift/state.log", "rift's own, tracked or not\n");
    sb.write("a.txt", "alpha\n");
    sb.user_git(&["add", "a.txt", ".gitignore"]);
    sb.user_git(&[
        "add",
        "-f",
        "kept.log",
        "also kept [1].log",
        ".rift/state.log",
    ]);
    sb.user_git(&["commit", "-q", "-m", "init"]);
    let index = std::fs::read(sb.path(".git/index")).unwrap();

    let snaps = sb.open();
    let changes = turn(&snaps, || {
        sb.write("kept.log", "changed by the turn\n");
        std::fs::remove_file(sb.path("also kept [1].log")).unwrap();
        sb.write("scratch.log", "changed by the turn\n");
        sb.write(".rift/state.log", "changed by the turn\n");
    });
    assert_eq!(paths_of(&changes), vec!["also kept [1].log", "kept.log"]);
    snaps.restore(&plan_from(&changes), &[]).expect("restore");
    assert_eq!(sb.read("kept.log"), b"tracked although ignored\n");
    assert_eq!(sb.read("also kept [1].log"), b"tracked, odd name\n");
    assert_eq!(sb.read("scratch.log"), b"changed by the turn\n");
    assert_eq!(sb.read(".rift/state.log"), b"changed by the turn\n");
    assert_eq!(
        std::fs::read(sb.path(".git/index")).unwrap(),
        index,
        "looking up the tracked files must not write the project's index"
    );
}

// ---- what may and may not be deleted -------------------------------------

/// A turn that loosens the ignore rules makes files that were there all
/// along look new. They are checked against the rules as they were when the
/// turn started, and left in place; a file the turn really created goes.
#[test]
fn loosened_ignore_rules_never_get_an_old_file_deleted() {
    let Some(sb) = Sandbox::new("ignore-change") else {
        return;
    };
    sb.write(".gitignore", "secret.env\nbuild/\n");
    sb.write("sub/.gitignore", "*.tmp\n");
    sb.write("secret.env", "KEY=1\n");
    sb.write("sub/old.tmp", "was here all along\n");
    sb.write("build/out.o", "object\n");
    sb.write("main.c", "int main;\n");
    let snaps = sb.open();
    let changes = turn(&snaps, || {
        sb.write(".gitignore", "build/\n");
        std::fs::remove_file(sb.path("sub/.gitignore")).unwrap();
        sb.write("brand_new.txt", "made by the turn\n");
    });
    let protected: Vec<_> = changes
        .iter()
        .filter(|c| c.protected)
        .map(|c| String::from_utf8_lossy(&c.path).to_string())
        .collect();
    assert_eq!(protected, vec!["secret.env", "sub/old.tmp"]);

    let applied = snaps.restore(&plan_from(&changes), &[]).expect("restore");
    assert_eq!(outcome(&applied, "secret.env"), Some(Outcome::Kept));
    assert_eq!(outcome(&applied, "sub/old.tmp"), Some(Outcome::Kept));
    assert_eq!(outcome(&applied, "brand_new.txt"), Some(Outcome::Removed));
    assert_eq!(outcome(&applied, ".gitignore"), Some(Outcome::Restored));
    assert_eq!(
        outcome(&applied, "sub/.gitignore"),
        Some(Outcome::Recreated)
    );
    assert_eq!(sb.read("secret.env"), b"KEY=1\n");
    assert_eq!(sb.read("sub/old.tmp"), b"was here all along\n");
    assert!(!sb.exists("brand_new.txt"));
    assert_eq!(sb.read(".gitignore"), b"secret.env\nbuild/\n");
    assert_eq!(sb.read("build/out.o"), b"object\n");
}

/// Two sessions with different ignore rules share one index. A file one of
/// them ignores and the other starts tracking mid-turn looks "created" to
/// the first — and must not be deleted by its rewind.
#[test]
fn a_file_another_session_started_tracking_is_not_deleted() {
    let Some(sb) = Sandbox::new("rule-drift") else {
        return;
    };
    let global = sb.dir.join("global-ignore");
    std::fs::write(&global, "*.scratch\n").unwrap();
    std::fs::write(
        sb.dir.join("user-gitconfig"),
        format!(
            "[core]\n\texcludesFile = {}\n",
            global.display().to_string().replace('\\', "/")
        ),
    )
    .unwrap();
    sb.write("a.txt", "alpha\n");
    sb.write(
        "notes.scratch",
        "the user's, ignored by their global rules\n",
    );

    // The first session starts while the rule is in place…
    let mut opts = sb.opts();
    opts.user_excludes = true;
    let first = Snapshots::open(&sb.root, opts.clone()).unwrap();
    let start = first.snapshot().unwrap();
    // …the user drops the rule and a second session starts.
    std::fs::write(&global, "").unwrap();
    let second = Snapshots::open(&sb.root, opts).unwrap();
    second.snapshot().unwrap();
    sb.write("made.txt", "created during the first session's turn\n");
    let end = first.snapshot().unwrap();

    let changes = first.changes(&start, &end).unwrap();
    assert_eq!(paths_of(&changes), vec!["made.txt", "notes.scratch"]);
    let applied = first.restore(&plan_from(&changes), &[]).expect("restore");
    assert_eq!(outcome(&applied, "notes.scratch"), Some(Outcome::Kept));
    assert_eq!(outcome(&applied, "made.txt"), Some(Outcome::Removed));
    assert_eq!(
        sb.read("notes.scratch"),
        b"the user's, ignored by their global rules\n"
    );
    assert!(!sb.exists("made.txt"));
}

/// Nested git repositories — with commits or without — are outside the
/// snapshots: they do not break them, and a restore never reaches inside.
#[test]
fn nested_repositories_are_left_alone() {
    let Some(sb) = Sandbox::new("nested") else {
        return;
    };
    sb.write("a.txt", "alpha\n");
    sb.write("unborn/f.txt", "in a repository with no commit\n");
    sb.write("vendor/lib/f.txt", "in a repository with a commit\n");
    sb.git_in(&sb.path("unborn"), &["init", "-q"]);
    sb.git_in(&sb.path("vendor/lib"), &["init", "-q"]);
    sb.git_in(&sb.path("vendor/lib"), &["add", "-A"]);
    sb.git_in(&sb.path("vendor/lib"), &["commit", "-q", "-m", "init"]);

    let snaps = sb.open();
    let changes = turn(&snaps, || {
        sb.write("a.txt", "changed\n");
        sb.write("unborn/f.txt", "changed inside\n");
        sb.write("vendor/lib/f.txt", "changed inside\n");
        sb.git_in(&sb.path("vendor/lib"), &["commit", "-q", "-am", "second"]);
    });
    assert!(snaps.disabled().is_none());
    assert_eq!(paths_of(&changes), vec!["a.txt", "vendor/lib"]);
    let applied = snaps.restore(&plan_from(&changes), &[]).expect("restore");
    assert_eq!(outcome(&applied, "a.txt"), Some(Outcome::Restored));
    assert_eq!(outcome(&applied, "vendor/lib"), Some(Outcome::Skipped));
    assert_eq!(sb.read("a.txt"), b"alpha\n");
    assert_eq!(sb.read("unborn/f.txt"), b"changed inside\n");
    assert_eq!(sb.read("vendor/lib/f.txt"), b"changed inside\n");
    assert!(sb.exists("unborn/.git"));
    assert!(sb.exists("vendor/lib/.git"));
}

/// A link inside the project that leads out of it: whatever a turn did
/// behind it, a restore neither writes nor deletes through the link.
#[test]
fn a_restore_never_reaches_through_a_link() {
    let Some(sb) = Sandbox::new("link-out") else {
        return;
    };
    let outside = sb.dir.join("outside-dir");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("theirs.txt"), "before\n").unwrap();
    sb.write("a.txt", "alpha\n");
    let link = sb.path("vendored");
    if !link_dir(&outside, &link) {
        eprintln!("skipped: cannot create a directory link here");
        return;
    }
    let snaps = sb.open();
    let changes = turn(&snaps, || {
        sb.write("a.txt", "changed\n");
        std::fs::write(outside.join("theirs.txt"), "changed behind the link\n").unwrap();
        std::fs::write(outside.join("new.txt"), "created behind the link\n").unwrap();
    });
    let applied = snaps.restore(&plan_from(&changes), &[]);
    let theirs = std::fs::read(outside.join("theirs.txt")).unwrap();
    let new_exists = outside.join("new.txt").exists();
    let link_alive = link.join("theirs.txt").exists();
    unlink_dir(&link);
    let applied = applied.expect("restore");

    assert_eq!(sb.read("a.txt"), b"alpha\n");
    assert_eq!(theirs, b"changed behind the link\n");
    assert!(new_exists, "a file outside the project was deleted");
    assert!(link_alive, "the link itself must survive");
    // git stores a symlink as a link and never looks behind it; a Windows
    // junction it walks into — those paths are reported, not restored.
    for (what, path) in &applied.items {
        if path.starts_with(b"vendored/") {
            assert_eq!(*what, Outcome::Linked);
        }
    }
    assert_eq!(outcome(&applied, "a.txt"), Some(Outcome::Restored));
}

/// A file that became a directory and a directory that became a file both
/// go back.
#[test]
fn files_and_directories_swap_back() {
    let Some(sb) = Sandbox::new("swap") else {
        return;
    };
    sb.write("x", "x was a file\n");
    sb.write("d/inner.txt", "d was a directory\n");
    let snaps = sb.open();
    let before = sb.tree();
    let changes = turn(&snaps, || {
        std::fs::remove_file(sb.path("x")).unwrap();
        sb.write("x/child.txt", "x is a directory now\n");
        std::fs::remove_dir_all(sb.path("d")).unwrap();
        sb.write("d", "d is a file now\n");
    });
    snaps.restore(&plan_from(&changes), &[]).expect("restore");
    assert_eq!(sb.tree(), before);
    assert!(sb.path("x").is_file());
    assert!(sb.path("d").is_dir());
}

/// Putting a file back never costs something the plan does not name: a
/// directory standing in its place goes only if everything in it was
/// created by the rewound turn.
#[test]
fn a_directory_in_the_way_goes_only_if_the_turn_made_all_of_it() {
    for (label, extra, extra_content) in [
        (
            "user-file",
            "x/by-hand.txt",
            "made by hand after the turn\n",
        ),
        ("ignored-file", "x/out.o", "ignored build output\n"),
    ] {
        let Some(sb) = Sandbox::new(&format!("in-the-way-{label}")) else {
            return;
        };
        sb.write(".gitignore", "*.o\n");
        sb.write("x", "x was a file\n");
        sb.write("other.txt", "one\n");
        let snaps = sb.open();
        let changes = turn(&snaps, || {
            std::fs::remove_file(sb.path("x")).unwrap();
            sb.write("x/child.txt", "x is a directory now\n");
            sb.write("other.txt", "two\n");
        });
        sb.write(extra, extra_content);

        let applied = snaps.restore(&plan_from(&changes), &[]).expect("restore");
        assert_eq!(outcome(&applied, "x"), Some(Outcome::Obstructed), "{label}");
        assert_eq!(outcome(&applied, "x/child.txt"), Some(Outcome::Removed));
        assert_eq!(outcome(&applied, "other.txt"), Some(Outcome::Restored));
        assert_eq!(sb.read(extra), extra_content.as_bytes(), "{label}");
        assert!(sb.path("x").is_dir());
        assert!(!sb.exists("x/child.txt"));
        assert_eq!(sb.read("other.txt"), b"one\n");
    }
}

/// Nor does a restore overwrite a file no snapshot holds: an ignored file
/// that has taken a deleted file's name stays.
#[test]
fn an_ignored_file_that_took_the_name_is_not_overwritten() {
    let Some(sb) = Sandbox::new("took-the-name") else {
        return;
    };
    sb.write(".gitignore", "*.o\n");
    sb.write("conf.local", "tracked at the start\n");
    let snaps = sb.open();
    let changes = turn(&snaps, || {
        std::fs::remove_file(sb.path("conf.local")).unwrap();
        sb.write(".gitignore", "*.o\nconf.local\n");
    });
    assert_eq!(paths_of(&changes), vec![".gitignore", "conf.local"]);
    sb.write("conf.local", "new, ignored, in no snapshot\n");

    let applied = snaps.restore(&plan_from(&changes), &[]).expect("restore");
    assert_eq!(outcome(&applied, "conf.local"), Some(Outcome::Obstructed));
    assert_eq!(outcome(&applied, ".gitignore"), Some(Outcome::Restored));
    assert_eq!(sb.read("conf.local"), b"new, ignored, in no snapshot\n");
    assert_eq!(sb.read(".gitignore"), b"*.o\n");
}

/// And a file standing where a parent directory is needed is not removed
/// to make room, unless the rewound turn created it.
#[test]
fn a_file_where_a_directory_is_needed_is_not_removed() {
    let Some(sb) = Sandbox::new("needs-dir") else {
        return;
    };
    sb.write("d/inner.txt", "d was a directory\n");
    sb.write("e/inner.txt", "e was a directory\n");
    let snaps = sb.open();
    let changes = turn(&snaps, || {
        std::fs::remove_dir_all(sb.path("d")).unwrap();
        std::fs::remove_dir_all(sb.path("e")).unwrap();
        sb.write("e", "the turn made e a file\n");
    });
    sb.write("d", "made by hand after the turn\n");

    let applied = snaps.restore(&plan_from(&changes), &[]).expect("restore");
    assert_eq!(outcome(&applied, "d/inner.txt"), Some(Outcome::Obstructed));
    assert_eq!(sb.read("d"), b"made by hand after the turn\n");
    // The turn's own file gives way.
    assert_eq!(outcome(&applied, "e"), Some(Outcome::Removed));
    assert_eq!(outcome(&applied, "e/inner.txt"), Some(Outcome::Recreated));
    assert_eq!(sb.read("e/inner.txt"), b"e was a directory\n");
}

/// Keep git from replacing `rel` until the returned guard is called: the
/// file is held open without write/delete sharing (Windows), or its
/// directory is made read-only (elsewhere). `None` where that stops nobody
/// (root).
fn block_changes_to(sb: &Sandbox, rel: &str) -> Option<Box<dyn FnOnce()>> {
    let path = sb.path(rel);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&path)
            .ok()?;
        Some(Box::new(move || drop(held)))
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir = path.parent()?.to_path_buf();
        let was = std::fs::metadata(&dir).ok()?.permissions();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).ok()?;
        let release = {
            let dir = dir.clone();
            move || {
                let _ = std::fs::set_permissions(&dir, was);
            }
        };
        let probe = dir.join("rift-probe");
        if std::fs::write(&probe, "x").is_ok() {
            let _ = std::fs::remove_file(&probe);
            release();
            return None;
        }
        Some(Box::new(release))
    }
}

/// A restore git cannot finish says so and names the snapshot of the state
/// it was replacing; nothing is lost, and the same restore goes through
/// once the obstacle is gone.
#[test]
fn a_restore_that_cannot_finish_names_its_snapshot() {
    let Some(sb) = Sandbox::new("stuck") else {
        return;
    };
    sb.write("d/f.txt", "one\n");
    let snaps = sb.open();
    let changes = turn(&snaps, || sb.write("d/f.txt", "two\n"));
    let Some(release) = block_changes_to(&sb, "d/f.txt") else {
        return;
    };
    let failed = snaps.restore(&plan_from(&changes), &[]);
    release();
    let why = match failed {
        Err(RestoreError::Failed(why)) => why,
        other => panic!(
            "expected a restore that stops partway, got {:?}",
            other.map(|a| a.items)
        ),
    };
    assert!(
        why.contains("the state before this attempt is snapshot "),
        "{why}"
    );
    let id = why
        .split("is snapshot ")
        .nth(1)
        .and_then(|rest| rest.split(':').next())
        .expect("a snapshot id");
    let kept = snaps
        .shadow(&["cat-file", "-p", &format!("{id}:d/f.txt")])
        .run(None)
        .map(|out| out.stdout)
        .unwrap_or_default();
    assert_eq!(kept, b"two\n", "{why}");

    snaps
        .restore(&plan_from(&changes), &[])
        .expect("second attempt");
    assert_eq!(sb.read("d/f.txt"), b"one\n");
}

/// Read-only files are restored and removed like any other.
#[test]
fn read_only_files_are_restored() {
    let Some(sb) = Sandbox::new("read-only") else {
        return;
    };
    sb.write("f.txt", "one\n");
    let snaps = sb.open();
    let lock_down = |rel: &str| {
        let path = sb.path(rel);
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&path, perms).unwrap();
    };
    let changes = turn(&snaps, || {
        sb.write("f.txt", "two\n");
        lock_down("f.txt");
        sb.write("made.txt", "created read-only\n");
        lock_down("made.txt");
    });
    snaps.restore(&plan_from(&changes), &[]).expect("restore");
    assert_eq!(sb.read("f.txt"), b"one\n");
    assert!(!sb.exists("made.txt"));
}

/// The executable bit is part of a file's state and comes back with it.
#[cfg(unix)]
#[test]
fn the_executable_bit_is_restored() {
    use std::os::unix::fs::PermissionsExt;
    let Some(sb) = Sandbox::new("exec") else {
        return;
    };
    sb.write("run.sh", "#!/bin/sh\necho hi\n");
    sb.write("plain.txt", "plain\n");
    let chmod = |rel: &str, mode: u32| {
        std::fs::set_permissions(sb.path(rel), std::fs::Permissions::from_mode(mode)).unwrap()
    };
    let is_exec = |rel: &str| {
        std::fs::metadata(sb.path(rel))
            .unwrap()
            .permissions()
            .mode()
            & 0o111
            != 0
    };
    chmod("run.sh", 0o755);
    let snaps = sb.open();
    let changes = turn(&snaps, || {
        chmod("run.sh", 0o644);
        chmod("plain.txt", 0o755);
        std::fs::remove_file(sb.path("run.sh")).unwrap();
        sb.write("run.sh", "#!/bin/sh\necho changed\n");
    });
    assert_eq!(paths_of(&changes), vec!["plain.txt", "run.sh"]);
    snaps.restore(&plan_from(&changes), &[]).expect("restore");
    assert!(is_exec("run.sh"));
    assert!(!is_exec("plain.txt"));
    assert_eq!(sb.read("run.sh"), b"#!/bin/sh\necho hi\n");
}

/// A symlink is snapshotted as a link — never followed — and restored as
/// one.
#[cfg(unix)]
#[test]
fn symlinks_are_restored_as_links() {
    let Some(sb) = Sandbox::new("symlink") else {
        return;
    };
    sb.write("real.txt", "real\n");
    sb.write("other.txt", "other\n");
    std::os::unix::fs::symlink("real.txt", sb.path("link.txt")).unwrap();
    let snaps = sb.open();
    let changes = turn(&snaps, || {
        std::fs::remove_file(sb.path("link.txt")).unwrap();
        std::os::unix::fs::symlink("other.txt", sb.path("link.txt")).unwrap();
    });
    assert_eq!(paths_of(&changes), vec!["link.txt"]);
    snaps.restore(&plan_from(&changes), &[]).expect("restore");
    assert_eq!(
        std::fs::read_link(sb.path("link.txt")).unwrap(),
        PathBuf::from("real.txt")
    );
    assert_eq!(sb.read("real.txt"), b"real\n");
    assert_eq!(sb.read("other.txt"), b"other\n");
}

/// Names with spaces, non-ASCII letters and glob characters make the round
/// trip through git and back.
#[test]
fn unusual_file_names_round_trip() {
    let Some(sb) = Sandbox::new("names") else {
        return;
    };
    let names = [
        "dir with space/ünï cödé.txt",
        "we ird/[x] #1!.txt",
        "wide\u{2003}gap.txt",
    ];
    for name in names {
        sb.write(name, "before\n");
    }
    let snaps = sb.open();
    let before = sb.tree();
    let changes = turn(&snaps, || {
        sb.write(names[0], "after\n");
        std::fs::remove_file(sb.path(names[1])).unwrap();
        sb.write(names[2], "after\n");
        sb.write("dir with space/new one.txt", "new\n");
    });
    assert_eq!(changes.len(), 4, "{:?}", paths_of(&changes));
    let applied = snaps.restore(&plan_from(&changes), &[]).expect("restore");
    assert_eq!(sb.tree(), before);
    assert_eq!(applied.items.len(), 4);
    let first = &applied.items[0].1;
    assert_eq!(snaps.abs(first), sb.path(&String::from_utf8_lossy(first)));
    assert_eq!(snaps.rel(&snaps.abs(first)).as_ref(), Some(first));
}

/// An edit that keeps a file's size, made right after a snapshot — inside
/// the same timestamp tick — is still seen (git's racy-index handling; the
/// shared index must not defeat it).
#[test]
fn same_size_edits_right_after_a_snapshot_are_seen() {
    let Some(sb) = Sandbox::new("racy") else {
        return;
    };
    sb.write("f.txt", "aaaa");
    let snaps = sb.open();
    let mut last = snaps.snapshot().unwrap();
    for content in ["bbbb", "cccc", "dddd", "eeee"] {
        sb.write("f.txt", content);
        let next = snaps.snapshot().unwrap();
        assert_ne!(next, last, "the edit to {content} went unnoticed");
        last = next;
    }
}

// ---- sessions sharing a project ------------------------------------------

/// Two sessions in one project share a store. Their snapshots do not
/// collide, each restores its own turn, and concurrent snapshots queue up
/// instead of failing.
#[test]
fn two_sessions_share_a_store_without_clobbering() {
    let Some(sb) = Sandbox::new("two-sessions") else {
        return;
    };
    sb.write("x.txt", "x0\n");
    sb.write("y.txt", "y0\n");
    let (one, two) = (sb.open(), sb.open());
    assert_eq!(one.git_dir(), two.git_dir());
    assert_ne!(one.0.excludes, two.0.excludes);

    let mine = turn(&one, || sb.write("x.txt", "x1\n"));
    let theirs = turn(&two, || sb.write("y.txt", "y1\n"));
    assert_eq!(paths_of(&mine), vec!["x.txt"]);
    assert_eq!(paths_of(&theirs), vec!["y.txt"]);
    one.restore(&plan_from(&mine), &[]).expect("restore");
    assert_eq!(sb.read("x.txt"), b"x0\n");
    assert_eq!(sb.read("y.txt"), b"y1\n", "the other session's turn stands");
    two.restore(&plan_from(&theirs), &[]).expect("restore");
    assert_eq!(sb.read("y.txt"), b"y0\n");

    let trees: Vec<TreeId> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..6)
            .map(|i| {
                let session = if i % 2 == 0 { &one } else { &two };
                scope.spawn(move || session.snapshot().expect("concurrent snapshot"))
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert!(trees.iter().all(|t| *t == trees[0]));

    // Each session cleans up its own ignore-rules file, and only its own.
    let rules = one.0.excludes.clone();
    assert!(rules.is_file());
    drop(one);
    assert!(!rules.exists());
    assert!(two.0.excludes.is_file());
    assert!(two.snapshot().is_ok());
}

/// A lock left by a session that died is taken over once its time is up; a
/// live one is waited for, then given up on.
#[test]
fn a_dead_sessions_lock_is_taken_over() {
    let Some(sb) = Sandbox::new("lock") else {
        return;
    };
    let dir = sb.dir.join("store");
    std::fs::create_dir_all(&dir).unwrap();
    let lock_file = dir.join("rift.lock");
    let short = Duration::from_millis(150);

    std::fs::write(&lock_file, (now_ms() + 60_000).to_string()).unwrap();
    assert!(StoreLock::acquire(&dir, short, short).is_none());

    std::fs::write(&lock_file, (now_ms() - 60_000).to_string()).unwrap();
    let held = StoreLock::acquire(&dir, short, short).expect("stale lock is taken over");
    assert!(StoreLock::acquire(&dir, short, short).is_none());
    drop(held);
    assert!(!lock_file.exists());

    // A holder that overran and was taken over does not release — or
    // extend — the lock that is now somebody else's.
    let overran = StoreLock::acquire(&dir, short, short).expect("free");
    std::fs::write(&lock_file, format!("{} someone-else", now_ms() + 60_000)).unwrap();
    overran.extend(Duration::from_secs(600));
    drop(overran);
    let text = std::fs::read_to_string(&lock_file).unwrap();
    assert!(text.ends_with(" someone-else"), "{text}");
    std::fs::remove_file(&lock_file).unwrap();

    let gate = Gate::default();
    let first = gate.enter(short).expect("free gate");
    assert!(gate.enter(short).is_none());
    drop(first);
    assert!(gate.enter(short).is_some());
}

// ---- housekeeping --------------------------------------------------------

/// Pruning removes what no recent snapshot needs and nothing a recent one
/// does — including old, unchanged content that only a recent snapshot
/// (not the index) still points at. That is what a turn record relies on.
#[test]
fn housekeeping_prunes_old_objects_but_never_a_recent_snapshot() {
    let Some(sb) = Sandbox::new("prune") else {
        return;
    };
    sb.write("stable.txt", "never changes\n");
    sb.write("churn.txt", "one\n");
    let snaps = sb.open();
    snaps.snapshot().unwrap();
    sb.write("churn.txt", "two\n");
    let old = snaps.snapshot().unwrap();
    let doomed = turn(&snaps, || sb.write("churn.txt", "three\n"))[0]
        .before
        .clone()
        .unwrap()
        .oid;

    // Age every object in the store by a month.
    fn age(dir: &Path) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                age(&path);
                continue;
            }
            let mut perms = std::fs::metadata(&path).unwrap().permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            std::fs::set_permissions(&path, perms).unwrap();
            let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            file.set_modified(SystemTime::now() - Duration::from_secs(30 * 24 * 60 * 60))
                .unwrap();
        }
    }
    age(&snaps.git_dir().join("objects"));

    // Today's turn: `fresh` is its start, and the turn moves the index on,
    // so only the (new) tree of `fresh` still points at "three".
    sb.write("fresh.txt", "new today\n");
    let fresh = snaps.snapshot().unwrap();
    let todays = turn(&snaps, || sb.write("churn.txt", "four\n"));
    let needed = todays[0].before.clone().unwrap().oid;
    assert!(in_store(&snaps, &doomed) && in_store(&snaps, old.as_str()));

    snaps.maintain();
    assert!(snaps.git_dir().join("maintained").is_file());
    assert!(
        !in_store(&snaps, &doomed),
        "an old object nothing recent needs should be gone"
    );
    assert!(
        !in_store(&snaps, old.as_str()),
        "an old snapshot should be gone"
    );
    assert!(in_store(&snaps, fresh.as_str()));
    assert!(
        in_store(&snaps, &needed),
        "pruned content that a recent snapshot still needs"
    );
    // And today's turn still rewinds.
    snaps.restore(&plan_from(&todays), &[]).expect("restore");
    assert_eq!(sb.read("churn.txt"), b"three\n");

    // Run again right away: the daily stamp holds it back.
    let stamp = std::fs::read_to_string(snaps.git_dir().join("maintained")).unwrap();
    std::thread::sleep(Duration::from_millis(5));
    snaps.maintain();
    assert_eq!(
        std::fs::read_to_string(snaps.git_dir().join("maintained")).unwrap(),
        stamp
    );
}

/// The snapshot index is only a cache: a damaged one is rebuilt, and turns
/// recorded before it broke still rewind.
#[test]
fn a_damaged_index_is_rebuilt() {
    let Some(sb) = Sandbox::new("bad-index") else {
        return;
    };
    sb.write("a.txt", "alpha\n");
    sb.write("b.txt", "bravo\n");
    let snaps = sb.open();
    let changes = turn(&snaps, || sb.write("a.txt", "changed\n"));
    let good = snaps.snapshot().unwrap();
    for garbage in [&b"not an index at all"[..], &b""[..]] {
        std::fs::write(snaps.git_dir().join("index"), garbage).unwrap();
        assert_eq!(snaps.snapshot().expect("rebuilt"), good);
    }
    assert!(snaps.disabled().is_none());
    std::fs::write(snaps.git_dir().join("index"), b"DIRC garbage").unwrap();
    snaps.restore(&plan_from(&changes), &[]).expect("restore");
    assert_eq!(sb.read("a.txt"), b"alpha\n");
}

/// Past its size cap a store is started over; a session still holding
/// snapshots from before finds them gone and says so instead of guessing.
#[test]
fn a_store_over_its_cap_starts_over() {
    let Some(sb) = Sandbox::new("cap") else {
        return;
    };
    sb.write("a.txt", "alpha\n");
    sb.write("big.bin", vec![7u8; 64 * 1024]);
    let mut opts = sb.opts();
    opts.limits.store_cap = 16;
    let snaps = Snapshots::open(&sb.root, opts).unwrap();
    let changes = turn(&snaps, || sb.write("a.txt", "changed\n"));
    assert!(dir_size(&snaps.git_dir().join("objects")) > 16);

    snaps.maintain();
    assert_eq!(dir_size(&snaps.git_dir().join("objects")), 0);
    assert!(!snaps.git_dir().join("index").exists());
    match snaps.restore(&plan_from(&changes), &[]) {
        Err(RestoreError::Unavailable(why)) => assert!(why.contains("no longer"), "{why}"),
        Err(RestoreError::Failed(why)) => panic!("must refuse up front: {why}"),
        Ok(_) => panic!("restored from a store that was started over"),
    }
    assert_eq!(sb.read("a.txt"), b"changed\n");
    // The store works again from here on.
    let again = turn(&snaps, || sb.write("a.txt", "changed again\n"));
    snaps.restore(&plan_from(&again), &[]).expect("restore");
    assert_eq!(sb.read("a.txt"), b"changed\n");
}

/// Stores of projects nobody has opened for a month are removed — and only
/// those, and only directories that are rift snapshot stores.
#[test]
fn idle_project_stores_are_removed() {
    let Some(sb) = Sandbox::new("idle") else {
        return;
    };
    sb.write("a.txt", "alpha\n");
    let snaps = sb.open();
    snaps.snapshot().unwrap();
    let month = Duration::from_secs(40 * 24 * 60 * 60);
    let store = |name: &str, marker: bool, age: Option<Duration>, locked: bool| {
        let dir = sb.base.join(name);
        std::fs::create_dir_all(dir.join("objects")).unwrap();
        if marker {
            std::fs::write(dir.join("rift-root"), "/some/project").unwrap();
        }
        std::fs::write(dir.join("last-used"), "0").unwrap();
        if let Some(age) = age {
            let file = std::fs::OpenOptions::new()
                .write(true)
                .open(dir.join("last-used"))
                .unwrap();
            file.set_modified(SystemTime::now() - age).unwrap();
        }
        if locked {
            std::fs::write(dir.join("rift.lock"), (now_ms() + 600_000).to_string()).unwrap();
        }
        dir
    };
    let idle = store("idle", true, Some(month), false);
    let recent = store("recent", true, None, false);
    let in_use = store("in-use", true, Some(month), true);
    let not_ours = store("not-a-store", false, Some(month), false);
    // A lock left behind by a session that died long ago protects nothing.
    let abandoned = store("abandoned", true, Some(month), false);
    std::fs::write(abandoned.join("rift.lock"), "1000 dead-session").unwrap();

    snaps.maintain();
    assert!(!idle.exists(), "an idle store should be removed");
    assert!(!abandoned.exists());
    assert!(recent.exists());
    assert!(in_use.exists());
    assert!(not_ours.exists());
    assert!(snaps.git_dir().join("HEAD").is_file());
}

/// The background warm-up builds the first snapshot off the turn path.
#[test]
fn prewarm_builds_the_first_snapshot_in_the_background() {
    let Some(sb) = Sandbox::new("prewarm") else {
        return;
    };
    sb.write("a.txt", "alpha\n");
    let snaps = sb.open();
    snaps.prewarm();
    let deadline = Instant::now() + Duration::from_secs(120);
    while !snaps.git_dir().join("maintained").is_file() {
        assert!(Instant::now() < deadline, "the warm-up never finished");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(snaps.git_dir().join("index").is_file());
    assert!(snaps.disabled().is_none());
    assert!(snaps.snapshot().is_ok());
}

/// A store that would sit inside the project it snapshots excludes itself.
#[test]
fn a_store_inside_the_project_does_not_snapshot_itself() {
    let Some(sb) = Sandbox::new("inside") else {
        return;
    };
    sb.write("a.txt", "alpha\n");
    let mut opts = sb.opts();
    opts.base = sb.path("data dir/rift/snapshots");
    let snaps = Snapshots::open(&sb.root, opts).unwrap();
    let first = snaps.snapshot().unwrap();
    let listing = snaps
        .shadow(&["ls-tree", "-r", "--name-only", first.as_str()])
        .run(None)
        .ok()
        .expect("ls-tree runs");
    assert_eq!(String::from_utf8_lossy(&listing.stdout).trim(), "a.txt");
    assert_eq!(
        snaps.snapshot().unwrap(),
        first,
        "the store must not see itself"
    );
}

// ---- small pieces --------------------------------------------------------

#[test]
fn raw_diffs_parse() {
    let zero = "0".repeat(40);
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    let raw = format!(
        ":100644 100644 {a} {b} M\0src/x.rs\0:000000 100644 {zero} {b} A\0new file.txt\0\
         :100755 000000 {a} {zero} D\0gone.sh\0"
    );
    let changes = parse_raw_diff(raw.as_bytes()).unwrap();
    assert_eq!(changes.len(), 3);
    assert_eq!(changes[0].path, b"src/x.rs");
    assert_eq!(
        changes[0].before,
        Some(Entry {
            mode: "100644".into(),
            oid: a.clone()
        })
    );
    assert_eq!(changes[1].path, b"new file.txt");
    assert_eq!(changes[1].before, None);
    assert_eq!(changes[2].before.as_ref().unwrap().mode, "100755");
    assert!(changes.iter().all(|c| !c.protected));
    assert!(parse_raw_diff(b"").unwrap().is_empty());
    assert!(parse_raw_diff(b"garbage\0").is_none());
    assert!(parse_raw_diff(format!(":100644 100644 {a} {b} M\0").as_bytes()).is_none());
}

#[test]
fn helpers_behave() {
    assert_eq!(
        unborn_repository(
            "warning: x\nerror: 'vendor/new repo/' does not have a commit checked out\n\
             fatal: adding files failed"
        ),
        Some("vendor/new repo/")
    );
    assert_eq!(
        unborn_repository("error: open(\"x\"): Permission denied"),
        None
    );
    assert_eq!(escape_pattern("a b[1]#!*"), "a\\ b\\[1\\]\\#\\!\\*");
    assert!(TreeId::parse(&"a".repeat(40)).is_some());
    assert!(TreeId::parse(&format!("{}\n", "0f".repeat(32))).is_some());
    assert!(TreeId::parse("not a tree").is_none());
    assert_eq!(TreeId::parse(&"a".repeat(40)).unwrap().short().len(), 10);
    assert_eq!(first_line("\n  fatal: nope  \nmore"), "fatal: nope");
    assert!(always_excluded(b".rift/worktrees/a/src/x.rs"));
    assert!(always_excluded(b"pkg/.hg/store"));
    assert!(!always_excluded(b".rift"));
    assert!(!always_excluded(b"src/.riftrc/x"));
    // One project, one store — however the root is spelled.
    assert_eq!(root_key(Path::new("/p/a")), root_key(Path::new("/p/a")));
    assert_ne!(root_key(Path::new("/p/a")), root_key(Path::new("/p/b")));
    if cfg!(windows) {
        assert_eq!(
            root_key(Path::new("C:\\Proj\\App")),
            root_key(Path::new("c:/proj/app"))
        );
    }
    assert_eq!(
        tidy(Path::new("/a/./b/../c")),
        ["/", "a", "c"].iter().collect::<PathBuf>()
    );
}

/// Timings on a real tree, for the numbers quoted in the docs:
///
/// ```text
/// RIFT_SNAPSHOT_BENCH=<dir> cargo test -p rift-core --lib \
///     snapshot::tests::timings -- --ignored --nocapture
/// ```
///
/// `<dir>` must be a throwaway copy of a project: the run changes three
/// files in it and puts them back. The store goes to the temp dir.
#[test]
#[ignore = "manual measurement: set RIFT_SNAPSHOT_BENCH to a throwaway project copy"]
fn timings_on_a_real_tree() {
    let Some(dir) = std::env::var_os("RIFT_SNAPSHOT_BENCH") else {
        eprintln!("RIFT_SNAPSHOT_BENCH is not set");
        return;
    };
    let base = std::env::temp_dir().join(format!("rift-snap-bench-{}", std::process::id()));
    let mut opts = SnapshotOptions::new(&base);
    opts.force = true;
    let snaps = Snapshots::open(Path::new(&dir), opts).expect("open");
    let root = snaps.root().to_path_buf();
    let timed = |label: &str, f: &mut dyn FnMut()| {
        let t = Instant::now();
        f();
        eprintln!("{label:<34} {:>8.1} ms", t.elapsed().as_secs_f64() * 1000.0);
    };

    let mut first = None;
    timed("first snapshot (cold)", &mut || {
        first = Some(snaps.snapshot().expect("first snapshot"))
    });
    let listing = snaps
        .shadow(&[
            "ls-tree",
            "-r",
            "--name-only",
            "-z",
            first.unwrap().as_str(),
        ])
        .run(None)
        .ok()
        .expect("ls-tree");
    let files: Vec<&[u8]> = listing
        .stdout
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .collect();
    eprintln!(
        "{:<34} {:>8} files, store {:.1} MB",
        "",
        files.len(),
        dir_size(snaps.git_dir()) as f64 / 1_048_576.0
    );
    for round in 1..=5 {
        timed(
            &format!("snapshot, nothing changed (#{round})"),
            &mut || {
                snaps.snapshot().expect("snapshot");
            },
        );
    }
    assert!(files.len() >= 2, "need at least two files to change");
    let (edit, delete) = (snaps.abs(files[0]), snaps.abs(files[files.len() / 2]));
    let created = root.join("rift-snapshot-bench-created.txt");
    let (was_edit, was_delete) = (
        std::fs::read(&edit).unwrap(),
        std::fs::read(&delete).unwrap(),
    );
    let mut start = None;
    timed("turn start snapshot", &mut || {
        start = Some(snaps.snapshot().expect("snapshot"))
    });
    std::fs::write(&edit, b"changed by the bench\n").unwrap();
    std::fs::remove_file(&delete).unwrap();
    std::fs::write(&created, b"created by the bench\n").unwrap();
    let mut end = None;
    timed("turn end snapshot (3 changes)", &mut || {
        end = Some(snaps.snapshot().expect("snapshot"))
    });
    let mut changes = vec![];
    timed("diff of the turn", &mut || {
        changes = snaps
            .changes(start.as_ref().unwrap(), end.as_ref().unwrap())
            .expect("changes")
    });
    assert_eq!(changes.len(), 3);
    timed("restore (3 paths)", &mut || {
        snaps.restore(&plan_from(&changes), &[]).expect("restore");
    });
    assert_eq!(std::fs::read(&edit).unwrap(), was_edit);
    assert_eq!(std::fs::read(&delete).unwrap(), was_delete);
    assert!(!created.exists());
    timed("housekeeping (prune)", &mut || snaps.maintain());
    drop(snaps);
    make_writable(&base);
    let _ = std::fs::remove_dir_all(&base);
}
