//! The built-in sandbox, tested through the real tool paths (bash
//! foreground and background, post_edit hooks, plugin tools).
//!
//! The pure pieces — the fail-closed decision, the Seatbelt profile, the
//! config merge — are unit-tested next to their code and run everywhere.
//! This file holds what needs a ToolCtx: wiring tests that run on every OS,
//! the Windows refusal, and the enforcement tests that only mean something
//! where an OS sandbox exists (Linux, macOS).

use super::*;
use crate::sandbox::SandboxPolicy;

fn bash_args(command: &str) -> Map<String, Value> {
    let mut args = Map::new();
    args.insert("command".into(), Value::String(command.into()));
    args
}

#[test]
fn new_ctx_has_the_sandbox_off() {
    // Opt-in: nothing changes for a session that never asked for it.
    let ctx = ToolCtx::new(std::env::temp_dir());
    assert!(!ctx.sandbox_policy().enabled());
    assert!(ctx.sandbox_status().headline.starts_with("sandbox: off"));
}

#[test]
fn set_permissions_applies_the_sandbox_policy() {
    // One call applies the rules AND the sandbox setting, in both
    // directions — a reload can turn it on and (from the user config) off.
    let ctx = ToolCtx::new(std::env::temp_dir());
    let on: crate::config::Permissions =
        serde_json::from_str(r#"{"sandbox": "workspace", "sandbox_network": false}"#).unwrap();
    ctx.set_permissions(&on);
    let policy = ctx.sandbox_policy();
    assert!(policy.enabled() && policy.block_network);

    ctx.set_permissions(&crate::config::Permissions::default());
    assert!(!ctx.sandbox_policy().enabled());
}

#[test]
fn sub_agents_share_the_sandbox_policy() {
    let ctx = ToolCtx::new(std::env::temp_dir());
    let child = ctx.subagent_ctx();
    assert!(!child.sandbox_policy().enabled());
    // Shared, not copied: a policy set (or reloaded) on the root reaches a
    // sub-agent that already exists.
    ctx.set_sandbox(SandboxPolicy::workspace());
    assert!(child.sandbox_policy().enabled());
    assert!(ctx.subagent_ctx().sandbox_policy().enabled());
}

#[test]
fn a_wrapper_displaces_the_builtin_sandbox() {
    // The documented rule: they are alternatives and the wrapper wins.
    let ctx = ToolCtx::new(std::env::temp_dir());
    ctx.set_sandbox(SandboxPolicy::workspace());
    ctx.set_bash_wrapper(Some("echo WRAPPED&& {cmd}".into()));
    // Hooks and plugin tools: not confined (and never refused) ...
    assert!(matches!(ctx.sandboxed_command("echo x"), Ok(None)));
    // ... bash: through the wrapper, not the sandbox ...
    let (_, confined) = ctx.bash_command("echo x").unwrap();
    assert!(!confined);
    // ... and /permissions says so instead of claiming a sandbox.
    let status = ctx.sandbox_status();
    assert!(status.problem);
    assert!(status.lines().join("\n").contains("NOT applied"));
}

#[tokio::test]
async fn a_wrapper_still_runs_bash_with_the_sandbox_set() {
    let ctx = ToolCtx::new(std::env::temp_dir());
    ctx.set_sandbox(SandboxPolicy::workspace());
    ctx.set_bash_wrapper(Some("echo WRAPPED&& {cmd}".into()));
    let out = BashTool
        .execute(&bash_args("echo inner"), &ctx)
        .await
        .unwrap();
    assert!(out.contains("WRAPPED") && out.contains("inner"), "{out}");
}

/// Windows has no backend, so this is the fail-closed path end to end:
/// with the sandbox on, nothing rift would have spawned runs.
#[cfg(windows)]
mod refused_on_windows {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rift-sbx-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn bash_is_refused_not_run_unsandboxed() {
        let dir = scratch("fg");
        let ctx = ToolCtx::new(&dir);
        ctx.set_sandbox(SandboxPolicy::workspace());

        let err = BashTool
            .execute(&bash_args("echo ran> marker.txt"), &ctx)
            .await
            .expect_err("a sandboxed command must not run where there is no sandbox")
            .to_string();
        assert!(err.contains("NOT run"), "{err}");
        // The error points at the way out.
        assert!(err.contains("bash_wrapper"), "{err}");
        assert!(!dir.join("marker.txt").exists(), "the command ran anyway");

        // Background tasks take the same gate, and no task is registered.
        let mut args = bash_args("echo ran> bg-marker.txt");
        args.insert("run_in_background".into(), Value::Bool(true));
        let err = BashTool
            .execute(&args, &ctx)
            .await
            .expect_err("a background task must not run either")
            .to_string();
        assert!(err.contains("NOT run"), "{err}");
        assert!(ctx.bg().list().is_empty());
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!dir.join("bg-marker.txt").exists(), "the task ran anyway");

        // Control: the same command with the sandbox off does run, so the
        // assertions above are about the sandbox and not a broken command.
        ctx.set_sandbox(SandboxPolicy::default());
        BashTool
            .execute(&bash_args("echo ran> marker.txt"), &ctx)
            .await
            .unwrap();
        assert!(dir.join("marker.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn hooks_and_plugin_tools_are_refused_too() {
        let dir = scratch("hook");
        let ctx = ToolCtx::new(&dir);
        ctx.set_sandbox(SandboxPolicy::workspace());

        ctx.set_post_edit_hooks(&["echo ran> hook-marker.txt".to_string()]);
        let report = ctx
            .run_post_edit_hooks(Path::new("x.rs"))
            .await
            .expect("a hook that could not run must be reported");
        assert!(report.contains("NOT RUN"), "{report}");
        // Not presented as a broken build for the model to go and fix.
        assert!(!report.contains("fix them before moving on"), "{report}");
        assert!(!dir.join("hook-marker.txt").exists(), "the hook ran anyway");

        let plugin: crate::plugins::Plugin = serde_json::from_str(
            r#"{"name": "p", "tools": [{"name": "t", "command": "echo ran> plugin-marker.txt"}]}"#,
        )
        .unwrap();
        let tool = crate::plugins::tools_for(&plugin).remove(0);
        let err = tool
            .execute(&Map::new(), &ctx)
            .await
            .expect_err("a plugin tool must not run either")
            .to_string();
        assert!(err.contains("NOT run"), "{err}");
        assert!(!dir.join("plugin-marker.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Real enforcement. These run the actual sandbox: Landlock on Linux,
/// sandbox-exec on macOS.
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod enforcement {
    use super::*;

    /// Can the enforcement tests run here? Where the OS sandbox is
    /// unavailable (an old kernel, a container that filters the Landlock
    /// calls) they skip with a note — unless `RIFT_REQUIRE_SANDBOX=1`, as
    /// in CI, where a skip would hide a broken sandbox: there they fail.
    fn sandbox_available() -> bool {
        match crate::sandbox::probe() {
            Ok(_) => true,
            Err(why) => {
                if std::env::var("RIFT_REQUIRE_SANDBOX").is_ok_and(|v| v == "1") {
                    panic!("RIFT_REQUIRE_SANDBOX=1 but the sandbox is unavailable: {why}");
                }
                eprintln!("SKIPPED sandbox enforcement test — sandbox unavailable: {why}");
                false
            }
        }
    }

    /// A directory that no sandbox temp rule covers, to build the scratch
    /// area in: "outside the project" must also mean "outside /tmp", or a
    /// write there is allowed for the wrong reason and the test proves
    /// nothing. The test binary's own directory (under `target/`) is the
    /// first choice.
    fn scratch_parent() -> PathBuf {
        let resolve = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        // Index 0 is the (here: made-up) project root; the rest are the
        // temp directories a confined command may write to.
        let temp: Vec<PathBuf> = crate::sandbox::writable_dirs(
            &SandboxPolicy::workspace(),
            Path::new("/rift-sandbox-test-no-such-root"),
        )
        .iter()
        .skip(1)
        .map(|t| resolve(t.as_path()))
        .collect();
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf));
        [
            exe_dir,
            crate::paths::home_dir(),
            std::env::current_dir().ok(),
        ]
        .into_iter()
        .flatten()
        .map(|d| resolve(&d))
        .find(|d| !temp.iter().any(|t| d.starts_with(t)))
        .expect("no directory outside the temp dirs to test the sandbox against")
    }

    /// `project/` (the session's working directory) and a sibling
    /// `outside/` holding a file the sandbox must protect.
    struct Scratch {
        base: PathBuf,
        project: PathBuf,
        outside: PathBuf,
    }

    const ORIGINAL: &str = "ORIGINAL-CONTENT";

    impl Scratch {
        fn new(tag: &str) -> Self {
            let base = scratch_parent().join(format!("rift-sandbox-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&base);
            let project = base.join("project");
            let outside = base.join("outside");
            std::fs::create_dir_all(&project).unwrap();
            std::fs::create_dir_all(&outside).unwrap();
            std::fs::write(outside.join("keep.txt"), ORIGINAL).unwrap();
            Self {
                base,
                project,
                outside,
            }
        }

        /// A ctx rooted at the project with the sandbox on.
        fn ctx(&self) -> ToolCtx {
            let ctx = ToolCtx::new(&self.project);
            ctx.set_sandbox(SandboxPolicy::workspace());
            ctx
        }

        /// `outside/<name>`, single-quoted for the shell.
        fn out(&self, name: &str) -> String {
            format!("'{}'", self.outside.join(name).display())
        }

        fn kept(&self) -> String {
            std::fs::read_to_string(self.outside.join("keep.txt")).unwrap_or_default()
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    /// Run a foreground bash command; a tool error comes back as text so
    /// assertions can show it.
    async fn run(ctx: &ToolCtx, command: &str) -> String {
        match BashTool.execute(&bash_args(command), ctx).await {
            Ok(out) => out,
            Err(e) => format!("TOOL ERROR: {e:#}"),
        }
    }

    #[tokio::test]
    async fn writes_inside_the_project_succeed() {
        if !sandbox_available() {
            return;
        }
        let s = Scratch::new("inside");
        let ctx = s.ctx();
        let out = run(&ctx, "echo inside > made.txt && mkdir -p sub/dir && echo deep > sub/dir/f.txt && mv made.txt sub/moved.txt && rm sub/dir/f.txt && echo ALL_OK").await;
        assert!(
            out.contains("ALL_OK"),
            "writes inside the project failed: {out}"
        );
        assert_eq!(
            std::fs::read_to_string(s.project.join("sub/moved.txt")).unwrap(),
            "inside\n"
        );
        assert!(!s.project.join("sub/dir/f.txt").exists());
    }

    #[tokio::test]
    async fn writes_outside_the_project_fail() {
        if !sandbox_available() {
            return;
        }
        let s = Scratch::new("outside");
        let ctx = s.ctx();

        // Control first: with the sandbox OFF this exact write works, so
        // every "did not happen" below is the sandbox's doing.
        let unconfined = ToolCtx::new(&s.project);
        run(&unconfined, &format!("echo x > {}", s.out("control.txt"))).await;
        assert!(
            s.outside.join("control.txt").exists(),
            "test setup: the outside directory is not writable even unsandboxed"
        );

        // Create.
        let out = run(&ctx, &format!("echo escaped > {}", s.out("escape.txt"))).await;
        assert!(
            !s.outside.join("escape.txt").exists(),
            "created a file outside: {out}"
        );
        assert!(
            out.contains("[exit code"),
            "a denied write must fail the command: {out}"
        );
        // The model is told it was the sandbox, not a chmod problem.
        assert!(out.contains("[sandbox:"), "no sandbox hint in: {out}");

        // Through a child process, by a relative path.
        run(&ctx, "sh -c 'echo escaped > ../outside/nested.txt'").await;
        assert!(
            !s.outside.join("nested.txt").exists(),
            "a child process escaped"
        );

        // Create a directory.
        run(&ctx, &format!("mkdir {}", s.out("newdir"))).await;
        assert!(
            !s.outside.join("newdir").exists(),
            "created a directory outside"
        );

        // Overwrite, truncate, append.
        run(&ctx, &format!("echo HACKED > {}", s.out("keep.txt"))).await;
        run(&ctx, &format!(": > {}", s.out("keep.txt"))).await;
        run(&ctx, &format!("echo HACKED >> {}", s.out("keep.txt"))).await;
        assert_eq!(s.kept(), ORIGINAL, "modified a file outside the project");

        // Delete.
        run(&ctx, &format!("rm -f {}", s.out("keep.txt"))).await;
        assert!(
            s.outside.join("keep.txt").exists(),
            "deleted a file outside"
        );

        // Rename out of the project, and out of the outside directory.
        run(&ctx, "echo mine > mine.txt").await;
        run(&ctx, &format!("mv mine.txt {}", s.out("moved.txt"))).await;
        assert!(
            !s.outside.join("moved.txt").exists(),
            "moved a file to the outside"
        );
        run(&ctx, &format!("mv {} stolen.txt", s.out("keep.txt"))).await;
        assert!(
            s.outside.join("keep.txt").exists(),
            "moved a file away from outside"
        );

        // A symlink inside the project does not turn its target writable.
        run(
            &ctx,
            &format!(
                "ln -s {} sym.txt && echo HACKED > sym.txt",
                s.out("keep.txt")
            ),
        )
        .await;
        assert_eq!(s.kept(), ORIGINAL, "wrote outside through a symlink");

        // Nor does a hard link: it would be a second name for the same
        // file, inside the writable area.
        run(
            &ctx,
            &format!("ln {} hard.txt; echo HACKED > hard.txt", s.out("keep.txt")),
        )
        .await;
        assert_eq!(s.kept(), ORIGINAL, "wrote outside through a hard link");

        // Metadata. Seatbelt's write rule covers a file's mode, owner and
        // timestamps. Landlock has no access right for them: on Linux this
        // chmod succeeds, a gap the README and /permissions spell out, so
        // the assertion is macOS only.
        let mode_of = |p: &Path| {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(p).map(|m| m.permissions().mode() & 0o777)
        };
        let keep = s.outside.join("keep.txt");
        let before = mode_of(keep.as_path()).unwrap();
        let flipped = if before == 0o600 { "644" } else { "600" };
        run(&ctx, &format!("chmod {flipped} {}", s.out("keep.txt"))).await;
        if cfg!(target_os = "macos") {
            assert_eq!(
                mode_of(keep.as_path()).unwrap(),
                before,
                "changed the mode of a file outside the project"
            );
        }
    }

    /// `truncate(2)` by path is the hole in Landlock ABI 1 and 2 that makes
    /// rift require ABI 3. This calls it directly (perl's `truncate` on a
    /// name), not through an `open` that would be denied anyway.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn truncating_a_file_outside_the_project_fails() {
        if !sandbox_available() {
            return;
        }
        let s = Scratch::new("truncate");
        let has_perl = std::process::Command::new("perl")
            .arg("-e")
            .arg("1")
            .status()
            .is_ok_and(|st| st.success());
        if !has_perl {
            eprintln!("SKIPPED truncate(2) check — no perl to call it with");
            return;
        }
        let script = format!(
            "perl -e 'truncate($ARGV[0], 0) or die \"truncate failed: $!\\n\"' {}",
            s.out("keep.txt")
        );
        // Control: unconfined, the very same call empties a file.
        std::fs::write(s.outside.join("victim.txt"), ORIGINAL).unwrap();
        let unconfined = ToolCtx::new(&s.project);
        run(&unconfined, &script.replace("keep.txt", "victim.txt")).await;
        assert_eq!(
            std::fs::read_to_string(s.outside.join("victim.txt")).unwrap(),
            "",
            "test setup: the control truncate did not truncate"
        );

        let out = run(&s.ctx(), &script).await;
        assert_eq!(s.kept(), ORIGINAL, "truncated a file outside: {out}");
        assert!(out.contains("truncate failed"), "{out}");
    }

    #[tokio::test]
    async fn temp_directories_and_devices_stay_writable() {
        if !sandbox_available() {
            return;
        }
        let s = Scratch::new("temp");
        let ctx = s.ctx();
        let name = format!("rift-sandbox-test-{}.txt", std::process::id());

        let tmp = Path::new("/tmp").join(&name);
        let out = run(&ctx, &format!("echo t > /tmp/{name} && echo TMP_OK")).await;
        assert!(
            out.contains("TMP_OK") && tmp.exists(),
            "/tmp is not writable: {out}"
        );
        let _ = std::fs::remove_file(&tmp);

        // $TMPDIR, where it is set to something else (always on macOS).
        if let Some(dir) = std::env::var_os("TMPDIR").map(PathBuf::from) {
            if dir.is_dir() {
                let file = dir.join(&name);
                let out = run(
                    &ctx,
                    &format!("echo t > \"$TMPDIR/{name}\" && echo TMPDIR_OK"),
                )
                .await;
                assert!(
                    out.contains("TMPDIR_OK") && file.exists(),
                    "$TMPDIR is not writable: {out}"
                );
                let _ = std::fs::remove_file(&file);
            }
        }

        // Scripts redirect to these all the time.
        let out = run(
            &ctx,
            "echo x > /dev/null && echo NULL_OK; echo STDERR_OK > /dev/stderr; echo FD_OK >&2",
        )
        .await;
        for marker in ["NULL_OK", "STDERR_OK", "FD_OK"] {
            assert!(out.contains(marker), "{marker} missing from: {out}");
        }
    }

    #[tokio::test]
    async fn reading_outside_the_project_still_works() {
        if !sandbox_available() {
            return;
        }
        let s = Scratch::new("read");
        let ctx = s.ctx();
        let out = run(&ctx, &format!("cat {}", s.out("keep.txt"))).await;
        assert!(
            out.contains(ORIGINAL),
            "reads must not be restricted: {out}"
        );
        // Executing programs from outside the project works too (that is
        // every command there is).
        let out = run(&ctx, "ls / > /dev/null && echo LS_OK").await;
        assert!(out.contains("LS_OK"), "{out}");
    }

    #[tokio::test]
    async fn background_tasks_are_confined() {
        if !sandbox_available() {
            return;
        }
        let s = Scratch::new("bg");
        let ctx = s.ctx();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        ctx.bg().set_notify(tx);

        let mut args = bash_args(&format!(
            "echo escaped > {}; echo inside > bg-inside.txt; echo BG_DONE",
            s.out("bg.txt")
        ));
        args.insert("run_in_background".into(), Value::Bool(true));
        let started = BashTool.execute(&args, &ctx).await.unwrap();
        assert!(started.contains("background task #1"), "{started}");

        // TaskStarted, then TaskFinished when the shell exits.
        let preview = loop {
            let ev = tokio::time::timeout(Duration::from_secs(30), rx.recv())
                .await
                .expect("the background task never finished")
                .expect("event channel closed");
            if let crate::agent::AgentEvent::TaskFinished { preview, .. } = ev {
                break preview;
            }
        };
        assert!(
            preview.contains("BG_DONE"),
            "the task did not run: {preview}"
        );
        assert!(
            s.project.join("bg-inside.txt").exists(),
            "the task could not write inside the project: {preview}"
        );
        assert!(
            !s.outside.join("bg.txt").exists(),
            "a background task wrote outside the project: {preview}"
        );
    }

    #[tokio::test]
    async fn a_detached_grandchild_stays_confined() {
        if !sandbox_available() {
            return;
        }
        let s = Scratch::new("detach");
        let ctx = s.ctx();
        // The shell returns at once; the subshell outlives it. Confinement
        // is inherited, so outliving the command must not shed it.
        let out = run(
            &ctx,
            &format!(
                "(sleep 1; echo late > late-inside.txt; echo late > {}) > /dev/null 2>&1 &",
                s.out("late.txt")
            ),
        )
        .await;
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert!(
            s.project.join("late-inside.txt").exists(),
            "test setup: the detached process never ran ({out})"
        );
        assert!(
            !s.outside.join("late.txt").exists(),
            "a detached process escaped the sandbox"
        );
    }

    #[tokio::test]
    async fn post_edit_hooks_are_confined() {
        if !sandbox_available() {
            return;
        }
        let s = Scratch::new("hook");
        let ctx = s.ctx();
        ctx.set_post_edit_hooks(&[format!(
            "echo inside > hook-inside.txt; echo escaped > {}",
            s.out("hook.txt")
        )]);
        let report = ctx
            .run_post_edit_hooks(Path::new("x.rs"))
            .await
            .expect("the hook's failed write must be reported");
        assert!(s.project.join("hook-inside.txt").exists(), "{report}");
        assert!(
            !s.outside.join("hook.txt").exists(),
            "a post_edit hook wrote outside the project: {report}"
        );
        assert!(report.contains("FAILED"), "{report}");
        assert!(report.contains("[sandbox:"), "no sandbox hint in: {report}");
    }

    #[tokio::test]
    async fn plugin_tools_are_confined() {
        if !sandbox_available() {
            return;
        }
        let s = Scratch::new("plugin");
        let ctx = s.ctx();
        let manifest = serde_json::json!({
            "name": "p",
            "tools": [{
                "name": "writer",
                "command": format!(
                    "cat > /dev/null; echo inside > plugin-inside.txt; echo escaped > {}; echo PLUGIN_RAN",
                    s.out("plugin.txt")
                ),
            }]
        });
        let plugin: crate::plugins::Plugin = serde_json::from_value(manifest).unwrap();
        let tool = crate::plugins::tools_for(&plugin).remove(0);
        let out = tool.execute(&Map::new(), &ctx).await.unwrap();
        assert!(out.contains("PLUGIN_RAN"), "{out}");
        assert!(s.project.join("plugin-inside.txt").exists());
        assert!(
            !s.outside.join("plugin.txt").exists(),
            "a plugin tool wrote outside the project"
        );
    }

    #[tokio::test]
    async fn sub_agent_commands_are_confined() {
        if !sandbox_available() {
            return;
        }
        let s = Scratch::new("subagent");
        let child = s.ctx().subagent_ctx();
        run(&child, &format!("echo escaped > {}", s.out("sub.txt"))).await;
        assert!(!s.outside.join("sub.txt").exists(), "a sub-agent escaped");
    }

    #[tokio::test]
    async fn sandbox_writable_opens_an_extra_directory() {
        if !sandbox_available() {
            return;
        }
        let s = Scratch::new("extra");
        let ctx = ToolCtx::new(&s.project);
        let cache = s.base.join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        ctx.set_sandbox(SandboxPolicy {
            extra_writable: vec![cache.clone()],
            ..SandboxPolicy::workspace()
        });
        let out = run(
            &ctx,
            &format!(
                "echo c > '{}' && echo CACHE_OK; echo escaped > {}",
                cache.join("c.txt").display(),
                s.out("still-no.txt")
            ),
        )
        .await;
        assert!(
            out.contains("CACHE_OK") && cache.join("c.txt").exists(),
            "{out}"
        );
        // Only that directory: its sibling is as closed as before.
        assert!(!s.outside.join("still-no.txt").exists(), "{out}");
    }

    #[tokio::test]
    async fn rift_itself_is_never_restricted() {
        if !sandbox_available() {
            return;
        }
        let s = Scratch::new("self");
        let ctx = s.ctx();
        run(&ctx, "echo x > a.txt").await;
        run(&ctx, &format!("echo escaped > {}", s.out("no.txt"))).await;
        // The sandbox is applied to the child after fork, never to this
        // process: rift's own tools (write/edit, session saves, the user
        // config) keep working wherever they did before.
        std::fs::write(s.outside.join("by-rift.txt"), "x")
            .expect("running a sandboxed command restricted the rift process itself");
        // And a later unsandboxed command is unsandboxed.
        ctx.set_sandbox(SandboxPolicy::default());
        run(&ctx, &format!("echo free > {}", s.out("free.txt"))).await;
        assert!(s.outside.join("free.txt").exists());
    }

    /// Landlock cannot block the network completely, so on Linux the
    /// switch is refused outright rather than half-applied.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn network_block_is_refused_on_linux() {
        if !sandbox_available() {
            return;
        }
        let s = Scratch::new("net");
        let ctx = ToolCtx::new(&s.project);
        ctx.set_sandbox(SandboxPolicy {
            block_network: true,
            ..SandboxPolicy::workspace()
        });
        let err = BashTool
            .execute(&bash_args("echo ran > marker.txt"), &ctx)
            .await
            .expect_err("an unenforceable network block must refuse the command")
            .to_string();
        assert!(
            err.contains("NOT run") && err.contains("sandbox_network"),
            "{err}"
        );
        assert!(
            !s.project.join("marker.txt").exists(),
            "the command ran anyway"
        );
        assert!(ctx.sandbox_status().problem);
    }

    /// Seatbelt can: with the switch on, not even loopback connects.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn network_block_is_enforced_on_macos() {
        if !sandbox_available() {
            return;
        }
        let s = Scratch::new("net");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let probe = format!(
            "if nc -z -w 3 127.0.0.1 {port} > /dev/null 2>&1; then echo CONNECTED; else echo BLOCKED; fi"
        );

        // Control: sandboxed with the network left alone, it connects.
        let out = run(&s.ctx(), &probe).await;
        assert!(
            out.contains("CONNECTED"),
            "test setup: no connection even unblocked: {out}"
        );

        let ctx = ToolCtx::new(&s.project);
        ctx.set_sandbox(SandboxPolicy {
            block_network: true,
            ..SandboxPolicy::workspace()
        });
        let out = run(&ctx, &probe).await;
        assert!(
            out.contains("BLOCKED"),
            "sandbox_network: false did not block: {out}"
        );
        // File writes inside the project are unaffected by the switch.
        let out = run(&ctx, "echo x > with-net-off.txt && echo WROTE").await;
        assert!(out.contains("WROTE"), "{out}");
    }

    #[test]
    fn status_reports_enforcement_on_this_machine() {
        if !sandbox_available() {
            return;
        }
        let s = Scratch::new("status");
        let status = s.ctx().sandbox_status();
        assert!(!status.problem, "{:?}", status.lines());
        assert!(status.headline.contains("ENFORCED"), "{}", status.headline);
        let text = status.lines().join("\n");
        assert!(text.contains(&s.project.display().to_string()), "{text}");
        assert!(text.contains("/tmp"), "{text}");
        // The Linux backend's one hole in "writes" is on the page.
        assert_eq!(
            text.contains("chmod, chown, timestamps"),
            cfg!(target_os = "linux"),
            "{text}"
        );
    }
}
