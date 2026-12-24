# ACP: rift in any editor that speaks the Agent Client Protocol

`rift acp` runs rift as an [Agent Client Protocol](https://agentclientprotocol.com)
agent: the editor starts it as a subprocess and talks JSON-RPC to it over
stdin/stdout. Any ACP client — Zed, the JetBrains IDEs, Neovim plugins —
can then drive rift with no rift-specific extension: streamed replies and
thinking, tool calls with their results, diffs to review before they are
written, approval prompts, plans, cancellation and saved sessions.

Where [`rift --serve`](SERVE.md) is rift's own protocol for rift's own
VS Code extension and desktop app, this is the standard one. Both run the
same agent.

- **Protocol version:** 1 (the current stable version), checked against
  the published schema release 1.39.1 on 2026-12-24.
- **Tested with:** an in-process conformance suite and a scripted client
  against the built binary. It has **not** been run against Zed, a
  JetBrains IDE or a Neovim plugin yet — reports welcome.

## Setup

rift needs to be installed and able to reach your model server exactly as
it does from a terminal: `rift acp` reads the same config
(`~/.config/rift/config.json`, plus `.rift.json` in the project the editor
opens). If `rift` works in a terminal in that project, it works over ACP.

To override the model or server for the editor only, put the flags
**before** `acp` (`rift --model qwen3.6:35b acp`) or set `RIFT_MODEL` /
`RIFT_HOST` in the editor's `env` block.

### Zed

Open Agent Settings, go to **External Agents**, click **Add Agent** and
choose **Add Custom Agent**; Zed opens your settings file. Add:

```json
{
  "agent_servers": {
    "rift": {
      "type": "custom",
      "command": "rift",
      "args": ["acp"],
      "env": {}
    }
  }
}
```

Then pick `rift` from the new-thread menu. To see the messages exchanged,
run `dev: open acp logs` from the command palette.

### JetBrains IDEs

In the **AI Chat** tool window, open the menu in the upper-right corner
and choose **Add Custom Agent**. That creates `~/.jetbrains/acp.json`; add
rift under `agent_servers` (the key is the name shown in AI Chat). Use the
full path to the executable:

```json
{
  "default_mcp_settings": {},
  "agent_servers": {
    "rift": {
      "command": "/full/path/to/rift",
      "args": ["acp"],
      "env": {}
    }
  }
}
```

**Get ACP Logs** in the same menu downloads the agent's logs.

### Any other client

Launch `rift acp` as a subprocess and speak ACP over its stdio — that is
the whole integration. Neovim plugins and other clients that support
custom ACP agents take the same two values, a command (`rift`) and its
arguments (`["acp"]`); see your client's documentation for where they go.

The two snippets above follow the editors' own documentation
([Zed](https://zed.dev/docs/ai/external-agents),
[JetBrains](https://www.jetbrains.com/help/ai-assistant/acp.html)) as of
2026-12-24.

## What you get

| in the editor | from rift |
|---|---|
| streamed reply and thinking | `agent_message_chunk` / `agent_thought_chunk` updates |
| tool activity | a `tool_call` per tool (title, kind, input, file location), then `tool_call_update` with the result |
| diffs | every `write`/`edit` as ACP `diff` content with the full before/after text — in the approval request before it is written, and on the tool call once applied |
| approval prompts | `session/request_permission` (see below) |
| the agent's checklist | `plan` updates from rift's `plan` tool |
| stop button | `session/cancel` — the turn ends with stop reason `cancelled` |
| mode selector | **Ask first** (`approve`) and **YOLO** (`yolo`), as a session mode and as the `mode` config option |
| slash commands | your skills and plugin commands, as `/skill:<name> [task]` |
| context gauge | `usage_update` (tokens used / context window) |
| past conversations | `session/list`, `session/load` (replays the conversation), `session/resume` |
| attached files and images | `@`-mentioned files, embedded text and images in the prompt |
| the model asking you a question | rift's `ask_user` tool, as a form elicitation — only for clients that support it |
| your editor's MCP servers | `mcpServers` passed at session start are launched alongside the ones in rift's config (stdio and HTTP) |

## Permissions

An ACP session runs under the same rules as rift in a terminal: the same
allow/ask/deny `permissions` rules, the same built-in deny floor, the same
approval mode. Nothing is relaxed because an editor is driving.

In **Ask first** mode (the default, unless your user config switches
approval off — see *Config* in the README) every write, edit and shell
command asks first:

- A **write or edit** arrives as a permission request carrying the diff.
  Options: *Allow*, *Always allow write/edit this session*, *Reject*.
  Nothing touches the disk until you allow it.
- A **shell command** arrives with the command as its title. Options:
  *Allow once*, *Always allow '<pattern>'* (saves an allow rule to your
  user config, as it does in the TUI), *Allow all bash this session*,
  *Deny*.

Only an explicit allow answer lets an action run. A rejection, a cancelled
prompt, an error from the client, an unknown option, or the editor
disconnecting all **deny** it. Deny rules refuse without asking, in every
mode. **YOLO** stops the prompts; it does not lift deny rules.

Project-level MCP servers, plugins and hooks from a `.rift.json` you have
not yet trusted are skipped, as in any non-interactive rift run — trust
them once from the TUI in that project. MCP servers your editor passes are
treated like the ones in your user config.

## What is implemented

Agent methods: `initialize`, `authenticate` (a no-op: rift has no login;
model credentials live in its config), `session/new`, `session/load`,
`session/resume`, `session/list`, `session/close`, `session/prompt`,
`session/cancel`, `session/set_mode`, `session/set_config_option`.

Requests rift makes of the client: `session/request_permission`, and
`elicitation/create` (form mode) when the client advertises
`elicitation.form`.

Session updates sent: `agent_message_chunk`, `agent_thought_chunk`,
`user_message_chunk` (history replay), `tool_call`, `tool_call_update`,
`plan`, `available_commands_update`, `usage_update`, `current_mode_update`,
`config_option_update`, and `notice` for clients that advertise
`session.notices` (others get rift's warnings as a short quoted line in
the reply).

Stop reasons: `end_turn`, `cancelled`, and `max_turn_requests` when the
turn runs out of iterations (`max_iterations`). A model server that fails
mid-turn fails the `session/prompt` request with a JSON-RPC error; the
session stays usable.

Prompt content: `text`, `image`, `resource_link` (a local file is attached
the way a typed `@path` is — an outline or the head of the file; other
URIs are passed as text) and embedded `resource` (text, capped at 24,000
characters; image blobs). Images reach the model only if it has vision.

Sessions are rift's ordinary saved sessions, and the session id is the
saved session's file name. A conversation started in an editor can be
picked up in a terminal with `rift --continue` or `rift --resume <file>`,
and conversations from the TUI appear in the editor's session list.

## What is not implemented

- **Client file system and terminal methods** (`fs/read_text_file`,
  `fs/write_text_file`, `terminal/*`): rift reads, writes and runs
  commands itself, in the session's working directory. Unsaved editor
  buffers are therefore not visible to it.
- **Audio** prompt content, and **SSE** MCP servers (HTTP and stdio work).
- **Model selection from the editor**: the model comes from rift's config
  or flags. `session/options`, `additionalDirectories`, session delete,
  session titles and `$/cancel_request` are not implemented.
- **Replaying tool calls on `session/load`**: the replay carries what you
  and the model said, not the tool activity in between.
- **Sub-agent activity** is not streamed; a sub-agent's approval prompts
  still reach you, attached to the `agent` tool call that started it.
- Stop reasons `max_tokens` and `refusal` are never reported.

None of these is advertised in `initialize`, so a conforming client will
not try them. Unknown methods get the standard "method not found" error.

## Troubleshooting

`rift acp` writes only protocol messages to stdout. Everything meant for a
human — what it loaded, warnings, why a model server could not be reached
— goes to stderr, which is what your editor's ACP log shows.

- **The agent starts but every prompt fails**: rift cannot reach the model
  server or the model. The session still opens (so the editor can show the
  error); run `rift` in a terminal in the same project to see the same
  message.
- **Opening a session takes several seconds**: rift probes the model
  server before the session opens, and an unreachable server takes a few
  seconds to give up on.
- **No approval prompts**: the session is in YOLO mode, or approval is
  switched off in your user config.

## For contributors

The implementation is `crates/rift-tui/src/acp.rs`; the conformance tests
in `crates/rift-tui/src/acp/tests.rs` drive it in-process with a scripted
model and pin the wire shapes. Set `ACP_SCHEMA` to a copy of the official
`schema/v1/schema.json` (from
[agentclientprotocol/agent-client-protocol](https://github.com/agentclientprotocol/agent-client-protocol))
and the same tests also validate every message they exchange against it:

```sh
ACP_SCHEMA=/path/to/schema/v1/schema.json cargo test -p rift-tui acp::
```
