# Modulator

Modulator watches what happens during a turn and steps in when something is
off. Its main job is the end of a turn: when the model says it is done, rift
checks that the files it changed have passed a check *since they last
changed*. If not, the turn goes on.

It is **on by default** and says nothing on a turn that goes well. It is a
Rust port of the ideas in
[PathGuided's Modulator](https://github.com/PathGuided/modulator); see
[THIRD_PARTY_NOTICES.md](../THIRD_PARTY_NOTICES.md).

## Turning it off

| For | Do this |
|---|---|
| this session | `/modulator off` (or `/modulator review off` for the review alone) |
| one run | `rift --no-modulator`, or `--modulator no-review` |
| a shell, script or CI job | `RIFT_MODULATOR=off` (or `no-review`) |
| one project | `/modulator off --project`, or `"modulator": false` in its `.rift.json` |
| always | `/modulator off --save`, or `"modulator": false` in the user config |
| one rule | `"modulator": {"disabled_rules": ["pytest-check"]}` |
| one request | say so: "fix this, don't run the tests" |
| VS Code, Desktop | the **modulator** setting |

A flag or variable wins over `/modulator … --save`d settings, which load from
the config. `/modulator` on its own shows what is active.

## What it costs

- The completion checks add a model round only when a check is missing, out
  of date or failing. The model runs the command through the normal `bash`
  tool, so your approval prompts and permission rules apply.
- **The independent review is a second model session.** It runs after a change
  of 20 or more lines of code, up to twice in a turn. On a local model that
  is extra time; on a metered provider it is extra tokens. They are included
  in the turn's totals.

## Rules

### Before a turn ends

| Rule | Applies when | Satisfied by |
|---|---|---|
| `rust-check` | `.rs` or `Cargo.toml` changed in a cargo project | `cargo check`, `clippy`, `build`, `test` or `nextest`, for the whole workspace |
| `typescript-check` | TypeScript changed, there is a `tsconfig.json`, and a compiler or type-check script | `tsc`, `vue-tsc`, or a package script that runs one |
| `go-check` | `.go` or `go.mod` changed in a module | `go vet`, `build` or `test` on `./...` |
| `pytest-check` | Python changed and the project uses pytest | a pytest run that passes; picking tests is fine |
| `mypy-check` | Python changed and mypy is configured | `mypy` |
| `elixir-check` | Elixir changed in a mix project | `mix compile` or `mix test` |
| `verify-after-edit` | other source files changed | running anything relevant after the last edit; asked once a session |
| `diff-hygiene` | the change adds conflict markers, a focused test (`it.only`) or a `.orig`/`.rej`/`.bak` file | removing it, or saying it is intended |
| `review` | 20 or more changed lines of code | see below |

How a result counts:

- It is tied to file contents. Edit a file after the check and the result no
  longer counts; change it back and it does.
- The command has to prove it. `cargo test && git status` does.
  `cargo test || true` does not. For `cargo test | tail`, rift reads the
  runner's own totals. `npm run`, `make` and `just` targets are looked up.
- Changes made by shell commands and sub-agents count in a git repository.
  Elsewhere only `write` and `edit` are tracked.
- `post_edit` hooks that run a check count too.

Each gap is raised once, and a turn is held at most twice before rift lets it
end with a warning that names the missing check. It is not held when you
refused the command, the tool is not installed, the check timed out, or it is
still running in the background.

### The independent review

A second agent with an empty context gets your request, the change and the
first agent's report, marked as unverified. It can only read files. If it
finds defects, they go back to the first agent as claims to check.

It is skipped for frontier models (Claude Opus and Sonnet, GPT-5 and 6, Gemini
Pro and similar), where a second look by the same model rarely pays. Set
`review_model` to review anyway, for example with a stronger model than the
one that builds:

```json
{"modulator": {"review_model": "anthropic/claude-sonnet-5-6"}}
```

Your code is then sent to that provider. Files covered by a `Read(...)` deny
rule are left out of the review.

### During a turn

| Rule | What it does |
|---|---|
| `edit-mismatch` | a failed `edit` comes back with the current text of that part of the file |
| `truncated-write` | says when a written file stops midway |
| `large-output` | command output over 16 KB or 300 lines goes to a file in `~/.local/share/rift/tool-output`; the model gets the start, the end and the lines that look like errors. Files are deleted after 7 days |
| `broad-search` | refuses the first search of the whole disk or home directory in a turn |
| `green-checkpoint` | says when a check that passed earlier fails twice in a row |

## Settings

```json
{
  "modulator": {
    "enabled": true,
    "review": true,
    "review_model": "smart",
    "disabled_rules": ["mypy-check"],
    "checks": [
      {
        "id": "docs",
        "files": ["docs/**/*.md"],
        "exclude": ["docs/archive/**"],
        "commands": ["npm run docs:check"]
      }
    ]
  }
}
```

`checks` adds your own: when a file matching `files` changes, one of
`commands` has to pass before the turn ends. Paths are relative to the
repository root, and `*` in a command matches anything.

A project's `.rift.json` may turn things off and add checks. It cannot turn
on what your user config turned off, and its `review_model` is ignored.

## Sub-agents and swarms

Sub-agents are held for the files they edited themselves, and the main agent
then answers for the combined result. They are not reviewed separately. Swarm
candidates are held like any turn, without the review, because the swarm has
its own judge.

## What was left out

Rift already covers several of Modulator's rules: command time limits, hints
for missing paths and failures inside plugins for other agents. Its reminders
to batch calls or prefer edit tools are left out because its own trials found
no consistent benefit. `.modulator/pack.json` files are not read; use `checks`.
