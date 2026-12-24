mod acp;
mod app;
mod clipboard;
mod commands;
mod github;
mod highlight;
mod notify;
mod pricing;
mod release_notes;
mod serve;
mod swarm_ui;
mod theme;
mod update;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use rift_anthropic::AnthropicClient;
use rift_core::{
    run_swarm, Agent, AgentConfig, AgentEvent, AskRequest, AskUserTool, Candidate, Config,
    McpClient, McpTool, ProviderConfig, SessionStore, Swarm, ToolCtx, ToolRegistry,
};
use rift_ollama::{OllamaClient, Provider};
use rift_openai::OpenAiClient;

/// Build a provider (and the actual model name) from a possibly-prefixed model
/// string. `openrouter/qwen3` routes through the configured `openrouter`
/// provider with model `qwen3`. `anthropic/<model>`, `openai/<model>` and
/// `kimi/<model>` work with no config entry — just ANTHROPIC_API_KEY /
/// OPENAI_API_KEY / KIMI_CODE_API_KEY in the environment (cloud is an option,
/// never a requirement). Any other model
/// uses the default Ollama server.
pub(crate) fn build_provider(
    model: &str,
    host: &str,
    providers: &HashMap<String, ProviderConfig>,
) -> (Arc<dyn Provider>, String) {
    if let Some((name, rest)) = model.split_once('/') {
        if let Some(pc) = providers.get(name) {
            let client: Arc<dyn Provider> = match pc.kind.as_deref() {
                Some("anthropic") => Arc::new(AnthropicClient::new(&pc.base_url, pc.resolve_key())),
                _ => Arc::new(OpenAiClient::new(&pc.base_url, pc.resolve_key())),
            };
            return (client, rest.to_string());
        }
        // Built-in cloud providers (config entries with the same name override).
        if let Some(pc) = builtin_provider_config(name) {
            let client: Arc<dyn Provider> = match pc.kind.as_deref() {
                Some("anthropic") => Arc::new(AnthropicClient::new(&pc.base_url, pc.resolve_key())),
                _ => Arc::new(OpenAiClient::new(&pc.base_url, pc.resolve_key())),
            };
            return (client, rest.to_string());
        }
    }
    // An OpenAI-style default host (…/v1 — vLLM, LM Studio, llama.cpp
    // server, set via config `host` or /host autodetection) serves bare
    // model names through the OpenAI-compat client; anything else is a
    // native Ollama server.
    if host.trim_end_matches('/').ends_with("/v1") {
        return (Arc::new(OpenAiClient::new(host, None)), model.to_string());
    }
    (Arc::new(OllamaClient::new(host)), model.to_string())
}

/// Defaults also identify the built-ins for model pickers without resolving secrets.
pub(crate) fn builtin_provider_config(name: &str) -> Option<ProviderConfig> {
    let (base_url, kind, api_key_env) = match name {
        "anthropic" => (
            "https://api.anthropic.com",
            "anthropic",
            "ANTHROPIC_API_KEY",
        ),
        "openai" => ("https://api.openai.com/v1", "openai", "OPENAI_API_KEY"),
        "kimi" => (
            "https://api.kimi.ai/coding/v1",
            "openai",
            "KIMI_CODE_API_KEY",
        ),
        _ => return None,
    };
    Some(ProviderConfig {
        base_url: base_url.into(),
        kind: Some(kind.into()),
        api_key: None,
        api_key_env: Some(api_key_env.into()),
    })
}

#[cfg(test)]
mod provider_tests {
    use super::*;

    #[test]
    fn kimi_factory_routes_each_model_independently() {
        let factory = provider_factory("http://unused:11434", &HashMap::new());
        let (kimi, model) = factory("kimi/kimi-for-coding").unwrap();
        assert_eq!(kimi.base_url(), "https://api.kimi.ai/coding/v1");
        assert_eq!(model, "kimi-for-coding");
        let (local, model) = factory("local-model").unwrap();
        assert_eq!(local.base_url(), "http://unused:11434");
        assert_eq!(model, "local-model");
    }

    #[test]
    fn kimi_builtin_declares_api_key_environment_and_openai_protocol() {
        let pc = builtin_provider_config("kimi").unwrap();
        assert_eq!(pc.base_url, "https://api.kimi.ai/coding/v1");
        assert_eq!(pc.kind.as_deref(), Some("openai"));
        assert_eq!(pc.api_key_env.as_deref(), Some("KIMI_CODE_API_KEY"));
        assert!(pc.api_key.is_none());
    }

    #[tokio::test]
    async fn kimi_config_takes_precedence_for_endpoint_protocol_and_key() {
        use rift_ollama::test_support::{MockResponse, MockServer};
        for kind in ["openai", "anthropic"] {
            for key in [Some("fake-kimi-key".to_string()), None] {
                let body = if kind == "anthropic" {
                    r#"{"data":[{"id":"kimi-for-coding","display_name":"Kimi"}]}"#
                } else {
                    r#"{"data":[{"id":"kimi-for-coding"}]}"#
                };
                let server = MockServer::start(vec![MockResponse::json(200, body)]).await;
                let providers = HashMap::from([(
                    "kimi".into(),
                    ProviderConfig {
                        base_url: format!("{}/custom", server.base_url),
                        kind: Some(kind.into()),
                        api_key: key.clone(),
                        api_key_env: None,
                    },
                )]);
                let factory = provider_factory("http://unused:11434", &providers);
                let (client, model) = factory("kimi/kimi-for-coding").unwrap();
                assert_eq!(model, "kimi-for-coding");
                assert_eq!(client.tags().await.unwrap()[0].name, model);
                let requests = server.requests().await;
                assert_eq!(requests.len(), 1);
                let (head, _) = requests[0].split_once("\r\n\r\n").unwrap();
                let head = head.to_lowercase();
                if kind == "anthropic" {
                    assert!(head.starts_with("get /custom/v1/models?limit=100 "));
                    assert!(head.contains("anthropic-version:"));
                    assert_eq!(head.contains("x-api-key: fake-kimi-key"), key.is_some());
                    assert!(!head.contains("authorization:"));
                } else {
                    assert!(head.starts_with("get /custom/v1/models "));
                    assert_eq!(
                        head.contains("authorization: bearer fake-kimi-key"),
                        key.is_some()
                    );
                    assert!(!head.contains("x-api-key:"));
                }
                if key.is_none() {
                    assert!(!head.contains("authorization:"));
                    assert!(!head.contains("x-api-key:"));
                }
            }
        }
    }

    #[test]
    fn bare_models_follow_the_host_kind() {
        let providers = HashMap::new();
        // Ollama host: bare names go native (no /v1 on the base URL).
        let (client, name) = build_provider("gemma4:26b", "http://box:11434", &providers);
        assert!(
            !client.base_url().ends_with("/v1"),
            "got {}",
            client.base_url()
        );
        assert_eq!(name, "gemma4:26b");
        // OpenAI-style host: bare names ride the OpenAI-compat client.
        let (client, name) = build_provider("some-model", "http://box:8000/v1", &providers);
        assert!(
            client.base_url().ends_with("/v1"),
            "got {}",
            client.base_url()
        );
        assert_eq!(name, "some-model");
        // Trailing slash doesn't confuse the detection.
        let (client, _) = build_provider("m", "http://box:8000/v1/", &providers);
        assert!(
            client.base_url().ends_with("/v1"),
            "got {}",
            client.base_url()
        );
        // Provider prefixes still win over the host kind.
        let (_, name) = build_provider("openai/gpt-5", "http://box:8000/v1", &providers);
        assert_eq!(name, "gpt-5");
    }
}

/// A [`rift_core::ProviderFactory`] over `build_provider`: lets the swarm
/// (and its judge) resolve each candidate's model string independently, so
/// one race can mix local and cloud providers.
pub(crate) fn provider_factory(
    host: &str,
    providers: &HashMap<String, ProviderConfig>,
) -> rift_core::ProviderFactory {
    let host = host.to_string();
    let providers = providers.clone();
    Arc::new(move |model: &str| Ok(build_provider(model, &host, &providers)))
}

/// Switch the running agent to `arg` (possibly provider-prefixed): preflight
/// the target client (tools capability, thinking support, num_ctx
/// clamp/adopt — the same checks as startup), then swap it in. Returns the
/// note describing any context-budget adjustment ("" when none). Shared by
/// the TUI's /model and serve's set_model so the two paths can't drift.
pub(crate) async fn switch_model(
    agent: &mut rift_core::Agent,
    arg: &str,
    host: &str,
    providers: &HashMap<String, ProviderConfig>,
) -> anyhow::Result<String> {
    use anyhow::{anyhow, bail};
    let (client, actual) = build_provider(arg, host, providers);
    let show = client
        .show(&actual)
        .await
        .map_err(|e| anyhow!("model '{arg}' not usable: {e}"))?;
    if !show.supports("tools") {
        bail!("model '{arg}' does not have the 'tools' capability");
    }
    agent.cfg.think = if show.supports("thinking") {
        None
    } else {
        Some(false)
    };
    let mut note = String::new();
    if let Some(max) = show.context_length() {
        // Mirrors startup: provider-routed models don't send num_ctx to the
        // server, so a bigger reported context is adopted as the working
        // budget (capped — huge hosted contexts would bloat every request).
        const ADOPT_CTX_MAX: u64 = 131_072;
        let provider_routed = actual != arg;
        if agent.cfg.num_ctx > max {
            note = format!(" (num_ctx clamped {} → {max})", agent.cfg.num_ctx);
            agent.cfg.num_ctx = agent.cfg.num_ctx.min(max);
        } else if provider_routed && max > agent.cfg.num_ctx {
            let adopted = max.min(ADOPT_CTX_MAX);
            if adopted > agent.cfg.num_ctx {
                note = format!(
                    " (context budget {} → {adopted}; /ctx overrides)",
                    agent.cfg.num_ctx
                );
                agent.cfg.num_ctx = adopted;
            }
        }
    }
    agent.cfg.model = actual;
    agent.set_client(client);
    Ok(note)
}
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[derive(Parser, Debug)]
#[command(
    name = "rift",
    disable_version_flag = true,
    about = "Rift — a fast terminal coding agent for local Ollama models"
)]
struct Cli {
    /// Print version — and, from the last update check's cache, whether a
    /// newer release exists (never hits the network)
    #[arg(long, short = 'V')]
    version: bool,
    /// Ollama server URL [default: http://localhost:11434, or `host` in config]
    #[arg(long, env = "RIFT_HOST")]
    host: Option<String>,
    /// Model to use, needs the "tools" capability [default: gemma4:26b, or `model` in config]
    #[arg(long, short, env = "RIFT_MODEL")]
    model: Option<String>,
    /// Context window to request per call [default: 32768, or `num_ctx` in config]
    #[arg(long)]
    num_ctx: Option<u64>,
    /// Run a single prompt headless (no TUI) and print the transcript
    #[arg(long, short)]
    prompt: Option<String>,
    /// Attach a file to the headless prompt (repeatable). Images go to
    /// vision-capable models as base64; text files append their content
    #[arg(long)]
    attach: Vec<std::path::PathBuf>,
    /// Headless output: "text" streams the transcript; "json" prints one
    /// machine-readable result object to stdout (progress goes to stderr)
    #[arg(long, default_value = "text", value_parser = ["text", "json"])]
    output_format: String,
    /// Editor-integration server: JSON events on stdout, JSON commands on
    /// stdin, one object per line (used by the VS Code extension's chat)
    #[arg(long)]
    serve: bool,
    /// Max agent-loop iterations per turn [default: 40, or `max_iterations` in config]
    #[arg(long)]
    max_iterations: Option<usize>,
    /// Resume the most recent session
    #[arg(long = "continue", short = 'c')]
    cont: bool,
    /// Resume a specific session file
    #[arg(long)]
    resume: Option<PathBuf>,
    /// Ask before every write/edit/bash action (also: permissions.approve in config)
    #[arg(long)]
    approve: bool,
    /// Sampling temperature, low = reliable tool calling [default: 0.2, or `temperature` in config]
    #[arg(long)]
    temp: Option<f64>,
    /// Reasoning effort for thinking models: minimal|low|medium|high|xhigh|max
    /// [default: the model's own, or `effort` in config]
    #[arg(long)]
    effort: Option<String>,
    /// Append one JSON line per turn (model, tokens, tool calls, failure
    /// counters, outcome) to this file. Local file only; off by default
    #[arg(long, env = "RIFT_TRACE")]
    trace: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// WarpDrive: run the same task with multiple models in parallel,
    /// each in an isolated git worktree (your working tree is untouched)
    Swarm {
        /// The task to give every candidate
        task: String,
        /// Comma-separated models to race
        #[arg(long, default_value = "gemma4:26b,gemma4:12b")]
        models: String,
        /// Also run each model at temperature 0.8 as an extra candidate
        #[arg(long)]
        explore: bool,
        /// Referee model that scores the candidates' diffs and recommends a
        /// winner after the race (e.g. qwen3.6:35b or anthropic/claude-sonnet-5)
        #[arg(long)]
        judge: Option<String>,
        /// Plain streaming output instead of the interactive TUI
        #[arg(long)]
        no_tui: bool,
    },
    /// Apply a swarm candidate's patch to your working tree
    Merge {
        /// Candidate name as shown by swarm (e.g. 0-gemma4-26b)
        name: String,
        /// Remove all swarm worktrees afterwards
        #[arg(long)]
        cleanup: bool,
    },
    /// Update rift to the latest release
    Update,
    /// Agent Client Protocol server on stdio: lets ACP editors (Zed,
    /// JetBrains, Neovim, …) drive rift with no rift-specific extension.
    /// See docs/ACP.md
    Acp,
    /// Config utilities (schema migration)
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// GitHub integration (self-hosted `/rift` issue-comment workflow)
    Github {
        #[command(subcommand)]
        action: GithubAction,
    },
}

#[derive(Subcommand, Debug)]
enum GithubAction {
    /// Write .github/workflows/rift.yml into this repo: maintainers comment
    /// `/rift <task>` on an issue/PR and a runner you control works the task
    /// against your model server, then opens a PR with the result
    Install,
}

#[derive(Subcommand, Debug)]
enum ConfigAction {
    /// Rewrite the config to schema v2 — deprecated bash_allow/bash_deny
    /// globs become Bash(...) rules. Backs up the original first.
    Migrate {
        /// Print what would change without writing anything
        #[arg(long)]
        dry_run: bool,
        /// Migrate the project .rift.json instead of the user config
        #[arg(long)]
        project: bool,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    if cli.version {
        // Same first line clap printed before (the homebrew formula's test
        // greps for it); the nudge reads only the 24h check cache, so an
        // offline machine never stalls here.
        println!("rift {}", env!("CARGO_PKG_VERSION"));
        if let Some(latest) = update::cached_newer(env!("CARGO_PKG_VERSION")) {
            println!("update available: v{latest} — run `rift update`");
        }
        return Ok(());
    }

    // `rift config migrate` runs BEFORE the normal config load — a config
    // broken enough to need migrating must not block the migrator.
    if let Some(Cmd::Config { action }) = &cli.cmd {
        let ConfigAction::Migrate { dry_run, project } = action;
        let path = if *project {
            std::env::current_dir()?.join(".rift.json")
        } else {
            rift_core::config::user_config_path()
        };
        println!(
            "{}",
            rift_core::config::migrate_config_file(&path, *dry_run)?
        );
        return Ok(());
    }

    // `rift github install` is git-only — no config, no model server; it
    // also runs before the config load so a broken config can't block it.
    if let Some(Cmd::Github { action }) = &cli.cmd {
        let GithubAction::Install = action;
        return github::install();
    }

    // `rift acp` builds one agent per ACP session, each in the working
    // directory the editor names — so it dispatches before anything is
    // resolved against this process's own cwd.
    if matches!(cli.cmd, Some(Cmd::Acp)) {
        let host = AcpSessions { cli: Arc::new(cli) };
        return acp::run_stdio(Arc::new(host)).await;
    }

    let cwd = std::env::current_dir()?;
    let settings = resolve_settings(&cli, &cwd)?;
    run_cli(cli, cwd, settings).await
}

/// What the CLI flags and the config files resolve to for one working
/// directory: the server, the model and the turn budgets.
struct Settings {
    config: Config,
    /// The file `/config edit` opens: highest-precedence existing one.
    config_path: Option<PathBuf>,
    host: String,
    /// The bare model name the provider is asked for.
    model: String,
    /// The addressable form (provider prefix intact).
    model_addr: String,
    client: Arc<dyn Provider>,
    provider_routed: bool,
    explicit_ctx: Option<u64>,
    num_ctx: u64,
    temp: f64,
    effort: Option<String>,
    max_iterations: usize,
}

/// Resolve [`Settings`] for `cwd` (whose project `.rift.json` joins the user
/// config). `rift acp` runs this once per session, with the session's cwd.
fn resolve_settings(cli: &Cli, cwd: &std::path::Path) -> Result<Settings> {
    // Load config up front so it can supply defaults for host/model. Precedence
    // for each: CLI flag > env var (clap folds both into `cli`) > config file >
    // built-in default — so `rift` with no flags uses your configured server.
    let loaded = Config::load(cwd)?;
    // No "config: …" provenance line at startup — it's noise before every
    // launch; `/config` in the TUI shows which files loaded. Warnings still
    // print (a malformed config must not fail silently).
    for w in &loaded.warnings {
        eprintln!("warning: {w}");
    }
    let config = loaded.config;
    // The file `/config edit` opens: highest-precedence existing one.
    let config_path = loaded.paths.last().cloned();
    let host = cli
        .host
        .clone()
        .or_else(|| config.host.clone())
        .unwrap_or_else(|| "http://localhost:11434".to_string());
    let model = cli
        .model
        .clone()
        .or_else(|| config.model.clone())
        .unwrap_or_else(|| "gemma4:26b".to_string());
    let explicit_ctx = cli.num_ctx.or(config.num_ctx);
    let num_ctx = explicit_ctx.unwrap_or(32_768);
    let temp = cli.temp.or(config.temperature).unwrap_or(0.2);
    let effort = cli.effort.clone().or_else(|| config.effort.clone());
    if let Some(e) = &effort {
        if !rift_core::EFFORT_LEVELS.contains(&e.as_str()) {
            bail!(
                "unknown effort '{e}' — use one of: {}",
                rift_core::EFFORT_LEVELS.join(", ")
            );
        }
    }
    let max_iterations = cli.max_iterations.or(config.max_iterations).unwrap_or(40);

    // A `provider/model` string routes through a configured provider; otherwise
    // the default Ollama server at `host`. `model` becomes the bare model name;
    // the addressable form (prefix intact) is what /model, /restart and the
    // status line carry.
    let model_addr = model.clone();
    let (client, model) = build_provider(&model, &host, &config.providers);
    // Routed through a non-Ollama provider (prefix or an OpenAI-style /v1
    // host): num_ctx is rift's internal budget only (never sent to the
    // server), so adopting a larger server-reported context is free. On
    // Ollama, num_ctx sizes the server's KV cache — there the conservative
    // default stands unless the user raises it.
    let provider_routed = model != model_addr || host.trim_end_matches('/').ends_with("/v1");
    Ok(Settings {
        config,
        config_path,
        host,
        model,
        model_addr,
        client,
        provider_routed,
        explicit_ctx,
        num_ctx,
        temp,
        effort,
        max_iterations,
    })
}

/// Everything `rift` does outside `rift acp`: the subcommands, then one
/// agent for this process's cwd handed to the TUI, a headless run or serve.
async fn run_cli(mut cli: Cli, cwd: PathBuf, settings: Settings) -> Result<()> {
    // Subcommands bypass the single-model preflight (swarm preflights each
    // candidate itself; merge is git-only).
    match &cli.cmd {
        Some(Cmd::Swarm {
            task,
            models,
            explore,
            judge,
            no_tui,
        }) => {
            let cfg_base = AgentConfig {
                model: String::new(), // set per candidate
                num_ctx: settings.num_ctx,
                temperature: Some(settings.temp),
                max_iterations: settings.max_iterations,
                think: None,
                effort: settings.effort.clone(),
                always_task: true,
            };
            let factory = provider_factory(&settings.host, &settings.config.providers);
            return run_swarm_cli(
                factory,
                cfg_base,
                task,
                models,
                *explore,
                swarm_ui::JudgeSetup {
                    model: judge.clone(),
                    typesafe: rift_core::typesafe_client(&settings.config).map(std::sync::Arc::new),
                },
                SwarmDisplay {
                    no_tui: *no_tui,
                    notify: settings.config.notify.unwrap_or_default(),
                },
                settings.config.permissions.sandbox_policy(),
            )
            .await;
        }
        Some(Cmd::Merge { name, cleanup }) => {
            let swarm = Swarm::discover(&std::env::current_dir()?).await?;
            swarm.apply_patch(name).await?;
            println!("applied patch '{name}' to {}", swarm.root().display());
            if *cleanup {
                let n = swarm.cleanup_all().await?;
                println!("removed {n} worktree(s)");
            }
            return Ok(());
        }
        Some(Cmd::Update) => {
            print!(
                "{}",
                update::self_update(env!("CARGO_PKG_VERSION"))
                    .await?
                    .cli_banner()
            );
            return Ok(());
        }
        // Handled before the config load; a broken config must not block them.
        Some(Cmd::Config { .. }) | Some(Cmd::Github { .. }) | Some(Cmd::Acp) => {
            unreachable!("config/github/acp subcommands return early")
        }
        None => {}
    }

    let mut built = build_agent(&cli, &cwd, settings, None).await?;

    // Session: resume an existing file or start a new one.
    let resume_path = if let Some(p) = cli.resume.take() {
        Some(p)
    } else if cli.cont {
        let latest = SessionStore::latest()?;
        if latest.is_none() {
            eprintln!("no previous session found; starting fresh");
        }
        latest
    } else {
        None
    };
    let (store, resumed_messages) = open_session(&mut built.agent, resume_path)?;
    run_frontend(cli, cwd, built, store, resumed_messages).await
}

/// What `rift acp` adds to an agent build: the editor's own MCP servers,
/// and whether its client can show a question (the `ask_user` tool).
struct AcpBuild {
    ask_user: bool,
    mcp: Vec<(String, rift_core::mcp::McpServerConfig)>,
}

/// A built agent plus what its frontend needs alongside it.
struct Built {
    agent: Agent,
    ask_rx: mpsc::UnboundedReceiver<AskRequest>,
    skills: Vec<rift_core::Skill>,
    plugins: Vec<rift_core::Plugin>,
    mcp_status: Vec<(String, usize)>,
    config: Config,
    config_path: Option<PathBuf>,
    host: String,
    model: String,
    model_addr: String,
}

/// Build the agent for `cwd`: preflight the model, then wire tools, MCP
/// servers, permissions, plugins, hooks, skills and sub-agents. One function
/// for every frontend, so the TUI, headless runs, serve and each ACP session
/// (`acp` = Some) get the same agent under the same permission rules.
async fn build_agent(
    cli: &Cli,
    cwd: &std::path::Path,
    settings: Settings,
    acp: Option<AcpBuild>,
) -> Result<Built> {
    let Settings {
        config,
        config_path,
        host,
        model,
        model_addr,
        client,
        provider_routed,
        explicit_ctx,
        num_ctx,
        temp,
        effort,
        max_iterations,
    } = settings;
    let cwd = cwd.to_path_buf();
    // "rift needs you" signals (bell + desktop notification) — TUI only;
    // headless, --serve and ACP runs never prompt here. Created before the
    // model preflight so its clock starts near launch: the startup trust
    // prompts measure "is the user still here?" from it.
    let startup_notify = notify::Startup::new(config.notify.unwrap_or_default(), &cwd);
    // Preflight: check the server is reachable and the model supports tools.
    // In the interactive TUI this is non-fatal — open anyway and let the user
    // recover with /host and /model. Headless (-p) runs still bail, since there
    // is no interactive way to fix the server/model there.
    // --serve is machine-driven: no terminal prompts (stdin belongs to the
    // protocol), but questions/approvals still flow — as JSON ask events.
    // `rift acp` is machine-driven the same way (approvals flow as ACP
    // permission requests), and -p/--serve mean nothing there.
    let interactive = cli.prompt.is_none() && !cli.serve && acp.is_none();
    let serve = cli.serve && acp.is_none();
    let show = match client.show(&model).await {
        Ok(s) => Some(s),
        // An editor opens its agent panel before anyone has started the
        // model server: the session opens anyway, and a prompt sent while
        // the server is still down fails with the connection error.
        Err(e) if acp.is_some() => {
            eprintln!("warning: cannot reach {host} or model '{model}' missing: {e}");
            None
        }
        Err(e) if interactive => {
            eprintln!("warning: cannot reach Ollama at {host} or model '{model}' missing: {e}");
            eprintln!(
                "opening anyway — use /host to set a reachable server, then /model to pick a model"
            );
            None
        }
        Err(e) => bail!("cannot reach Ollama at {host} or model '{model}' missing: {e}"),
    };
    if let Some(show) = &show {
        if !show.supports("tools") {
            if interactive {
                eprintln!(
                    "warning: model '{model}' lacks the 'tools' capability — switch with /model"
                );
            } else {
                bail!("model '{model}' does not have the 'tools' capability; pick a tools-capable model");
            }
        }
    }
    // Thinking mode is known only if we reached the model; otherwise leave it on
    // auto (None) until the user selects one with /model.
    let think = match &show {
        Some(s) => (!s.supports("thinking")).then_some(false),
        None => None,
    };
    /// Auto-adopted context budget ceiling for provider-routed models. Big
    /// hosted contexts (DeepSeek 500k, Gemini 1M) would let history grow so
    /// large that every request re-sends hundreds of KB — 128k is generous
    /// without that; an explicit --num-ctx/config value overrides freely.
    const ADOPT_CTX_MAX: u64 = 131_072;
    let num_ctx = match show.as_ref().and_then(|s| s.context_length()) {
        Some(max_ctx) => {
            if num_ctx > max_ctx {
                eprintln!(
                    "warning: num_ctx {num_ctx} exceeds model max {max_ctx}; using {max_ctx}"
                );
            }
            if provider_routed && explicit_ctx.is_none() && max_ctx > num_ctx {
                let adopted = max_ctx.min(ADOPT_CTX_MAX);
                eprintln!(
                    "context: model reports {max_ctx} tokens — using {adopted} as the working budget \
                     (--num-ctx overrides)"
                );
                adopted
            } else {
                num_ctx.min(max_ctx)
            }
        }
        None => num_ctx,
    };

    let cfg = AgentConfig {
        model: model.clone(),
        num_ctx,
        temperature: Some(temp),
        max_iterations,
        think,
        effort,
        always_task: cli.prompt.is_some() && acp.is_none(),
    };

    // MCP servers + permission policy come from the config loaded up top.
    // Entries from a *project* .rift.json spawn arbitrary commands and the
    // file may have arrived inside a cloned repo — require one-time approval
    // (remembered in the user-level trust store) before running them. User
    // config entries run without prompting.
    let mut registry = ToolRegistry::standard();
    let mut mcp_status: Vec<(String, usize)> = vec![];
    let user_mcp = config.mcp.iter().map(|(n, s)| (n, s, false));
    let project_mcp = config.project_mcp.iter().map(|(n, s)| (n, s, true));
    // The editor's own MCP servers (ACP `mcpServers`): configured by the
    // user in their editor, so they start like user-config entries.
    let client_mcp = acp
        .iter()
        .flat_map(|a| a.mcp.iter())
        .map(|(n, s)| (n, s, false));
    for (name, server_cfg, from_project) in user_mcp.chain(project_mcp).chain(client_mcp) {
        if from_project && !rift_core::mcp_entry_trusted(name, server_cfg) {
            let cmdline = server_cfg.target();
            if interactive && confirm_mcp(name, cmdline.trim(), &startup_notify) {
                if let Err(e) = rift_core::trust_mcp_entry(name, server_cfg) {
                    eprintln!("warning: could not persist MCP approval: {e:#}");
                }
            } else {
                let hint = if interactive {
                    format!(" (/mcp trust {name} to enable it)")
                } else {
                    " (approve it in an interactive session, or move it to the user config)".into()
                };
                eprintln!(
                    "mcp '{name}' skipped: defined in project .rift.json and not yet trusted{hint}"
                );
                continue;
            }
        }
        match McpClient::spawn(name, server_cfg).await {
            Ok(mcp) => match mcp.list_tools().await {
                Ok(tools) => {
                    let count = tools.len();
                    for info in tools {
                        registry.register(Box::new(McpTool::new(mcp.clone(), info)));
                    }
                    mcp_status.push((name.clone(), count));
                    eprintln!("mcp '{name}': {count} tool(s) registered");
                }
                Err(e) => eprintln!("warning: mcp '{name}' tools/list failed: {e:#}"),
            },
            Err(e) => eprintln!("warning: mcp '{name}' failed to start: {e:#}"),
        }
    }

    // Elicitation: in interactive mode the model gets an ask_user tool wired
    // to the TUI; headless runs stay non-interactive (no tool registered).
    // Approval defaults ON (the Claude Code model): interactive sessions ask
    // before write/edit/bash, with per-command "always allow" tracking.
    // `"approve": false` in the user config or /yolo opts out; --approve and
    // a project `"approve": true` force it on.
    let approve = cli.approve || config.permissions.approve_effective();
    let mut ctx =
        ToolCtx::with_extra_deny(&cwd, &config.permissions.bash_deny).with_approval(approve);
    for warning in ctx.set_permissions(&config.permissions) {
        eprintln!("warning: {warning}");
    }
    if let Some(w) = &config.permissions.bash_wrapper {
        eprintln!("sandbox wrapper: every bash command routes through `{w}`");
    }
    ctx.set_bash_wrapper(config.permissions.bash_wrapper.clone());
    // The built-in sandbox policy rode in with set_permissions above. Say
    // at startup what it amounts to on this machine — in every mode,
    // headless and --serve included, since those have no /permissions to
    // ask. A sandbox that is set but not in effect (unavailable here, or
    // displaced by the wrapper) gets its full explanation.
    if ctx.sandbox_policy().enabled() {
        let status = ctx.sandbox_status();
        if status.problem {
            eprintln!("warning: {}", status.lines().join("\n"));
        } else {
            eprintln!("{}", status.headline);
        }
    }
    if let Some(u) = &config.search_url {
        eprintln!("web search: {u}");
    }
    ctx.set_search_url(config.search_url.clone());
    // TypeSafe System One: powers the `decide` tool and the `jev` swarm
    // judge. Absent key = both stay inert, never an error at call time.
    let typesafe = rift_core::typesafe_client(&config).map(std::sync::Arc::new);
    if let Some(ts) = &typesafe {
        eprintln!("typed decisions: {} ({})", ts.base_url(), ts.model());
    }
    ctx.set_typesafe(typesafe.clone());
    app::set_config_editor(config.editor.clone());
    let (ask_tx, ask_rx) = mpsc::unbounded_channel::<AskRequest>();
    if interactive || serve || acp.is_some() {
        ctx = ctx.with_interaction(ask_tx);
        // An ACP client that cannot show a question gets no ask_user tool;
        // approvals still reach it, as permission requests.
        if acp.as_ref().is_none_or(|a| a.ask_user) {
            registry.register(Box::new(AskUserTool));
        }
        if approve {
            eprintln!(
                "approval: write/edit/bash ask first ({} allow rule(s) skip the prompt; /yolo stops asking)",
                ctx.user_allow_patterns().len()
            );
        }
    } else if cli.approve || config.permissions.approve == Some(true) {
        eprintln!("note: approval mode needs the interactive TUI; running headless without it");
    }

    // Plugins (the 2.0 platform, on by default): commands ride the skill
    // machinery, tools register into the registry (project-plugin tools
    // behind the same one-time trust as hooks), hooks join the post_edit
    // flow below, themes and user-plugin prompt targets load in their own
    // modules. See rift-core/src/plugins.rs for the full security model.
    let plugins = rift_core::load_plugins(&cwd);
    if !plugins.is_empty() {
        for w in rift_core::register_plugin_tools(&mut registry, &plugins, &|p| {
            let key = rift_core::plugins::trust_key(p);
            if rift_core::config::hook_trusted(&key) {
                return true;
            }
            if interactive && confirm_plugin(&p.name, p.tools.len(), &startup_notify) {
                if let Err(e) = rift_core::config::trust_hook(&key) {
                    eprintln!("warning: could not persist plugin approval: {e:#}");
                }
                return true;
            }
            false
        }) {
            eprintln!("warning: {w}");
        }
        eprintln!(
            "plugins: {}",
            plugins
                .iter()
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }

    // post_edit hooks: user-config entries apply as-is; project entries
    // execute commands from a possibly-cloned repo, so each needs one-time
    // trust (same model as project MCP servers). Plugin hooks follow the
    // same line: user plugins as-is, project plugins through the prompt.
    let mut post_edit_hooks = config.hooks.post_edit.clone();
    let plugin_hooks = plugins
        .iter()
        .flat_map(|p| p.hooks.post_edit.iter().map(move |h| (p.project, h)));
    let project_hook_entries = config.project_hooks.post_edit.iter().map(|h| (true, h));
    for (from_project, hook) in project_hook_entries.chain(plugin_hooks) {
        // User-side entries (config or user plugin) are the user's own
        // machine — no prompt; project-side ones need the trust flow.
        if !from_project || rift_core::config::hook_trusted(hook) {
            post_edit_hooks.push(hook.clone());
        } else if interactive && confirm_hook(hook, &startup_notify) {
            if let Err(e) = rift_core::config::trust_hook(hook) {
                eprintln!("warning: could not persist hook approval: {e:#}");
            }
            post_edit_hooks.push(hook.clone());
        } else {
            eprintln!("project post_edit hook skipped (not trusted): {hook}");
        }
    }
    post_edit_hooks.dedup();
    if !post_edit_hooks.is_empty() {
        eprintln!("post-edit hooks: {}", post_edit_hooks.join(" · "));
    }
    ctx.set_post_edit_hooks(&post_edit_hooks);

    // LSP diagnostics: language servers spawn lazily on the first edit of a
    // matching file; a missing binary just means no diagnostics. `/lsp`
    // shows the registry; `"lsp": false` in config turns it off.
    ctx.set_lsp(rift_core::LspManager::from_config(&cwd, config.lsp.clone()));

    // Working-tree snapshots: what lets /undo and /rewind put back bash-made
    // changes too. A shadow git repository under the user data dir — never
    // the project's own .git. On when the project is a git repository (its
    // ignore rules bound what gets copied) unless `"snapshots": false`;
    // `true` also covers a non-git directory. Headless runs end with their
    // one turn, so there is nothing to undo into — they skip it.
    if (interactive || cli.serve) && config.snapshots != Some(false) {
        let forced = config.snapshots == Some(true);
        let opened = match rift_core::paths::data_dir() {
            Some(data) => {
                let mut opts = rift_core::SnapshotOptions::new(data.join("rift/snapshots"));
                opts.force = forced;
                rift_core::Snapshots::open(&cwd, opts)
            }
            None => Err(rift_core::snapshot::Unavailable::Failed(
                "no home directory to keep them in".into(),
            )),
        };
        match opened {
            Ok(snapshots) => {
                eprintln!(
                    "snapshots: /undo and /rewind also restore bash-made changes under {} \
                     (ignored files excluded)",
                    snapshots.root().display()
                );
                // The first snapshot of a project hashes the whole tree —
                // do it now, in the background, not inside the first turn.
                snapshots.prewarm();
                ctx.enable_snapshots(snapshots);
            }
            // The default outside a git repository: stay quiet, stay off.
            Err(rift_core::snapshot::Unavailable::NotARepository) if !forced => {}
            Err(why) => eprintln!(
                "snapshots: off ({why}) — /undo and /rewind cover write/edit changes only"
            ),
        }
    }

    let (mut prompt_text, guide_files) = rift_core::system_prompt_with_guide(&model, &cwd);
    if !guide_files.is_empty() {
        eprintln!("loaded project context: {}", guide_files.join(", "));
    }

    // Skills (Agent Skills standard): listed in the system prompt, bodies
    // loaded on demand via the skill tool or /skill:<name>. Plugin commands
    // join them — same palette, same listing to the model.
    let mut skills = rift_core::load_skills(&cwd);
    for c in rift_core::commands_as_skills(&plugins) {
        if !skills.iter().any(|s| s.name == c.name) {
            skills.push(c);
        }
    }
    skills.sort_by(|a, b| a.name.cmp(&b.name));
    if !skills.is_empty() {
        prompt_text.push_str(&rift_core::skills_prompt_section(&skills));
        registry.register(Box::new(rift_core::SkillTool::new(skills.clone())));
        eprintln!(
            "skills: {}",
            skills
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }

    // Sub-agents: the agent tool needs a provider handle to build child
    // agents. Installed on the root ctx only — children get a bare ctx, so
    // delegation stays one level deep. run_turn refreshes client/cfg, so
    // later /model and /host switches carry over; the factory + roles let
    // individual tasks run on OTHER models (config `models` role map).
    let personas = rift_core::subagent::load_personas(&cwd);
    if !personas.is_empty() {
        eprintln!(
            "agent personas: {}",
            personas
                .iter()
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    ctx.set_subagent(rift_core::SubAgentHandle {
        client: client.clone(),
        cfg: cfg.clone(),
        factory: Some(provider_factory(&host, &config.providers)),
        roles: config.models.clone(),
        personas: personas.clone(),
    });
    registry.register(Box::new(rift_core::AgentTool));
    // Multi-model workflows are opt-in: the model only hears about roles
    // that are actually configured.
    if !config.models.is_empty() {
        let mut roles: Vec<String> = config
            .models
            .iter()
            .map(|(k, v)| format!("{k} = {v}"))
            .collect();
        roles.sort();
        prompt_text.push_str(&format!(
            "\n\nModel roles available for delegated tasks (the agent tool accepts model=\"<role>\" \
             per task): {}. Route mechanical work (implementing a written spec, running tests) to \
             cheaper roles; keep research, specs, and review on the stronger model.",
            roles.join(", ")
        ));
    }
    if !personas.is_empty() {
        let listed: Vec<String> = personas
            .iter()
            .map(|p| format!("{} ({})", p.name, p.description))
            .collect();
        prompt_text.push_str(&format!(
            "\n\nAgent personas available for delegated tasks (the agent tool accepts agent=\"<name>\" \
             per task): {}.",
            listed.join("; ")
        ));
    }

    let mut agent = Agent::new(client, cfg, registry, ctx, prompt_text);

    // Opt-in turn traces (--trace / RIFT_TRACE). A bad path is a warning,
    // not a startup failure — tracing must never block actual work.
    if let Some(path) = &cli.trace {
        match rift_core::TraceWriter::new(path) {
            Ok(w) => {
                eprintln!("tracing turns to {}", path.display());
                agent.set_trace(Some(w));
            }
            Err(e) => eprintln!("warning: turn tracing disabled: {e:#}"),
        }
    }

    Ok(Built {
        agent,
        ask_rx,
        skills,
        plugins,
        mcp_status,
        config,
        config_path,
        host,
        model,
        model_addr,
    })
}

/// Start a new session file, or resume `resume_path` into `agent`. Returns
/// the store and the resumed history (empty for a new session).
fn open_session(
    agent: &mut Agent,
    resume_path: Option<PathBuf>,
) -> Result<(SessionStore, Vec<rift_ollama::Message>)> {
    let (store, resumed_messages) = match resume_path {
        Some(path) => {
            // Lenient on purpose: /restart resumes a session that may not
            // have saved a turn yet (files are reserved empty at startup),
            // and a corrupt autosave must not brick startup.
            let (store, mut messages, notice) = SessionStore::resume(path);
            if let Some(n) = notice {
                eprintln!("{n}");
            }
            if messages
                .first()
                .is_some_and(|m| m.role == rift_ollama::Role::System)
            {
                // Keep the freshly composed system prompt (cwd may have changed).
                messages[0] = agent.messages[0].clone();
            }
            if !messages.is_empty() {
                // Hidden context note indexing the prior exploration (files
                // read/edited), so the model builds on what it already
                // learned instead of re-exploring the project. Frontends
                // hide "[system]" user messages, so it never renders.
                if let Some(brief) = rift_core::session::resume_brief(&messages) {
                    messages.push(rift_ollama::Message::user(brief));
                }
                agent.messages = messages.clone();
                eprintln!(
                    "resumed session {} ({} messages)",
                    store.path().display(),
                    messages.len()
                );
            }
            (store, messages)
        }
        None => (SessionStore::create()?, vec![]),
    };
    Ok((store, resumed_messages))
}

/// Where `rift acp` gets its sessions: each one is built by the same
/// functions as any other launch, for the directory the editor names — so
/// an ACP session reads the same config and runs under the same permission
/// rules, approval mode and deny list as `rift` started there.
struct AcpSessions {
    cli: Arc<Cli>,
}

impl acp::Host for AcpSessions {
    fn open(&self, spec: acp::SessionSpec) -> acp::OpenFuture {
        let cli = self.cli.clone();
        Box::pin(async move {
            let resume_path = match &spec.load {
                Some(id) => Some(saved_session_path(id).ok_or(acp::OpenError::NotFound)?),
                None => None,
            };
            let settings = resolve_settings(&cli, &spec.cwd)?;
            let build = AcpBuild {
                ask_user: spec.ask_user,
                mcp: spec.mcp,
            };
            let mut built = build_agent(&cli, &spec.cwd, settings, Some(build)).await?;
            let (store, resumed) = open_session(&mut built.agent, resume_path)?;
            Ok(acp::SessionParts {
                agent: built.agent,
                store,
                ask_rx: built.ask_rx,
                skills: built.skills,
                resumed,
            })
        })
    }

    fn list(&self) -> Vec<acp::SessionEntry> {
        serve::saved_sessions()
            .into_iter()
            .map(|s| acp::SessionEntry {
                id: acp::session_id(&s.path),
                cwd: s.cwd,
                title: s.title,
                updated_at: s.saved_at,
            })
            .collect()
    }
}

/// The saved session with this ACP id (its file's stem). Looked up in the
/// store's own listing, so an id can never name a file outside it.
fn saved_session_path(id: &str) -> Option<PathBuf> {
    SessionStore::list()
        .ok()?
        .into_iter()
        .find(|p| acp::session_id(p) == id)
}

/// Hand a built agent to the frontend the flags ask for: serve, a headless
/// `-p` run, or the TUI.
async fn run_frontend(
    cli: Cli,
    cwd: PathBuf,
    built: Built,
    store: SessionStore,
    resumed_messages: Vec<rift_ollama::Message>,
) -> Result<()> {
    let Built {
        mut agent,
        ask_rx,
        skills,
        plugins,
        mcp_status,
        config,
        config_path,
        host,
        model,
        model_addr,
    } = built;
    // Theme: config-selected, defaulting to dark; unknown names warn and fall
    // back rather than failing startup. Built-ins first, then custom JSON
    // themes from ~/.config/rift/themes/ and plugin themes/ dirs.
    let ui_theme = match config.theme.as_deref() {
        None => theme::DARK,
        Some(name) => theme::resolve(name, &cwd).unwrap_or_else(|| {
            eprintln!(
                "warning: unknown theme '{name}' (available: {}); using dark",
                theme::names().join(", ")
            );
            theme::DARK
        }),
    };

    if cli.serve {
        // Project plugins whose tools were skipped at startup (no stdin to
        // ask on): serve offers them as ask events instead, so the consumer
        // can approve and have the tools register live.
        let pending_plugins = rift_core::plugins::pending_project_tools(&plugins, &|p| {
            rift_core::config::hook_trusted(&rift_core::plugins::trust_key(p))
        });
        return serve::run_serve(
            agent,
            store,
            ask_rx,
            model_addr,
            resumed_messages,
            skills,
            pending_plugins,
            host,
            config.providers.clone(),
        )
        .await;
    }

    match cli.prompt {
        Some(mut prompt) => {
            // --attach: images ride as base64 to vision-capable models;
            // text files append their (capped) content to the prompt.
            let mut images = Vec::new();
            for path in &cli.attach {
                let name = path.display();
                if let Some(mime) = app::image_media_type(path) {
                    let (url, kb) = app::read_image_data_url(path, mime)
                        .with_context(|| format!("attaching {name}"))?;
                    eprintln!("attached image {name} ({kb} KB — needs a vision-capable model)");
                    images.push(url);
                } else {
                    let content = std::fs::read_to_string(path).with_context(|| {
                        format!("attaching {name} (binary non-image files aren't supported)")
                    })?;
                    let capped: String = content.chars().take(24_000).collect();
                    let note = if capped.len() < content.len() {
                        " (truncated)"
                    } else {
                        ""
                    };
                    eprintln!(
                        "attached file {name} ({} chars{note})",
                        capped.chars().count()
                    );
                    prompt.push_str(&format!("\n\n[attached file {name}{note}]\n{capped}"));
                }
            }
            if !images.is_empty() {
                agent.attach_images(images);
            }
            let rates = pricing::lookup(&model, &config.pricing);
            run_headless(agent, prompt, store, rates, cli.output_format == "json").await
        }
        None => {
            let restart = app::run_tui(
                agent,
                app::TuiOptions {
                    model: model_addr,
                    store,
                    resumed: resumed_messages,
                    mcp: mcp_status,
                    config_path,
                    ask_rx,
                    skills,
                    host: host.clone(),
                    host_pinned: cli.host.is_some(),
                    model_pinned: cli.model.is_some(),
                    providers: config.providers.clone(),
                    pricing: config.pricing.clone(),
                    theme: ui_theme,
                    notify: config.notify.unwrap_or_default(),
                },
            )
            .await?;
            match restart {
                Some(spec) => restart_process(spec),
                None => Ok(()),
            }
        }
    }
}

/// The tail end of /restart: relaunch the (possibly just-updated) binary
/// resuming the same session. A true exec on Unix (same PID and terminal);
/// spawn-and-wait elsewhere so the shell keeps normal job semantics.
/// The relaunch arguments for a restart spec. Host/model flags appear only
/// when pinned (see RestartSpec) — otherwise the relaunch re-reads config,
/// so "edit config, /restart" applies the edit.
fn restart_args(spec: &app::RestartSpec) -> Vec<std::ffi::OsString> {
    let mut args: Vec<std::ffi::OsString> = vec![];
    if let Some(host) = &spec.host {
        args.push("--host".into());
        args.push(host.into());
    }
    if let Some(model) = &spec.model {
        args.push("--model".into());
        args.push(model.into());
    }
    args.push("--resume".into());
    args.push(spec.session.clone().into());
    args
}

/// The binary `/restart` should relaunch, given what `current_exe()` reported.
///
/// On Linux `current_exe()` is `readlink("/proc/self/exe")`, and once the
/// running image's inode is unlinked the kernel appends `" (deleted)"` to
/// that link — which is exactly what `/update` does when it renames the new
/// binary over the old one. Exec'ing `…/rift (deleted)` fails with ENOENT, so
/// the one flow /restart advertises (pick up an update) was the one that
/// broke, dropping the user to a shell with their session unresumed.
///
/// Stripping is deliberately conditional: only when the reported path is gone
/// AND the stripped one exists. A binary genuinely named `foo (deleted)` still
/// launches, and a path that resolves to nothing is returned untouched so the
/// exec error names what was actually tried.
fn restart_exe(reported: PathBuf) -> PathBuf {
    if reported.exists() {
        return reported;
    }
    let stripped = reported
        .to_str()
        .and_then(|s| s.strip_suffix(" (deleted)"))
        .map(PathBuf::from);
    match stripped {
        Some(p) if p.exists() => p,
        _ => reported,
    }
}

fn restart_process(spec: app::RestartSpec) -> Result<()> {
    let exe = restart_exe(std::env::current_exe()?);
    eprintln!("restarting rift — resuming {}", spec.session.display());
    let mut cmd = std::process::Command::new(exe);
    cmd.args(restart_args(&spec));
    // A failed relaunch used to end the conversation with a bare io error,
    // leaving the session on disk and no hint that it is recoverable. Say how.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // exec only returns on failure.
        Err(anyhow::anyhow!(
            "restart failed: {} — your session is safe; resume it with:\n  rift --resume {}",
            cmd.exec(),
            spec.session.display()
        ))
    }
    #[cfg(not(unix))]
    {
        let status = cmd.status().with_context(|| {
            format!(
                "restart failed — your session is safe; resume it with:\n  rift --resume {}",
                spec.session.display()
            )
        })?;
        std::process::exit(status.code().unwrap_or(0));
    }
}

/// How `rift swarm` presents itself: plain streaming when `no_tui` (or
/// piped), else the TUI — which is the only one of the two that notifies.
struct SwarmDisplay {
    no_tui: bool,
    notify: notify::NotifyMode,
}

/// `rift swarm`: race N models on one task in parallel worktrees. Interactive
/// TUI by default on a terminal; plain streaming with --no-tui (or piped).
#[allow(clippy::too_many_arguments)] // one call site (main); a struct would just relocate the list
async fn run_swarm_cli(
    factory: rift_core::ProviderFactory,
    cfg_base: AgentConfig,
    task: &str,
    models: &str,
    explore: bool,
    judge: swarm_ui::JudgeSetup,
    display: SwarmDisplay,
    sandbox: rift_core::SandboxPolicy,
) -> Result<()> {
    let SwarmDisplay { no_tui, notify } = display;
    let swarm_ui::JudgeSetup {
        model: judge,
        typesafe,
    } = judge;
    const COLORS: [&str; 6] = [
        "\x1b[36m", "\x1b[35m", "\x1b[32m", "\x1b[33m", "\x1b[34m", "\x1b[31m",
    ];
    // Candidates run unattended: carry the sandbox policy to them, and say
    // up front what it amounts to (there is no /permissions here).
    if sandbox.enabled() {
        let status = rift_core::sandbox::status(&sandbox, None, &std::env::current_dir()?);
        if status.problem {
            eprintln!("warning: {}", status.lines().join("\n"));
        } else {
            eprintln!("{}", status.headline);
        }
    }
    let swarm = Swarm::discover(&std::env::current_dir()?)
        .await?
        .with_sandbox(sandbox);

    let mut candidates: Vec<Candidate> = models
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .enumerate()
        .map(|(i, m)| Candidate::from_model(m, i))
        .collect();
    if explore {
        let extra: Vec<Candidate> = candidates
            .iter()
            .map(|c| Candidate {
                name: format!("{}-hot", c.name),
                model: c.model.clone(),
                temperature: Some(0.8),
            })
            .collect();
        candidates.extend(extra);
    }
    if candidates.is_empty() {
        bail!("no models given");
    }

    use std::io::IsTerminal;
    if !no_tui && std::io::stdout().is_terminal() {
        return swarm_ui::run_swarm_tui(
            factory,
            cfg_base,
            swarm,
            candidates,
            task.to_string(),
            swarm_ui::JudgeSetup {
                model: judge,
                typesafe,
            },
            notify,
        )
        .await;
    }

    println!(
        "WarpDrive swarm: {} candidate(s) on task: {task}",
        candidates.len()
    );
    for (i, c) in candidates.iter().enumerate() {
        let color = COLORS[i % COLORS.len()];
        println!(
            "  {color}{}\x1b[0m = {} (temp {})",
            c.name,
            c.model,
            c.temperature.map_or("default".into(), |t| t.to_string())
        );
    }
    println!();

    let (tx, mut rx) = mpsc::unbounded_channel::<(usize, AgentEvent)>();
    let names: Vec<String> = candidates.iter().map(|c| c.name.clone()).collect();
    let printer = tokio::spawn(async move {
        while let Some((idx, ev)) = rx.recv().await {
            let color = COLORS[idx % COLORS.len()];
            let name = &names[idx];
            match ev {
                AgentEvent::ToolStart { name: tool, args } => {
                    let args: String = args.chars().take(100).collect();
                    println!("{color}[{name}]\x1b[0m → {tool} {args}");
                }
                AgentEvent::ToolResult { name: tool, ok, .. } => {
                    println!(
                        "{color}[{name}]\x1b[0m {} {tool}",
                        if ok { "✓" } else { "✗" }
                    );
                }
                AgentEvent::Warning(w) => println!("{color}[{name}]\x1b[0m \x1b[33m! {w}\x1b[0m"),
                AgentEvent::Info(i) => println!("{color}[{name}]\x1b[0m \x1b[2m· {i}\x1b[0m"),
                AgentEvent::Done(stats) => {
                    println!(
                        "{color}[{name}]\x1b[0m done: {} steps, {} out tok, {:.1}s",
                        stats.iterations,
                        stats.output_tokens,
                        stats.duration_ms as f64 / 1000.0
                    );
                }
                _ => {}
            }
        }
    });

    let cancel = CancellationToken::new();
    let outcomes = run_swarm(&factory, &cfg_base, &swarm, candidates, task, tx, &cancel).await;
    let _ = printer.await;

    println!("\n=== results ===");
    for (i, o) in outcomes.iter().enumerate() {
        let color = COLORS[i % COLORS.len()];
        println!(
            "\n{color}── {} ({})\x1b[0m",
            o.candidate.name, o.candidate.model
        );
        if let Some(err) = &o.error {
            println!("  ERROR: {err}");
        }
        if !o.summary.is_empty() {
            let s: String = o.summary.chars().take(400).collect();
            println!("  says: {s}");
        }
        match &o.patch_path {
            Some(p) => println!(
                "  changes:\n{}\n  patch: {}",
                indent(&o.diff_stat, "    "),
                p.display()
            ),
            None => println!("  changes: {}", o.diff_stat),
        }
    }

    if let Some(judge_model) = judge {
        println!("\n=== judge ({judge_model}) ===");
        match rift_core::judge_race(
            typesafe.as_deref(),
            &factory,
            &judge_model,
            cfg_base.num_ctx,
            task,
            &outcomes,
        )
        .await
        {
            Ok(v) => {
                println!("{}", v.text.trim());
                // Machine-parseable verdict line (the judge bench keys on it).
                println!("JUDGE: winner={}", v.winner.as_deref().unwrap_or("none"));
            }
            Err(e) => println!("judge failed: {e:#}"),
        }
    }

    println!("\napply a winner with: rift merge <name> [--cleanup]   (worktrees kept under .rift/worktrees/)");
    Ok(())
}

/// Startup y/N prompt for an untrusted project-config post_edit hook.
fn confirm_hook(command: &str, startup: &notify::Startup) -> bool {
    eprint!(
        "project .rift.json defines a post_edit hook: `{command}`\nit will run automatically after every \
         write/edit. Run and trust it on this machine? [y/N] "
    );
    read_yes(startup)
}

/// Startup y/N prompt for a project plugin that declares tools (commands
/// rift will execute on the model's behalf). Trust is remembered per exact
/// manifest — editing plugin.json re-prompts.
fn confirm_plugin(name: &str, tool_count: usize, startup: &notify::Startup) -> bool {
    eprint!(
        "project plugin '{name}' declares {tool_count} tool(s) — each runs a command from this \
         repo when the model calls it. Register and trust this manifest on this machine? [y/N] "
    );
    read_yes(startup)
}

/// Startup y/N prompt for an untrusted project-config MCP server. Runs before
/// the TUI takes over the terminal, so plain stdin is fine. Any error or
/// non-"y" answer counts as "no".
fn confirm_mcp(name: &str, cmdline: &str, startup: &notify::Startup) -> bool {
    eprint!("project .rift.json defines MCP server '{name}': `{cmdline}`\nrun it now and trust it on this machine? [y/N] ");
    read_yes(startup)
}

/// The shared tail of the startup trust prompts: with the question already
/// printed to stderr, signal that rift is waiting (see [`notify::Startup`]
/// for when that actually rings) and read the answer. Any error or non-"y"
/// answer counts as "no".
fn read_yes(startup: &notify::Startup) -> bool {
    use std::io::Write;
    let _ = std::io::stderr().flush();
    startup.prompt_waiting();
    let mut line = String::new();
    let read = std::io::stdin().read_line(&mut line);
    startup.answered();
    read.is_ok() && matches!(line.trim(), "y" | "Y" | "yes" | "YES")
}

fn indent(s: &str, pad: &str) -> String {
    s.lines()
        .map(|l| format!("{pad}{l}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// One-shot mode: prints the event stream to stdout. Used for scripting and
/// as the harness entry point for benchmarks.
async fn run_headless(
    mut agent: Agent,
    prompt: String,
    store: SessionStore,
    rates: Option<(f64, f64)>,
    json: bool,
) -> Result<()> {
    use std::io::Write;
    let (tx, mut rx) = mpsc::unbounded_channel::<AgentEvent>();
    let printer = tokio::spawn(async move {
        let mut in_thinking = false;
        // json mode: stdout is reserved for the final result object — all
        // streaming goes to stderr — and tool activity is collected for it.
        let mut tools: Vec<serde_json::Value> = vec![];
        while let Some(ev) = rx.recv().await {
            if json {
                match &ev {
                    AgentEvent::Content(c) => eprint!("{c}"),
                    AgentEvent::ToolStart { name, args } => eprintln!("\n→ {name} {args}"),
                    AgentEvent::ToolResult { name, ok, .. } => {
                        tools.push(serde_json::json!({"name": name, "ok": ok}));
                        eprintln!("{} {name}", if *ok { "✓" } else { "✗" });
                    }
                    AgentEvent::Warning(w) => eprintln!("! {w}"),
                    _ => {}
                }
                continue;
            }
            match ev {
                AgentEvent::Iteration(i) => {
                    if i > 1 {
                        println!();
                    }
                }
                AgentEvent::Thinking(t) => {
                    if !in_thinking {
                        eprint!("\x1b[2m[thinking] ");
                        in_thinking = true;
                    }
                    eprint!("{t}");
                }
                AgentEvent::Content(c) => {
                    if in_thinking {
                        eprintln!("\x1b[0m");
                        in_thinking = false;
                    }
                    print!("{c}");
                    // print! buffers until a newline — flush so streamed
                    // paragraphs appear as they arrive instead of at the end.
                    let _ = std::io::stdout().flush();
                }
                AgentEvent::ToolStart { name, args } => {
                    if in_thinking {
                        eprintln!("\x1b[0m");
                        in_thinking = false;
                    }
                    println!("\n\x1b[36m→ {name} {args}\x1b[0m");
                }
                AgentEvent::ToolResult { name, ok, preview } => {
                    let mark = if ok { "✓" } else { "✗" };
                    println!("\x1b[36m{mark} {name}\x1b[0m {preview}");
                }
                AgentEvent::EditDiff { path, diff, .. } => {
                    eprintln!("\x1b[2m✎ {path}\x1b[0m");
                    for l in &diff {
                        let color = match l.as_bytes().first() {
                            Some(b'+') => "\x1b[32m",
                            Some(b'-') => "\x1b[31m",
                            _ => "\x1b[2m",
                        };
                        eprintln!("{color}{l}\x1b[0m");
                    }
                }
                AgentEvent::Info(i) => eprintln!("\x1b[2m· {i}\x1b[0m"),
                AgentEvent::SubAgentStarted { tag, model, label } => {
                    eprintln!("\x1b[2m· ⧉ {tag} started ({model}): {label}\x1b[0m");
                }
                AgentEvent::SubAgentActivity { tag, text, .. } => {
                    eprintln!("\x1b[2m· [{tag}] {text}\x1b[0m");
                }
                AgentEvent::SubAgentFinished { tag, steps } => {
                    eprintln!("\x1b[2m· [{tag}] finished — {steps} step(s)\x1b[0m");
                }
                AgentEvent::Plan(items) => {
                    for (i, item) in items.iter().enumerate() {
                        eprintln!(
                            "\x1b[2m  {} {}. {}\x1b[0m",
                            if item.done { "[x]" } else { "[ ]" },
                            i + 1,
                            item.text
                        );
                    }
                }
                AgentEvent::Warning(w) => eprintln!("\n\x1b[33m! {w}\x1b[0m"),
                AgentEvent::TaskStarted { id, label } => {
                    eprintln!("\x1b[2m⚙ background task #{id} started: {label}\x1b[0m");
                }
                AgentEvent::TaskFinished { id, label, ok, .. } => {
                    let mark = if ok { "✓" } else { "✗" };
                    eprintln!("\x1b[2m⚙ background task #{id} {mark} finished: {label}\x1b[0m");
                }
                // Headless runs one turn and exits — no gauge to keep fresh,
                // and no input arrives mid-turn to queue.
                AgentEvent::Context { .. } | AgentEvent::QueuedDelivered { .. } => {}
                AgentEvent::Done(stats) => {
                    if in_thinking {
                        eprintln!("\x1b[0m");
                        in_thinking = false;
                    }
                    let recoveries = match stats.failures.model_failures() {
                        0 => String::new(),
                        n => format!(", {n} recoveries"),
                    };
                    let cost = rates
                        .map(|r| {
                            format!(
                                ", est. {}",
                                pricing::format_cost(pricing::cost(
                                    stats.billed_prompt_tokens,
                                    stats.output_tokens,
                                    r
                                ))
                            )
                        })
                        .unwrap_or_default();
                    println!(
                        "\n\x1b[2m[{} iterations, {} prompt tok, {} out tok, {:.1} tok/s, {:.1}s{recoveries}{cost}]\x1b[0m",
                        stats.iterations,
                        stats.prompt_tokens,
                        stats.output_tokens,
                        stats.tokens_per_sec,
                        stats.duration_ms as f64 / 1000.0
                    );
                }
            }
        }
        tools
    });

    // Background-task events (start/finish) surface through the same
    // printer channel, even between/after turns.
    agent.ctx().bg().set_notify(tx.clone());

    let cancel = CancellationToken::new();
    let stats = agent.run_turn(&prompt, &tx, &cancel).await?;
    let cwd = std::env::current_dir()?.display().to_string();
    store.save(&agent.cfg.model, &cwd, &agent.messages)?;
    let still_running = agent.ctx().bg().running_count();
    if still_running > 0 {
        eprintln!(
            "\x1b[33m! {still_running} background task(s) still running are terminated at exit \
             (headless runs end with the turn; use the TUI for work that outlives one)\x1b[0m"
        );
    }
    // The registry holds a clone of tx — release it BEFORE waiting for the
    // printer, or the channel never closes and the process hangs forever
    // after printing its final line (the v1.0.0–v1.0.3 headless zombie bug).
    agent.ctx().bg().clear_notify();
    drop(tx);
    let tools = printer.await.unwrap_or_default();
    if json {
        // The machine-readable result: everything a pipeline needs, on one
        // stdout line. `reply` is the final plain-text assistant message.
        let reply = agent
            .messages
            .iter()
            .rev()
            .find(|m| {
                m.role == rift_ollama::Role::Assistant
                    && m.tool_calls.is_empty()
                    && !m.content.trim().is_empty()
            })
            .map(|m| m.content.trim().to_string())
            .unwrap_or_default();
        let cost = rates.map(|r| pricing::cost(stats.billed_prompt_tokens, stats.output_tokens, r));
        let result = serde_json::json!({
            "model": agent.cfg.model,
            "reply": reply,
            "tools": tools,
            "stats": {
                "iterations": stats.iterations,
                "prompt_tokens": stats.prompt_tokens,
                "billed_prompt_tokens": stats.billed_prompt_tokens,
                "output_tokens": stats.output_tokens,
                "duration_ms": stats.duration_ms,
                "tokens_per_sec": stats.tokens_per_sec,
                "recoveries": stats.failures.model_failures(),
            },
            "estimated_cost_usd": cost,
            "session": store.path().display().to_string(),
        });
        println!("{result}");
    }
    // Update nudge for headless users too — stderr so pipelines parsing
    // stdout never see it, cache-only so offline runs never stall.
    if let Some(latest) = update::cached_newer(env!("CARGO_PKG_VERSION")) {
        eprintln!(
            "\x1b[2mrift v{latest} is available (current v{}) — run `rift update`\x1b[0m",
            env!("CARGO_PKG_VERSION")
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_pins_host_and_model_only_when_set() {
        // Nothing pinned: the relaunch re-reads config (the "edit config,
        // then /restart" flow) — only --resume is passed.
        let spec = app::RestartSpec {
            model: None,
            host: None,
            session: "s.json".into(),
        };
        let args = restart_args(&spec);
        assert_eq!(
            args,
            vec![std::ffi::OsString::from("--resume"), "s.json".into()]
        );

        // Pinned (CLI flag at launch, or /host - /model mid-session): the
        // flags ride along and outrank config, as before.
        let spec = app::RestartSpec {
            model: Some("vllm/deepseek".into()),
            host: Some("http://x:11434".into()),
            session: "s.json".into(),
        };
        let args = restart_args(&spec);
        assert_eq!(args[0], std::ffi::OsString::from("--host"));
        assert_eq!(args[1], std::ffi::OsString::from("http://x:11434"));
        assert_eq!(args[2], std::ffi::OsString::from("--model"));
        assert_eq!(args[3], std::ffi::OsString::from("vllm/deepseek"));
        assert_eq!(args[4], std::ffi::OsString::from("--resume"));
    }

    #[test]
    fn restart_recovers_the_exe_path_after_an_update_unlinked_it() {
        // The /update → /restart flow on Linux: the rename that installs the
        // new binary unlinks the running image, so /proc/self/exe — and with
        // it current_exe() — reads "<path> (deleted)". Exec'ing that failed
        // with ENOENT and stranded the session.
        let dir = std::env::temp_dir().join(format!("rift-restart-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let real = dir.join("rift");
        std::fs::write(&real, "the new binary").unwrap();

        // Ordinary restart: the reported path exists, so use it verbatim.
        assert_eq!(restart_exe(real.clone()), real);

        // Post-update: strip the suffix back to the path that now holds the
        // NEW binary — which is the whole point of /restart.
        let deleted = PathBuf::from(format!("{} (deleted)", real.display()));
        assert_eq!(restart_exe(deleted), real);

        // A binary genuinely named "… (deleted)" must still launch.
        let literal = dir.join("weird (deleted)");
        std::fs::write(&literal, "a real binary").unwrap();
        assert_eq!(restart_exe(literal.clone()), literal);

        // Nothing to fall back to: hand back the input untouched so the exec
        // error names the path actually tried, rather than a stripped guess.
        let missing = dir.join("gone (deleted)");
        assert_eq!(restart_exe(missing.clone()), missing);

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
