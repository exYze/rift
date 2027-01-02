# Rift for VS Code

Runs [rift](https://github.com/exYze/rift) — a fast terminal coding agent for
local Ollama models — inside VS Code's integrated terminal, with editor-side
integration on top.

Because the extension embeds the real rift binary, the **entire** feature set
works exactly as it does standalone: approval prompts, sessions
(`/quit`-safe autosave, `--continue`), skills, MCP servers, sub-agents,
project memory, `/fork`, swarm, web search, the live diff pane — all of it.

Select **∞** beside the input for [Persistent mode](https://github.com/exYze/rift#persistent-mode).
Send feedback with **Tab** or **Enter** while Rift works or sleeps.
Use **Stop** or **Esc** in the input to cancel. Extended turns can use more tokens.

## Features

### Inline diff review — accept or reject each hunk

Every file edit the agent proposes opens as a **native VS Code diff**
*before it touches disk*: original on the left, proposal on the right, with
a CodeLens on every hunk to accept or reject it individually (rejecting a
hunk visibly removes its change from the diff). Apply with the ✓ title-bar
button or the top CodeLens — only the accepted hunks are written, and the
agent is told when you kept just part of its proposal. Reject everything
and the agent is told the edit was denied and adjusts course.

A matching card in the chat tracks each pending review (Apply / Open diff /
Reject), so nothing gets lost if you close the diff tab. Set
`rift.inlineDiffReview` to `false` to go back to the classic in-chat
approval prompts. Requires rift ≥ 1.7 (older binaries keep the classic
prompts automatically).

### Sidebar chat

Click the Rift icon in the activity bar (or `Ctrl+Cmd+R` / `Ctrl+Alt+R`, or
the `rift` status-bar button) to open the chat view — a full conversation UI
backed by `rift --serve`, with streaming replies, tool-call activity,
inline **approval prompts** (diff preview + allow/deny buttons), the model's
plan checklist, a **context-window gauge** in the header (how full the
model's `num_ctx` is, green → amber → red, with token counts on hover),
and session controls (new / continue-last).

Drag the view into the **secondary sidebar** (View → Appearance → Secondary
Side Bar, then drag the Rift icon there) to keep the chat, your file, and
the explorer all visible at once.

- **Rift: Add Selection to Prompt** (`Ctrl+Cmd+K` / `Ctrl+Alt+K`, also in the
  editor right-click menu) — inserts an `@file` mention (plus the selected
  line range) into the chat input, so the file content is attached to your
  next prompt.
- **Rift: Add File to Prompt** — same, from the explorer right-click menu.

### Integrated terminal

The full rift TUI is still one command away — **Rift: Open Terminal** (plus
New/Continue variants) runs it in the integrated terminal for everything the
chat doesn't surface (slash commands, /fork, swarm, the diff pane…).

## Requirements

The `rift` binary must be installed ([install instructions](https://github.com/exYze/rift#install))
and reachable — either on `PATH` or via the `rift.executablePath` setting.

## Settings

Everything is configurable from inside the chat: the **model dropdown**
under the input lists every model rift can currently reach — the default
host's models (Ollama or an OpenAI-style server like vLLM) plus every
provider configured in rift's own config, as `provider/model` entries.
Switching models restarts the session with `--continue`, so the
conversation carries over. The **⚙ gear** opens a full-view settings panel with
a field per option — binary path, server URL, context window, temperature,
max iterations, reasoning effort, and a **system prompt** box: your own
prompt that replaces rift's built-in one for every model and session. It is
stored in `~/.config/rift/prompts/custom.md` — the same file the TUI's
`/system save` manages, so the two frontends share one prompt; leave it
empty to keep rift's built-in per-model prompts. "Edit rift config
file…" opens `~/.config/rift/config.json` for everything else (providers,
permissions, hooks).

**Auto-approve** (the TUI's `/yolo`) is the labeled button in the chat
footer, with exactly two states: **🔒 approve** — rift asks before every file
edit and shell command (the default) — and **⚡ auto** — it applies them with
no prompts at all. The button lights up amber in auto, the switch is
announced in the transcript, and it flips back the same way, so manual
per-hunk review is always one click away. Auto is genuinely all-or-nothing:
`ask` rules are suppressed too, so nothing interrupts you. `deny` rules
still hold, because they refuse outright rather than asking — put anything
that must never run there (`Bash(git push --force *)`, `Edit(prod/**)`).
Applied edits still appear as diffs in the chat. It is also available as the
`rift.autoApprove` setting and the **Rift: Toggle Auto-Approve** command.

The same values are exposed as VS Code settings:

| Setting | Default | Effect |
| --- | --- | --- |
| `rift.executablePath` | `rift` | Path to the rift binary |
| `rift.host` | *(empty)* | Server URL, passed as `--host` (Ollama, or `…/v1` for vLLM/LM Studio) |
| `rift.model` | *(empty)* | Model, passed as `--model` (supports `provider/model` prefixes) |
| `rift.effort` | *(empty)* | Reasoning effort for thinking models (`minimal`…`max`), passed as `--effort` |
| `rift.numCtx` | *(empty)* | Context window per call, passed as `--num-ctx` |
| `rift.temperature` | *(empty)* | Sampling temperature, passed as `--temp` |
| `rift.maxIterations` | *(empty)* | Max agent-loop iterations per turn, passed as `--max-iterations` |
| `rift.modulator` | *(empty)* | [Completion checks and independent review](https://github.com/exYze/rift/blob/master/docs/MODULATOR.md): `on`, `no-review` or `off`, passed as `--modulator` (empty = rift's own config, on by default) |
| `rift.inlineDiffReview` | `true` | Review agent edits as native diffs with per-hunk accept/reject; off = classic in-chat prompts |
| `rift.autoApprove` | `false` | Auto-accept edits and shell commands instead of approving each one (the TUI's `/yolo`) |

Empty settings defer to rift's own defaults and `.rift.json` config, so an
existing rift setup needs no configuration here at all.

## Building from source

```sh
cd vscode
npx --yes @vscode/vsce package   # produces rift-vscode-<version>.vsix
code --install-extension rift-vscode-*.vsix
```
