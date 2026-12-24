# Rift

[![License: MITNC-1.0](https://img.shields.io/badge/License-MITNC--1.0-red.svg)](LICENSE)

A fast, flicker-free terminal coding agent built in Rust for **local models** — Ollama's native API and OpenAI-compatible servers (vLLM, LM Studio, llama.cpp) are first-class targets, cloud providers (Anthropic, OpenAI, OpenRouter) optional — no Node, no Python, one ~14MB binary.

![rift demo — fixing a bug, applying the diff, and verifying it in one turn](docs/assets/demo.gif)

**Benchmarked vs opencode** on a 50-task suite (same model, same Ollama server, wire-measured tokens): **more tasks solved (44 vs 42), 57% fewer prompt tokens, 3.4× faster** — see [docs/BENCHMARKS.md](docs/BENCHMARKS.md).

**Model matrix** (July 2026, v0.7.1): the same 50-task suite across three local models — **ornith:35b 50/50 and qwen3.6:35b 50/50** at ~520k prompt tokens each, gemma4:26b 40/50 — with per-turn traces and failure counters recorded for every run. The traces pinpointed gemma's chat-only failure mode and produced the first per-model prompt target ([details](docs/BENCHMARKS.md)).

![rift vs opencode — 50-task suite](docs/assets/benchmark-50.svg)

**150-run suite on deepseek-v4-flash-dspark** (July 2026, 50 tasks × 3 runs, same suite on a vLLM server): **150/150 solved vs opencode's 149/150, 57% fewer prompt tokens, 12.7× faster wall time**.

![rift vs opencode — 150-run suite on deepseek-v4-flash-dspark](docs/assets/benchmark-150-deepseek.svg)

Rift is a ground-up Rust answer to opencode/Crush-style agents, designed around the three failure modes that plague them with local models:

1. **Broken scrolling/streaming UX** → pre-wrapped line buffer with bottom-anchored scrolling; streaming never fights your scroll position.
2. **Context blowout** → explicit `num_ctx` on every request, silent-truncation detection via `prompt_eval_count`, token-capped tool outputs, two-stage compaction (old tool outputs pruned first, then LLM history summarization) driven by a continuously calibrated token estimator.
3. **Local tool-calling fragility** → native `/api/chat` protocol (not the OpenAI-compat shim), textual-tool-call recovery, hallucinated-tool-name aliasing, error-as-tool-result self-correction, doom-loop guard.

Plus **WarpDrive**: parallel agent exploration in isolated git worktrees with side-by-side diff merge.

## Roadmap

![rift roadmap](docs/assets/roadmap.svg)

Full details and rationale in [docs/ROADMAP.md](docs/ROADMAP.md).

## Install

**Homebrew** (macOS / Linux):

```sh
brew tap exYze/tap && brew install rift
```

(Newer Homebrew asks once to trust third-party taps: `brew trust exyze/tap`.)

**macOS / Linux** (one line, no dependencies):

```sh
curl -fsSL https://raw.githubusercontent.com/exYze/rift/master/install.sh | sh
```

**Windows** (PowerShell — downloads, verifies the checksum, and adds to PATH):

```powershell
irm https://raw.githubusercontent.com/exYze/rift/master/install.ps1 | iex
```

**Windows via scoop** (installs straight from the manifest, auto-updates):

```powershell
scoop install https://raw.githubusercontent.com/exYze/rift/master/packaging/scoop/rift.json
```

**From source** (any platform with Rust):

```sh
cargo install --git https://github.com/exYze/rift rift-tui
```

Pre-built binaries: macOS (Apple Silicon + Intel), Linux (x64 + arm64, fully static — no glibc requirements), Windows x64. All on the [releases page](https://github.com/exYze/rift/releases) with SHA-256 checksums.

## Updating

```sh
rift update        # or /update inside the TUI
```

rift checks for new releases on startup (at most once per 24h, cached, silent when offline) and shows a one-line notice when one exists. Set `RIFT_NO_UPDATE_CHECK=1` to disable the check entirely — no other network calls are ever made except to your own Ollama server.

## VS Code extension

[`vscode/`](vscode/) packages rift for VS Code: a sidebar chat backed by
`rift --serve` — streamed thinking, boxed tool activity, a red/green diff
card for every applied edit, inline diff review, session resume and a
past-chats picker — plus the full TUI in the integrated terminal and editor
glue (launch keybindings, a status-bar button, right-click "Add
File/Selection to Prompt").

![rift VS Code chat — streamed thinking, boxed tool activity, and a red/green diff card for the applied fix](docs/assets/vscode.gif)

See [vscode/README.md](vscode/README.md) for install and settings.

Building your own integration (anything that can spawn a process)?
`rift --serve` speaks a versioned line-JSON protocol —
[docs/SERVE.md](docs/SERVE.md) is the contract, and
`scripts/serve_client.py` is a minimal reference client. Editors that
already speak ACP need no integration at all — see the next section.

## Zed, JetBrains and other ACP editors

`rift acp` runs rift as an [Agent Client Protocol](https://agentclientprotocol.com)
agent on stdio, so any editor with ACP support drives it with no
rift-specific extension: streamed replies and thinking, tool activity,
diffs to review before they are written, approval prompts, plans,
cancellation and saved sessions — under the same permission rules as the
terminal. In Zed, add it as a custom agent in your settings:

```json
{
  "agent_servers": {
    "rift": { "type": "custom", "command": "rift", "args": ["acp"], "env": {} }
  }
}
```

JetBrains setup, what is and isn't implemented, and troubleshooting are in
[docs/ACP.md](docs/ACP.md). ACP mode is new: it has a conformance suite
and was checked against the protocol's published schema, but has not yet
been tried in each editor — reports welcome.

## Desktop app

[`desktop/`](desktop/) is a native desktop shell for rift — tabs (one
conversation per tab, each its own `rift --serve` process), a sessions
sidebar, inline per-hunk diff review, live model switching, @file mentions —
built with Tauri 2 over the OS webview: no Electron, no Node runtime, no
bundler, same small-binary philosophy as the CLI. See
[desktop/README.md](desktop/README.md) for build instructions; installers
come from the `desktop-build` workflow.

How rift compares to opencode (CLI, TUI, and desktop) — where it's ahead,
at parity, and what's deliberately out of scope — is tracked in
[docs/PARITY.md](docs/PARITY.md).

## GitHub integration

```sh
cd your-repo && rift github install
```

writes a single self-hosted Actions workflow: maintainers comment `/rift <task>`
on an issue or PR, a runner you control works the task headless against your
own model server (`RIFT_HOST` secret), and the result comes back as a
`rift/issue-<n>` PR plus a comment. No hosted app, no third-party service —
the workflow is short, commented YAML you audit and commit yourself, gated so
only commenters with write access can trigger it. Setup and security notes:
[docs/GITHUB.md](docs/GITHUB.md).

## Plugins

A plugin is a directory with a `plugin.json`, discovered from
`.rift/plugins/` (project) and `~/.config/rift/plugins/` (user):

```json
{
  "name": "standup",
  "commands": [
    {"name": "standup", "description": "summarize recent work",
     "prompt": "Summarize the git log since yesterday. Focus: {args}"}
  ],
  "tools": [
    {"name": "ticket_lookup", "description": "Look up a ticket by id",
     "command": "python3 lookup.py",
     "parameters": {"type": "object", "properties": {"id": {"type": "string"}}}}
  ],
  "hooks": {"post_edit": ["cargo check -q"]}
}
```

Commands surface like skills (`/skill:standup focus on the parser` — also
completable in the VS Code chat); tools run a subprocess with the call's
arguments as JSON on stdin; plugins can also ship `themes/<name>.json`
color themes and (user-level only) `prompts/<family>.md` prompt targets.
Anything from a *project* plugin that executes commands — tools, hooks —
gets a one-time trust prompt at startup, keyed to the exact manifest.

## LSP diagnostics

After every successful `write`/`edit`, rift asks the file's language server
for diagnostics and appends errors/warnings to the tool result (capped at 10
lines) — the model sees a broken edit immediately, in the same turn, without
spending a compile cycle on it. Servers spawn lazily on the first edit of a
matching file and only if their binary is on PATH: `rust-analyzer` (rs),
`pyright-langserver` or `pylsp` (py), `typescript-language-server`
(ts/tsx/js/jsx), `gopls` (go), `clangd` (c/cc/cpp/h/hpp). No server, slow
server, dead server — the edit result is simply unchanged; diagnostics are a
bonus, never an error. `/lsp` shows detected languages and server status.

```json
{"lsp": false}
{"lsp": {"rust": {"disabled": true}, "zig": {"command": ["zls"]}}}
```

`false` disables the whole thing; a map disables or overrides per language
(built-in names, or a file extension for languages rift doesn't know).
Server commands load from the user config only — a project `.rift.json` may
only set `"lsp": false`.

## Snapshots

`/undo` and `/rewind` put back everything a turn changed — files a `bash`
command modified, deleted or created, not only what the write/edit tools
touched. When a turn starts (and again when it ends, if it ran a tool) rift
records the working tree in a shadow git repository of its own under
`~/.local/share/rift/snapshots/`. Your repository is not involved: nothing is
written to the project's `.git`, and your index, HEAD, refs, stash, hooks and
git config play no part. A snapshot is two short git calls (about 60 ms on
this repository); the one at the start of a turn runs alongside the model's
first reply, and a project's very first snapshot, which hashes every file,
is built in the background at startup.

- **On by default** when the working directory is inside a git repository
  and `git` is installed. Wherever there is no snapshot — git missing,
  snapshots off, a turn whose snapshot failed or was not ready when its
  first tool call came (a turn waits at most 3 seconds for one) — `/undo`
  and `/rewind` fall back to the write/edit journal, and their output says
  which of the two did the restoring.
- **Ignore rules apply** (`.gitignore`, `.git/info/exclude`, your global
  excludes file): `target/`, `node_modules/` and the like are never copied
  and never touched by a restore. Files your repository tracks in spite of
  an ignore rule are covered. `.rift/`, other version-control directories
  (`.hg/`, `.svn/`, `.jj/`, `.sl/`) and the contents of nested repositories
  and submodules are left out.
- **Only what the rewound turns changed is restored** — each path goes back
  to how it was when the first of those turns started. Edits you made by
  hand between turns stay. A file is deleted only if a rewound turn created
  it, and a restore that would have to destroy something no snapshot holds
  (an ignored file that took a deleted file's name, say) leaves that path
  alone and reports it.
- **Byte-exact**: no line-ending, encoding or filter conversion, whatever
  your git config or `.gitattributes` asks for.
- **A way back**: every restore first snapshots the state it replaces and
  prints the id — `git --git-dir <store> show <id>:<file>` reads a file out
  of it.
- **Bounded**: a project with more than 50,000 files or 1 GB outside its
  ignore rules is not snapshotted, and a snapshot that overruns its time
  budget turns the feature off for the session — one note either way.
  Unreferenced snapshot data is pruned after 14 days, a project's store is
  capped at 2 GB, and the stores of projects not opened for 30 days are
  removed.

One limit follows from how this works: a snapshot sees the tree, not who
changed it. Whatever else writes to the project *while a turn is running* —
your editor, a file watcher, a second rift session — is recorded as part of
that turn and goes back with it. Changes made while no turn runs (by hand,
by a background task that outlives its turn) belong to no turn and are never
reverted. Empty directories are not recorded, and symlinks and the read-only
attribute are not reproduced on Windows.

```json
{"snapshots": false}
```

`false` turns snapshots off; `true` also enables them in a directory that
is not a git repository (the working directory becomes the root — a home
directory or a filesystem root is refused).

This is a user-config setting. A project `.rift.json` may turn snapshots on
where your user config says nothing, never off, and it never overrides your
own setting: a cloned repo cannot remove the way back from what a turn does.

## Usage

```sh
# TUI — host/model come from your config (see Config below), or pass them explicitly
rift

# ...or override per run
rift --host http://localhost:11434 --model gemma4:26b

# Headless one-shot
rift --prompt "Fix the failing test in src/lib.rs"
```

```sh
# WarpDrive: race models on a task in isolated git worktrees, then merge the winner
rift swarm "Refactor the auth middleware" --models gemma4:26b,anthropic/claude-sonnet-5
rift swarm "Fix the failing test" --models gemma4:26b,qwen3.6:35b --judge ornith:35b
# ...or referee with a System One model: the winner comes back typed, with a confidence
rift swarm "Fix the failing test" --models gemma4:26b,qwen3.6:35b --judge jev
rift merge 0-gemma4-26b --cleanup
```

Env vars: `RIFT_HOST`, `RIFT_MODEL`. Flags: `--num-ctx` (default 32768), `--max-iterations`, `-c/--continue` (resume last session), `--trace <file>` (append one JSON line per turn — tokens, tool calls, failure counters — for offline analysis; also `RIFT_TRACE`).

## Slash commands (inside the TUI)

| command | what it does |
|---|---|
| `/model [name]` | interactive model picker (↑↓/Enter), or switch directly by name — lists the current server's live model list, plus configured roles (only when their model is actually served by a reachable server) |
| `/clear` | wipe the conversation |
| `/config [edit]` | show or edit `.rift.json` in `$EDITOR` (permissions hot-reload) |
| `/approve [on\|off]` | toggle approval mode without touching the config |
| `/yolo [off]` | YOLO mode: stop asking before write/edit/bash (the deny list still applies); `/yolo off` restores prompts. When prompts are on, choosing "always allow '<pattern>'" saves the pattern to your user config so that command family never asks again |
| `/copy [all\|log]` | copy the last reply, whole transcript, or activity log to the clipboard. For part of a pane, **drag the mouse across it** — either pane, transcript or activity/diff — and the selection is copied on release (code-block gutters are stripped, so pasted code stays pasteable); Esc clears the highlight. The panes sit side by side, so the terminal's own selection would splice both columns of every row together — `Ctrl+T` hands selection back to it anyway when you want that |
| `/compact` | force history compaction now |
| `/tokens` | context budget, usage estimate, estimator calibration — the status bar also shows a live `ctx 42% 13k/32k` gauge (green/amber/red as the window fills), refreshed after every turn, command, and compaction |
| `/sessions [n]` | interactive session picker, or resume the nth directly |
| `/skills` · `/skill:<name> [task]` | list packaged skills, or run one |
| `/skills new [--global] <desc>` · `/mcp new [--global] <desc>` | the agent builds its own extensions: writes a skill file, or writes + self-tests a local MCP server and registers it (trust-gated). Default is project-scoped (`.rift/`, this repo only); `--global` installs user-wide (`~/.config/rift/`, every project) — `/restart` loads them |
| `/mcp add [--global] <name> <command\|url> [args…]` | connect an existing MCP server — stdio (`/mcp add fetch uvx mcp-server-fetch`) or **remote streamable-HTTP** (`/mcp add docs https://host/mcp`) — verified, registered live (no restart), and persisted to the project `.rift.json` or user config. Remote entries take `"headers"` in the config for auth tokens |
| `/goal <condition>` | keep working until the model verifies the goal is met — turns auto-continue (up to 25) until a verified `GOAL MET`; `/goal clear` or Esc stops, bare `/goal` shows status |
| `/loop [30s\|5m\|2h] <prompt or /command>` | re-run a prompt on an interval (or back-to-back without one); `/loop stop` or Esc ends it |
| `/tasks [send <id> <text>\|eof <id>\|kill <id>]` | background tasks (shells + sub-agents): the model starts them with `bash run_in_background=true` or `agent background=true`; they keep running while you chat, the status bar shows the count, and a `[task notification]` turn reports each result back to the model. Tasks are **interactive**: `send` writes a line to a task's stdin (answer REPLs/prompts — the model does the same via its `task` tool), `eof` closes it |
| `/paste` | attach a clipboard image to your next message (vision models) — copy a screenshot, `/paste`, type your question. **`Ctrl+V` or a right-click** does the same thing without the command, and pastes clipboard *text* into the input box too |
| `/btw <question>` | quick side question (Claude Code-style): it sees the whole conversation but has no tools, the exchange never enters the main history, and it works even while the agent is mid-turn — ask asides (related or not) without polluting context; `/btw clear` resets the side thread |
| `/bg <task>` | launch a background sub-agent yourself — full tool set, its own context (it sees none of the conversation, so spell the task out), runs while you keep chatting or while the agent is mid-turn. Its report shows in the transcript when it finishes, and the model gets a short `[task notification]` so it knows the result; `/tasks` shows progress |
| *typing mid-turn* | Enter while the agent works **queues** the message (the status bar shows `N queued`). It reaches the model at the next tool-call boundary — after the running tool returns, so the turn can change course without being cancelled — or as the next turn if the model finishes first. Esc cancels the turn and puts queued text back in the input box |
| `/plan [clear]` | the agent's task checklist (also pinned live in the activity pane) |
| `/tools` · `/mcp` · `/permissions` | what the model can call, MCP server status, permission rules + approval state. `/permissions add\|remove <allow\|ask\|deny> <Tool(pattern)>` edits the rules live — `Bash(git push *)`, `Edit(src/**)`, `Read(~/.ssh/**)` |
| `/swarm <task> [--models a,b] [--judge m] [--explore]` | WarpDrive race without leaving the chat — models may span providers; the optional judge scores the diffs and recommends a winner. `--judge jev` (or `typesafe/jev-latest`) referees with a TypeSafe System One model instead: only candidates that actually changed something are offered as options, so the pick is always a real candidate, and it arrives with a calibrated confidence |
| `/merge <name> [--cleanup]` | apply a swarm candidate's patch |
| `/undo` | revert the last turn's file changes — everything the turn changed, `bash`-made changes included, when [snapshots](#snapshots) are on; otherwise its write/edit changes |
| `/rewind [n]` | checkpoint restore: rewind n turns (default 1) — files AND the conversation roll back together (up to 20 turns). With [snapshots](#snapshots) that is every file those turns modified, deleted or created, whichever tool did it; without, the write/edit changes |
| `/remember [fact]` | save a durable fact to project memory (`.rift/memory.md`, loaded into the system prompt every session); bare shows the memory. The model saves its own learnings with its `remember` tool |
| `/search [url\|off]` | show or set the SearXNG endpoint powering the model's `web_search` tool (probed before adoption, persisted to the user config; also `"search_url"` in JSON) |
| `/deep-research <question>` | research workflow: fan out `web_search` queries across angles, delegate source-reading to concurrent sub-agents (`fetch` + verbatim quotes), cross-check claims across sources, and synthesize a cited markdown report with a numbered source list |
| `/fork` | open a second rift window continuing a COPY of this conversation — both windows keep their own history from there |
| `/diff` | colored git diff of the working tree |
| `/init` | generate a RIFT.md project guide for agents |
| `/restart` | relaunch rift and resume this session — pick up a fresh `/update` without losing your chat |
| `/host [url]` | show or switch the model server — the type is auto-detected by probing (native Ollama, or OpenAI-compatible for vLLM/LM Studio/llama.cpp URLs like `http://host:8000/v1`); bare `/model` switches then resolve against it with the right protocol. Keyed endpoints belong in `providers` |
| `/think [on\|off\|auto\|<level>]` | thinking mode and reasoning effort. Levels `minimal`/`low`/`medium`/`high`/`xhigh`/`max` (a level implies thinking on) map to each provider's own syntax — Ollama's graded `think`, OpenAI/DeepSeek `reasoning_effort` + `thinking` toggle, Anthropic-format `output_config.effort`. Servers with fewer grades map between them (DeepSeek: low/medium→high, xhigh→max); servers that reject the params get one clean retry without them. Also `--effort <level>` / `"effort"` in config |
| `/export` | save the transcript as markdown |
| `/share` | export the transcript as one **self-contained HTML page** — inline CSS, no scripts, no external assets; user/assistant bubbles, thinking and tool calls as collapsible sections, nothing truncated. Written as `rift-share-<timestamp>.html`; with the `gh` CLI on PATH it prints the `gh gist create` one-liner (never auto-uploads) |
| `/theme [name]` | browse (interactive picker) or switch the color theme. 13 built-in: `dark`, `light`, `mono` (terminal-native) plus 10 truecolor palettes with their own text/background/border colors — `dracula`, `nord`, `gruvbox`, `solarized-dark`, `solarized-light`, `tokyo-night`, `catppuccin`, `rose-pine`, `matrix`, `synthwave`. Persist with `"theme": "<name>"` in config |

## Config (`.rift.json` in the project, or `~/.config/rift/config.json`)

```json
{
  "host": "http://localhost:11434",
  "model": "gemma4:26b",
  "providers": {
    "openrouter": {
      "base_url": "https://openrouter.ai/api/v1",
      "api_key_env": "OPENROUTER_API_KEY"
    }
  },
  "mcp": {
    "fetch": {"command": "uvx", "args": ["mcp-server-fetch"]}
  },
  "models": {
    "smart": "vllm/deepseek-ai/DeepSeek-V4-Flash",
    "fast": "gemma4:26b"
  },
  "permissions": {
    "allow": ["Bash(git status *)", "Bash(cargo *)", "Edit(src/**)"],
    "ask": ["Bash(git push *)"],
    "deny": ["Read(~/.ssh/**)", "Bash(docker push *)"]
  }
}
```

The optional `models` map names **model roles** for multi-model workflows: the agent tool accepts `model: "<role>"` (or any full model string) per delegated task, so one session can research/spec/review on a strong model and implement on a cheap one — e.g. ask the session model to plan, then have it delegate implementation tasks with `model: "fast"` and review the reports itself. The system prompt advertises configured roles to the model automatically, `/model`'s picker lists them first, and with no `models` map everything behaves exactly as a single-model setup.

Permissions work like Claude Code's: interactive sessions **ask before `write`/`edit`/`bash` by default**, and each bash prompt offers *allow once* / *always allow `<pattern>`* (persisted to your user config — those commands never prompt again) / *allow all bash this session* / *deny*. Write/edit approval prompts show a **diff-colored preview of the pending change** and offer a persistent *always allow `Edit(<dir>/**)`* grant scoped to the file's work area. `"approve": false` in the user config or `/yolo` turns prompting off; a project `.rift.json` can only tighten (add deny/ask rules, force approval on — its allow rules are ignored).

### Granular permission rules

Three lists of `Tool(pattern)` rules with precedence **deny > ask > allow > the approval mode**:

- **`deny`** — refused outright, even in YOLO mode, even headless: `Read(~/.ssh/**)` blocks the read-side tools (read/ls/grep/glob/outline — grep and glob skip denied files *inside* their walks), `Edit(prod/**)` blocks file mutations, `Bash(git push --force *)` blocks command families, `Fetch(*://*.internal/*)` blocks URLs.
- **`ask`** — always prompts while approval mode is on, even where a broad `allow` rule would cover it (`Bash(git push *)`). In a run with no interactive user, an ask rule denies. YOLO/auto-approve is all-or-nothing and suppresses these too — put anything that must hold regardless of mode in `deny`.
- **`allow`** — skips the approval prompt when approval mode is on. User config only; grown automatically by the "always allow" choices on prompts.

A bare tool name (`Fetch`) matches every use. `Edit(...)` covers both the edit and write tools; `Read(...)` covers every file-reading tool; `Write(...)` scopes to just writes. Path patterns match relative and absolute paths (`*` stays in one directory, `**` crosses, `~/` expands); bash patterns are flat globs matched against every chained segment — `git status && curl evil` still prompts when only `git status` is allowed. Manage them with `/permissions add|remove <allow|ask|deny> <rule>` or in the config (hot-reloads via `/config edit`). The legacy `bash_allow`/`bash_deny` glob lists still load, folded in as `Bash(...)` rules. The built-in deny list (sudo, rm -rf /, …) is always enforced. Deny and ask path rules also cover the copies of your files inside rift's own worktrees (`.rift/worktrees/<name>/`, where `/swarm` candidates run): `Read(secrets/**)` blocks `.rift/worktrees/<name>/secrets/` from the main session, and blocks the main tree's `secrets/` for an agent working inside a worktree. Allow rules are not extended this way.

### Built-in sandbox

`"permissions": {"sandbox": "workspace"}` confines the commands rift runs with the operating system's own sandbox: they can **read** everything they could before, but **create, change or delete files** only inside the project (the directory rift was started in), the temp directories (`/tmp`, `/var/tmp`, `$TMPDIR`; `/dev/shm` on Linux) and the usual device nodes. A model that runs `rm -rf ~/Documents` or appends to `~/.bashrc` is refused by the kernel, in YOLO mode and headless runs too. It is **off by default** — nothing changes until you set it.

| | |
|---|---|
| **Linux** | [Landlock](https://docs.kernel.org/userspace-api/landlock.html), applied to the child process only (rift itself is never restricted). Needs kernel 6.2+ with Landlock enabled (ABI 3, the first that can also deny truncation); no root, no extra packages, works in the static musl builds. |
| **macOS** | `/usr/bin/sandbox-exec` with a generated Seatbelt profile. |
| **Windows** | Not supported — use the [sandbox wrapper](#sandbox-wrapper) below with WSL or Docker. |

- **It fails closed.** If the sandbox is on and cannot be enforced — Windows, a kernel without Landlock, a container that filters the Landlock syscalls — the command is **not run** and the model gets a tool error saying why. rift never falls back to running it unsandboxed.
- **What is confined:** the `bash` tool (foreground and `run_in_background`), `post_edit` hooks and plugin subprocess tools — in the session, its sub-agents and `/swarm` candidates (each confined to its own worktree).
- **`"sandbox_network": false`** additionally blocks all network access (every socket, loopback included) for those commands. macOS only: Landlock can filter TCP but not UDP or other sockets, which is not a network block, so on Linux this setting is refused (commands do not run) rather than half-applied.
- **`"sandbox_writable": ["~/.cargo", "~/.cache/go-build"]`** opens extra directories for writing — build tools keep caches outside the project. User config only; entries are absolute or `~/` paths.
- **A project `.rift.json` can turn the sandbox on, never off.** `"sandbox": "off"`, `"sandbox_network": true` and `sandbox_writable` in a project file are ignored with a warning when they would loosen your user config.
- **`/permissions` shows the truth:** the mode, what enforces it on this machine, the writable directories, or why it is unavailable. With the sandbox on, every start (headless `-p` and `--serve` included) also prints that state to stderr.

What it does **not** do — this is damage limitation for a model's shell commands, not a jail for hostile code:

- **On Linux, a file's permissions and timestamps are not protected.** Landlock controls creating, deleting, renaming and writing to files; it has nothing for `chmod`, `chown`, timestamps or extended attributes. A confined command cannot alter or remove your files outside the project, but it can still `chmod` them. (On macOS, Seatbelt's write rule covers these.)
- **Reads are not restricted.** A confined command can still read `~/.ssh`; `Read(...)` deny rules bind rift's own file tools, not what a shell command reads. On Linux the network is not restricted either, so a command can still send what it reads somewhere.
- **rift's own `write`/`edit` tools are not sandboxed** — they run inside rift, governed by the permission rules and approval mode above. Add `deny` rules for the paths they must never touch (`Edit(~/.ssh/**)`, `Edit(~/.config/**)`).
- **MCP servers and LSP servers are not confined.** They are long-lived processes started outside the shell path (and their launchers write caches outside the project). A language server may run project code — rust-analyzer runs build scripts — so set `"lsp": false` for a repo you do not trust.
- **Everything inside the project stays writable**, including `.git/hooks`, `.git/config` and build scripts — so what a command plants there runs unconfined the next time you, or anything outside the sandbox (rift's own `git` calls included), run git or the build.
- **Processes outside the sandbox can be asked to do things:** a reachable Docker socket, `systemd-run --user`, or `ssh localhost` runs code that is not confined. Signals to your other processes are not blocked.
- In a git *worktree*, git's metadata lives outside the directory, so `git add`/`git commit` fail inside the sandbox unless the main repo's `.git` is listed in `sandbox_writable`. (`/swarm` candidates work in worktrees: rift collects their changes itself, but a candidate's own `git add`/`git commit` fail.)
- On Linux, confined commands run with `no_new_privs`, so setuid programs (`sudo`, `ping` on some distros) do not gain privileges inside.

If `bash_wrapper` is also set, **the wrapper wins** and the built-in sandbox is not applied on top (hooks and plugin tools then run directly, as they always have) — `/permissions` says so. Use one or the other.

### Sandbox wrapper

`"permissions": {"bash_wrapper": "wsl -e sh -c '{cmd}'"}` routes **every** bash command through a containment tool — WSL, Docker (`docker run --rm -v {cwd}:/w -w /w alpine sh -c '{cmd}'`), firejail, bwrap. The deny list and approval prompts are *policy*; the wrapper is the stronger alternative to the built-in sandbox above — a container or VM also isolates reads, the network and processes, which the built-in sandbox does not — and the only option on Windows. `{cmd}` is single-quote-escaped for `sh -c '{cmd}'` forms, `{cwd}` substitutes the project path. User config only (a cloned repo can't re-route your shell), shown in `/permissions`, applies to background tasks and sub-agents too.

### Hooks

`"hooks": {"post_edit": ["cargo check --quiet"]}` runs each command after every successful write/edit. A failing hook's output is appended to the **tool result**, so the model sees broken builds/tests immediately and fixes them in the same turn — verification stops depending on the model remembering to check. Successes just log a `hook ✓` line. Hooks in a project `.rift.json` need one-time trust at startup (they execute automatically; a cloned repo must not get that for free); user-config hooks apply as-is. Sub-agents run the same hooks.

### Notifications

Turns on local models are long, so rift tells you when it needs you. When a turn ends (answer ready, failed, or stopped), when a slash command that ran for a while finishes, or when a prompt starts waiting on you (a write/edit/bash approval, an `ask_user` question), the TUI rings the terminal bell and sends an OSC 9 desktop notification with a fixed message such as `rift: waiting for approval (myproject)`. A `/goal` run or a back-to-back `/loop` notifies once, when it stops — not after every turn (an interval `/loop` notifies after each round) — and the `rift swarm` TUI signals the end of the race the same way. `"notify"` in the **user** config picks when:

- `"auto"` (default) — only while the terminal has reported losing focus. rift turns on the terminal's focus reporting to find out; a terminal that never reports focus changes never notifies in this mode, because rift won't ring at someone who may be watching. `/config` shows whether yours has reported one yet.
- `"always"` — focused or not, except within a few seconds of your own last key press. For terminals without focus reporting. Also the only mode that can signal the startup trust prompts (project MCP servers, hooks, plugins): they run before the TUI can track focus, and ring only when startup was slow enough for you to have looked away.
- `"off"` — never.

What you get depends on the terminal. The bell is the portable part, and what it does (a sound, a window or taskbar flash) is the terminal's own setting — `bellStyle` in Windows Terminal, for example. The desktop notification shows in terminals that support OSC 9 notifications: iTerm2, kitty, WezTerm and Ghostty document it. Windows Terminal documents OSC 9 only for its progress-bar and working-directory sub-commands, so expect just the bell there. Inside tmux, `set -g focus-events on` lets `auto` see focus changes and `set -g allow-passthrough on` (tmux 3.3+) lets the desktop notification through. A project `.rift.json` can only make notifications quieter than your setting, never louder. TUI only: `--prompt`, `--serve` and `rift swarm --no-tui` never notify.

### Agent personas

Drop `.rift/agents/<name>.md` (project) or `~/.config/rift/agents/<name>.md` (user-wide) files to define custom sub-agent types:

```markdown
---
name: reviewer
description: read-only code reviewer
model: fast
tools: read, grep, glob, outline, repo_map
---
You review code for correctness and style. You never modify anything; report findings with file:line references.
```

The `agent` tool then accepts `agent: "reviewer"` per delegated task — the persona's prompt body layers onto the base system prompt, its `tools` whitelist restricts the child's tool set, and its `model` (a role or full name) is the default when the task doesn't pick one. Configured personas are advertised to the model automatically.

Copy [`.rift.json.example`](.rift.json.example) to `.rift.json` (project — it's gitignored, so a private host stays out of git) or `~/.config/rift/config.json` (user-wide), then edit. Set `host` and `model` once and you can start the TUI with a bare `rift` — no flags needed; they're the startup defaults (a `--host`/`--model` flag or `RIFT_HOST`/`RIFT_MODEL` env var still overrides them). Other optional keys mirror the flags: `num_ctx`, `temperature`, `max_iterations`. For metered providers, `/stats` shows an estimated cost — Anthropic model rates are built in; add a `"pricing"` map (`{"gpt-5": {"input": 1.25, "output": 10.0}}`, $ per million tokens, matched by model-name substring) for anything else. Set `"approve": true` (or launch with `--approve`) to pause for a y/n picker before every write/edit/shell action, with per-session "always allow". Project context files (`RIFT.md`, `AGENTS.md`, `CLAUDE.md`) at the repo root are loaded into the system prompt automatically (`/init` writes a RIFT.md for you). On multi-step tasks the agent maintains a visible task checklist, pinned at the top of the activity pane.

### Model providers

By default `model` names an Ollama model on `host`. To reach an **OpenAI-compatible** endpoint (OpenRouter, vLLM, LM Studio, llama.cpp, LiteLLM, or Ollama's own `/v1`), declare it under `providers` and address a model as `provider/model` — the part before the first `/` selects the provider, the rest is sent as the model name:

```
rift --model openrouter/qwen/qwen3-30b-a3b       # one-off
```
```json
{ "model": "openrouter/qwen/qwen3-30b-a3b", "providers": { "openrouter": { "base_url": "https://openrouter.ai/api/v1", "api_key_env": "OPENROUTER_API_KEY" } } }
```

Each provider takes a `base_url` (a `/v1` suffix is added if you omit it) and, if the endpoint needs auth, either `api_key_env` (name of an environment variable to read — keeps the secret out of the file) or a literal `api_key`. `/model provider/model` switches providers live within a session; a bare model name always routes to the Ollama `host`.

HTTPS endpoints are verified against your operating system's certificate store plus rift's bundled public roots, so a self-hosted gateway with a certificate from your organization's own CA works as soon as the OS trusts that CA. For a CA the OS doesn't know, set `SSL_CERT_FILE` to a PEM file (or `SSL_CERT_DIR` to a directory of them); rift then reads that instead of the OS store, and public certificates keep working through the bundled roots.

#### Kimi Code subscription

Create a Kimi Code subscription key in the console for your region. This is not a Moonshot Platform API key.

| Region | Console | OpenAI-compatible API |
| --- | --- | --- |
| Global | [kimi.ai/code/console](https://www.kimi.ai/code/console) | `https://api.kimi.ai/coding/v1` (built-in default) |
| Mainland China | [kimi.com/code/console](https://www.kimi.com/code/console) | `https://api.kimi.com/coding/v1` |

Set the key in your shell and select the documented subscription model alias:

```sh
export KIMI_CODE_API_KEY='your-kimi-code-key'
rift --model kimi/kimi-for-coding
```

The built-in `kimi` provider uses the global API URL. To use the China endpoint or another compatible endpoint, set `providers.kimi` in your user-wide `~/.config/rift/config.json` or project `.rift.json`. This entry replaces the complete built-in provider configuration, so include `api_key_env`:

```json
{
  "providers": {
    "kimi": {
      "base_url": "https://api.kimi.com/coding/v1",
      "api_key_env": "KIMI_CODE_API_KEY"
    }
  }
}
```

This provider setting overrides the built-in URL and applies to CLI, TUI, `--serve`, and delegated tasks. Keep the `kimi/kimi-for-coding` model address the same.

Model roles can mix providers; delegated tasks can select a role or a full provider/model address:

```json
{
  "models": {
    "implement": "kimi/kimi-for-coding",
    "review": "gemma4:26b"
  }
}
```

Requests use your subscription's shared quota across keys and devices, and account, model, and rate limits apply. If Extra Usage is enabled on your account, usage after the included quota may be billed. Rift identifies itself truthfully with `rift/<version>` and does not impersonate an official Kimi Code client. See the [Kimi Code API documentation](https://www.kimi.com/code/docs/en/), [membership and quota guide](https://www.kimi.com/code/docs/en/kimi-code/membership.html), and [third-party agent guidance](https://www.kimi.com/en/help/kimi-code/third-party-agents).

### Typed decisions (TypeSafe System One / Jev)

A **System One model** is not a chat model. It generates no text, calls no tools, and does not stream — it takes some state plus typed questions and returns typed answers with calibrated probabilities, in one round trip. That makes it the wrong shape for a `Provider` and the right shape for the decisions rift would otherwise have to phrase as a prompt and parse back out of prose.

Three question types: **noul** (yes/no, returns the probability of yes), **choice** (one of a set, returns a probability per option plus a confidence), and **score** (a position on an ordered rubric). Configure it user-side — `typesafe` is deliberately ignored in a project `.rift.json`, so a cloned repo can never redirect where your API key is sent:

```json
{ "typesafe": { "api_key_env": "TYPESAFE_API_KEY", "model": "jev-latest" } }
```

With no config at all rift reads `TYPESAFE_API_KEY` from the environment; with no key anywhere the feature stays inert rather than failing at call time. Two things use it:

- **The `decide` tool.** The model asks its own typed questions mid-turn ("is this diff risky?", "which of these files is the culprit?") and gets back a value to branch on instead of a hunch. Every question in one call — state is billed once per call, not once per question.
- **The `jev` swarm judge.** `--judge jev` (or `typesafe/jev-1.13.0` to pin) referees a WarpDrive race. The chat judge has to be *asked* for a `WINNER:` line and then parsed, which can miss, hallucinate a name, or pick a candidate that changed nothing. Here the winner is a `choice` over only the candidates that actually produced a patch, so an illegal pick is unrepresentable, and a separate yes/no gates whether *any* candidate solved the task at all. Low-confidence picks are flagged rather than presented as clean recommendations.

Jev cannot do arithmetic, extract values from free text, or write anything — it decides. Keep the questions narrow and let your code act on the answer.

## Skills

Package reusable instructions as [Agent Skills](https://agentskills.io)-style `SKILL.md` files:

```
.rift/skills/<name>/SKILL.md        # project (commit them)
~/.config/rift/skills/<name>.md     # user-wide
```

```markdown
---
name: release-check
description: checklist to verify the project is ready for release
---
1. Run the test suite ...
```

Skills are listed to the model by name + description only (progressive disclosure — bodies stay out of context); the model loads one with its `skill` tool when relevant, or you invoke one directly with `/skill:<name> [task]` (they autocomplete in the `/` palette). `/skills` lists what's available.

MCP server tools are exposed to the model as `<server>_<tool>`. A built-in deny list (sudo, `rm -rf /`, mkfs, …) always applies to shell commands.

## Attachments

Mention a file with `@path` in any prompt (Tab completes against the project file index). Text/code files attach as a token-stingy outline — the model sees the structure and can `read` exact ranges itself. **Images** (`@screenshot.png`, jpg/gif/webp/bmp, up to 10 MB) attach as base64 for vision-capable models: paste a UI screenshot and ask what's wrong, attach a diagram and ask the model to implement it. `/paste` grabs an image straight off the clipboard (PowerShell on Windows, `pngpaste` on macOS, `wl-paste`/`xclip` on Linux) and stages it for your next message.

**Pasting into the input box** works the way it does everywhere else: **`Ctrl+V`**, or a **right-click** inside the TUI. Text lands at the cursor as a single insert, so newlines in a pasted stack trace never act as Enter; if the clipboard holds no text but does hold an image, it is staged as an attachment instead — one gesture for both. Most terminals (Windows Terminal, iTerm) claim `Ctrl+V` for themselves and paste it as a bracketed-paste event, which rift already understood; the key binding covers the terminals that pass the keystroke through, where `Ctrl+V` used to type a literal `v`. Right-click needs rift's help either way — mouse capture takes the click away from the terminal's own context menu (`Ctrl+T` toggles capture off if you prefer the terminal's). Ollama reports vision capability per model (`gemma4`, llava, …); OpenAI-compatible servers reject images on text-only models with a clear error. Headless runs attach with `--attach <path>` (repeatable; text files append their content, images ride as base64).

### Scripting (headless JSON output)

`rift -p "..." --output-format json` reserves stdout for a single machine-readable result object — `{"model", "reply", "tools": [{name, ok}…], "stats": {iterations, tokens, duration…}, "estimated_cost_usd", "session"}` — while progress streams to stderr. Pipe it to `jq`, parse it in CI, or chain rift runs in scripts.

## Elicitation

In interactive sessions the model gets an `ask_user` tool: when a task is ambiguous it pauses and asks you a clarifying question instead of guessing — multiple-choice questions open the same ↑↓/Enter picker, free-text questions turn the input box into an answer field (Esc skips, and the model proceeds on its own judgment). Headless and swarm runs stay fully autonomous.

## Sub-agents & background tasks

The model can delegate with its `agent` tool: 1–4 self-contained tasks run as **concurrent sub-agents**, each with its own context window, tool set, and iteration budget (results come back as the tool result; nesting is blocked, and `/model`/`/host` switches carry over). On the deepseek and default prompt targets, orchestration is the **default posture** — anything beyond a quick question or a trivial single-file change gets split across sub-agents without being asked. Long commands don't block the conversation either: `bash run_in_background=true` (and `agent background=true`) start **background tasks** that keep running while you keep chatting — the status bar shows the live count, `/tasks` lists them (`/tasks kill <id>` stops one), the model polls them with its `task` tool, and when one finishes on its own a `[task notification]` turn hands the result back to the model so it can react. Background tasks end with the rift process — nothing is orphaned.

## Workspace layout

- `crates/rift-provider` — the `Provider` trait plus the neutral wire types (messages, tool calls, stream deltas) every backend maps to.
- `crates/rift-ollama` — native Ollama client: NDJSON streaming, tool calls, thinking, capability detection, truncation detection.
- `crates/rift-openai` — OpenAI-compatible client: SSE streaming, tool-call correlation by id, string-encoded arguments (vLLM, LM Studio, llama.cpp, OpenRouter, LiteLLM, Ollama `/v1`).
- `crates/rift-anthropic` — Anthropic-format client: content blocks, `tool_use`/`tool_result` mapping, prompt caching, adaptive thinking.
- `crates/rift-typesafe` — TypeSafe **System One** client (Jev): typed `noul`/`choice`/`score` decisions with calibrated probabilities. Deliberately *not* a `Provider` — a System One model emits no text, no tool calls and no stream, so it powers decisions (the `decide` tool, the `jev` swarm judge) rather than conversation.
- `crates/rift-core` — agent engine: tool registry (read/write/edit/bash/ls/grep/glob/outline/repo_map/plan/task/agent/fetch/web_search/decide/remember + `ask_user` and `skill` in interactive sessions), agent loop, per-family prompt targets, compaction, sub-agents, background tasks, sessions, permissions, local-model hardening.
- `crates/rift-tui` — `rift` binary: ratatui frontend, `--serve` protocol for editor integrations, headless mode.

See `docs/PROJECT.md` for status and roadmap, `docs/RESEARCH.md` for the protocol/architecture research this is built on.
