//! The `bash` tool: command execution, approval gating, background
//! tasks, output caps, and the built-in deny list.

use serde_json::json;

use super::*;

const BASH_MAX_OUTPUT: usize = 30_000;
const BASH_DEFAULT_TIMEOUT_SECS: u64 = 60;
const BASH_MAX_TIMEOUT_SECS: u64 = 300;
/// Default cap for commands that look like dev servers/watchers — they never
/// exit, so waiting the full default timeout just wastes the model's time.
pub(super) const SERVER_PROBE_SECS: u64 = 15;

/// Shell patterns refused regardless of configuration.
pub(super) const BASH_DENY_BUILTIN: &[&str] = &[
    "sudo",
    "sudo *",
    "rm -rf /",
    "rm -rf /*",
    "rm -fr /",
    "rm -fr /*",
    "shutdown*",
    "reboot*",
    "halt*",
    "poweroff*",
    "mkfs*",
    "dd if=*of=/dev/*",
    ":(){*",
    "chmod -R 777 /*",
    "chown -R * /",
];

/// The built-in shell deny list (for display, e.g. `/permissions`).
pub fn builtin_bash_deny() -> &'static [&'static str] {
    BASH_DENY_BUILTIN
}

// ---------------------------------------------------------------- bash

/// Substitute a command into the sandbox wrapper template: `{cmd}` gets the
/// command (single-quote-escaped so `sh -c '{cmd}'` forms survive quotes in
/// the command), `{cwd}` the working directory.
pub(super) fn wrap_sandbox(template: &str, command: &str, cwd: &Path) -> String {
    let escaped = command.replace('\'', "'\\''");
    template
        .replace("{cmd}", &escaped)
        .replace("{cwd}", &cwd.display().to_string())
}

/// Build a shell invocation for the host platform. On Windows commands run
/// through `cmd.exe /C` (honoring %COMSPEC%); everywhere else through `sh -c`.
/// This is what lets the bash tool behave the same on macOS, Linux and Windows
/// instead of failing to spawn `sh` on Windows.
pub(super) fn shell_command(command: &str) -> tokio::process::Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let shell = std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_string());
        let mut cmd = std::process::Command::new(shell);
        // Rust's default argument quoting targets the MSVCRT parser, but
        // cmd.exe uses its own rules and mangles embedded double quotes —
        // a `python -c "import x"` argument came out as a broken `"import`
        // and the command failed. Build the command line ourselves with
        // `raw_arg` and use `/S`, which tells cmd to strip exactly the outer
        // quote pair and run everything between them untouched. That keeps
        // any quoting inside `command` intact for any command shape.
        cmd.raw_arg(format!("/S /C \"{command}\""));
        tokio::process::Command::from(cmd)
    }
    #[cfg(not(windows))]
    {
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c").arg(command);
        cmd
    }
}

/// Error context for a failed shell spawn. With the built-in sandbox on,
/// a failure can be the sandbox itself refusing to apply — say that the
/// command did not run, so it is not mistaken for a missing `sh`.
fn spawn_context(confined: bool) -> &'static str {
    if confined {
        "spawning the sandboxed shell (the command was NOT run)"
    } else {
        "spawning shell"
    }
}

pub(super) struct BashTool;

#[async_trait]
impl Tool for BashTool {
    fn name(&self) -> &str {
        "bash"
    }
    fn description(&self) -> &str {
        "Run a shell command in the working directory and return its output and exit code. \
         Set run_in_background=true for long jobs (big builds, full test suites, dev servers): \
         the command keeps running while you continue working, you get a task id back \
         immediately, a [task notification] arrives when it finishes, and the task tool shows \
         its output any time. Foreground servers/watchers (npm run dev, vite, …) are auto-killed \
         after a short probe — run those in the background instead."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "required": ["command"],
            "properties": {
                "command": {"type": "string", "description": "Shell command to run"},
                "timeout_secs": {"type": "integer", "description": "Timeout in seconds (default 60, max 300); ignored with run_in_background"},
                "run_in_background": {"type": "boolean", "description": "true = don't wait: run concurrently as a background task and return its id immediately"}
            }
        })
    }
    async fn execute(&self, args: &Map<String, Value>, ctx: &ToolCtx) -> Result<String> {
        let command = req_str(args, "command")?;
        if ctx.bash_denied(command) {
            bail!("command blocked by permission policy: {command}");
        }
        ctx.check_bash_approval(command).await?;
        if args
            .get("run_in_background")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            return bash_background(command, ctx);
        }
        let explicit_timeout = opt_u64(args, "timeout_secs");
        let server_like = looks_like_server_command(command);
        let mut timeout = explicit_timeout
            .unwrap_or(BASH_DEFAULT_TIMEOUT_SECS)
            .min(BASH_MAX_TIMEOUT_SECS);
        if server_like && explicit_timeout.is_none() {
            timeout = timeout.min(SERVER_PROBE_SECS);
        }

        // Deny list and approval saw the RAW command; execution routes
        // through the sandbox wrapper when one is configured, or runs
        // confined by the built-in sandbox when that is on (and is refused
        // here, before anything spawns, when it cannot be enforced).
        let (mut cmd, confined) = ctx.bash_command(command)?;
        cmd.current_dir(&ctx.cwd)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        // Own process group so a timeout can kill the whole tree
        // (shell → npm → node → vite), not just the shell. On Windows the
        // equivalent tree-kill is `taskkill /T` in the timeout branch below.
        #[cfg(unix)]
        cmd.process_group(0);

        let mut child = cmd.spawn().context(spawn_context(confined))?;
        let pid = child.id();

        // Read pipes concurrently so output survives a timeout kill.
        let mut stdout_pipe = child.stdout.take();
        let mut stderr_pipe = child.stderr.take();
        let out_task = tokio::spawn(async move {
            let mut buf = Vec::new();
            if let Some(p) = stdout_pipe.as_mut() {
                use tokio::io::AsyncReadExt;
                let _ = p.read_to_end(&mut buf).await;
            }
            buf
        });
        let err_task = tokio::spawn(async move {
            let mut buf = Vec::new();
            if let Some(p) = stderr_pipe.as_mut() {
                use tokio::io::AsyncReadExt;
                let _ = p.read_to_end(&mut buf).await;
            }
            buf
        });

        let status = match tokio::time::timeout(Duration::from_secs(timeout), child.wait()).await {
            Ok(s) => Some(s?),
            Err(_) => {
                // Kill the whole process tree, not just the shell wrapper: on
                // Unix via the negative-pid process group, on Windows via
                // `taskkill /T` which walks and terminates child processes.
                if let Some(pid) = pid {
                    #[cfg(unix)]
                    {
                        let _ = tokio::process::Command::new("sh")
                            .arg("-c")
                            .arg(format!("kill -9 -{pid} 2>/dev/null"))
                            .output()
                            .await;
                    }
                    #[cfg(windows)]
                    {
                        let pid_str = pid.to_string();
                        let _ = tokio::process::Command::new("taskkill")
                            .args(["/F", "/T", "/PID", pid_str.as_str()])
                            .output()
                            .await;
                    }
                }
                let _ = child.start_kill();
                let _ = child.wait().await;
                None
            }
        };
        let stdout_bytes = out_task.await.unwrap_or_default();
        let stderr_bytes = err_task.await.unwrap_or_default();

        let mut text = String::new();
        // Strip ANSI color/control sequences (npm, cargo, git…): they corrupt
        // the TUI if rendered and waste the model's tokens either way.
        let stdout = strip_ansi(&String::from_utf8_lossy(&stdout_bytes));
        let stderr = strip_ansi(&String::from_utf8_lossy(&stderr_bytes));
        if !stdout.trim().is_empty() {
            text.push_str(stdout.trim_end());
        }
        if !stderr.trim().is_empty() {
            if !text.is_empty() {
                text.push_str("\n--- stderr ---\n");
            }
            text.push_str(stderr.trim_end());
        }
        if text.is_empty() {
            text = "(no output)".into();
        }
        let mut text = truncate_middle(&text, BASH_MAX_OUTPUT);
        match status {
            Some(s) if !s.success() => {
                text.push_str(&format!("\n[exit code: {}]", s.code().unwrap_or(-1)));
                if confined {
                    if let Some(hint) = crate::sandbox::denial_hint(&text, &ctx.cwd) {
                        text.push_str(&format!("\n{hint}"));
                    }
                }
            }
            None if server_like => {
                text.push_str(&format!(
                    "\n[process killed after {timeout}s — this looks like a dev server/watcher that never exits. \
                     If the output above shows it started (e.g. 'ready', 'listening', a local URL), treat that as \
                     SUCCESS and do NOT run it again. Verify code changes with a build or test command instead.]"
                ));
            }
            None => {
                text.push_str(&format!(
                    "\n[process killed after {timeout}s timeout — the output above is everything it printed. \
                     If this is a server/watcher that runs forever, don't re-run it; verify with a build or test \
                     command. If it's genuinely slow, retry with a larger timeout_secs (max {BASH_MAX_TIMEOUT_SECS}).]"
                ));
            }
            Some(_) => {}
        }
        Ok(text)
    }
}

/// The bash tool's background mode: spawn the command as a session-wide
/// background task and return immediately. Output accumulates in the task
/// registry; completion notifies the frontend (which turns it into a
/// [task notification] for the model). Tasks die with the rift process —
/// no orphans survive an exit.
fn bash_background(command: &str, ctx: &ToolCtx) -> Result<String> {
    // Same routing as the foreground path: wrapper, built-in sandbox, or
    // direct — a background task is confined exactly like a foreground one.
    let (mut cmd, confined) = ctx.bash_command(command)?;
    cmd.current_dir(&ctx.cwd)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);

    let mut child = cmd.spawn().context(spawn_context(confined))?;
    let pid = child.id();
    let (id, cancel) = ctx
        .bg()
        .register(crate::tasks::TaskKind::Shell, command, pid)?;

    let reg = ctx.bg().clone();
    // Interactive input: lines sent via the task tool (or /tasks send) are
    // written to the process's stdin, so REPLs and y/n prompts stay usable.
    if let Some(mut stdin) = child.stdin.take() {
        let (in_tx, mut in_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        reg.set_input(id, in_tx);
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            while let Some(line) = in_rx.recv().await {
                if stdin
                    .write_all(format!("{line}\n").as_bytes())
                    .await
                    .is_err()
                {
                    break;
                }
                let _ = stdin.flush().await;
            }
        });
    }
    let out_task = tokio::spawn(pump(child.stdout.take(), reg.clone(), id));
    let err_task = tokio::spawn(pump(child.stderr.take(), reg.clone(), id));
    tokio::spawn(async move {
        let status = tokio::select! {
            biased;
            // Killed via the task tool: the registry already tree-killed the
            // pid, so the pipes close and the readers drain what's left.
            _ = cancel.cancelled() => None,
            s = child.wait() => s.ok(),
        };
        let _ = out_task.await;
        let _ = err_task.await;
        reg.finish(id, status.and_then(|s| s.code()).or(Some(-1)));
    });

    Ok(format!(
        "started background task #{id}{}: {command}\n\
         It keeps running while you continue — do other work or end your turn; a [task \
         notification] arrives when it completes. Poll status/output any time with the task \
         tool (id={id}).",
        pid.map(|p| format!(" (pid {p})")).unwrap_or_default()
    ))
}

/// Stream one pipe of a background command into its task output buffer.
async fn pump<R: tokio::io::AsyncRead + Unpin>(
    pipe: Option<R>,
    reg: crate::tasks::BgTasks,
    id: u64,
) {
    use tokio::io::AsyncReadExt;
    let Some(mut p) = pipe else { return };
    let mut buf = [0u8; 8192];
    loop {
        match p.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => reg.append_output(id, &String::from_utf8_lossy(&buf[..n])),
        }
    }
}

/// Commands that start a long-running server or watcher — they never exit,
/// so the default timeout only delays the inevitable.
pub(super) fn looks_like_server_command(cmd: &str) -> bool {
    let c = cmd.to_lowercase();
    if c.contains("build") {
        return false;
    }
    const PHRASES: &[&str] = &[
        "npm run dev",
        "npm start",
        "npm run start",
        "npm run serve",
        "yarn dev",
        "yarn start",
        "pnpm dev",
        "pnpm run dev",
        "pnpm start",
        "bun dev",
        "bun run dev",
        "next dev",
        "nuxt dev",
        "astro dev",
        "webpack serve",
        "webpack-dev-server",
        "flask run",
        "rails server",
        "rails s ",
        "python -m http.server",
        "python3 -m http.server",
        "tail -f",
        "--watch",
        "http-server",
        "live-server",
        "nodemon",
        "uvicorn",
        "gunicorn",
        "cargo run --bin server",
        "cargo watch",
    ];
    if PHRASES.iter().any(|p| c.contains(p)) {
        return true;
    }
    // Bare binaries that are servers (token match avoids "vitest" etc.)
    c.split_whitespace().any(|w| {
        let w = w.rsplit('/').next().unwrap_or(w);
        matches!(w, "vite" | "serve")
    })
}
