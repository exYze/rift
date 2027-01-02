//! The modulator inside the real agent loop, with a scripted model.

use super::workspace::tests::{run_git, temp_dir};
use super::*;
use crate::{Agent, AgentConfig, AgentEvent, PersistentTurn, ToolRegistry, TurnEnding, TurnStats};
use rift_provider::{
    ChatOutcome, ChatRequest, ChatStats, Message, ModelCapabilities, ModelEntry, Provider, Role,
    StreamDelta, ToolCall, ToolCallFunction,
};
use serde_json::json;
use std::sync::Mutex;
use tokio_util::sync::CancellationToken;

/// Plays fixed replies, one list for the builder and one for the reviewer,
/// and keeps every request it was sent.
#[derive(Default)]
struct Script {
    builder: Mutex<Vec<Message>>,
    reviewer: Mutex<Vec<Message>>,
    seen: Mutex<Vec<ChatRequest>>,
}

fn say(text: &str) -> Message {
    let mut m = Message::user(text);
    m.role = Role::Assistant;
    m
}

fn call(name: &str, args: Value) -> Message {
    let mut m = say("");
    m.tool_calls = vec![ToolCall {
        id: None,
        function: ToolCallFunction {
            index: None,
            name: name.into(),
            arguments: args.as_object().unwrap().clone(),
        },
    }];
    m
}

fn bash(command: &str) -> Message {
    call("bash", json!({ "command": command }))
}

fn write(path: &str, content: &str) -> Message {
    call("write", json!({ "path": path, "content": content }))
}

#[async_trait::async_trait]
impl Provider for Script {
    fn base_url(&self) -> &str {
        "script"
    }
    async fn tags(&self) -> anyhow::Result<Vec<ModelEntry>> {
        Ok(vec![])
    }
    async fn show(&self, _: &str) -> anyhow::Result<ModelCapabilities> {
        Ok(ModelCapabilities::default())
    }
    async fn chat_stream(
        &self,
        req: &ChatRequest,
        _: &mut (dyn FnMut(StreamDelta) + Send),
    ) -> anyhow::Result<ChatOutcome> {
        self.seen.lock().unwrap().push(req.clone());
        let reviewing = req.messages[0].content.contains("You are reviewing");
        let list = if reviewing {
            &self.reviewer
        } else {
            &self.builder
        };
        let mut list = list.lock().unwrap();
        anyhow::ensure!(!list.is_empty(), "the script ran out");
        Ok(ChatOutcome {
            message: list.remove(0),
            done_reason: None,
            stats: ChatStats {
                prompt_eval_count: 10,
                eval_count: 1,
                ..Default::default()
            },
            truncation_suspected: false,
        })
    }
}

struct Ran {
    stats: TurnStats,
    events: Vec<AgentEvent>,
    messages: Vec<Message>,
    script: Arc<Script>,
}

impl Ran {
    fn told(&self) -> Vec<&str> {
        self.messages
            .iter()
            .filter(|m| m.role == Role::User && m.content.starts_with("[system]"))
            .map(|m| m.content.as_str())
            .collect()
    }
    fn warnings(&self) -> Vec<&str> {
        self.events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::Warning(w) => Some(w.as_str()),
                _ => None,
            })
            .collect()
    }
    fn results(&self) -> Vec<&str> {
        self.messages
            .iter()
            .filter(|m| m.role == Role::Tool)
            .map(|m| m.content.as_str())
            .collect()
    }
}

fn docs_check() -> ModulatorConfig {
    ModulatorConfig {
        review: false,
        checks: vec![serde_json::from_value(
            json!({"id": "docs", "files": ["**/*.md"], "commands": ["echo checked*"]}),
        )
        .unwrap()],
        ..Default::default()
    }
}

struct Setup {
    dir: PathBuf,
    cfg: ModulatorConfig,
    ctx: ToolCtx,
    prompt: &'static str,
    reviewer: Vec<Message>,
}

impl Setup {
    fn new(name: &str, cfg: ModulatorConfig) -> Self {
        let dir = temp_dir(name);
        Self {
            ctx: ToolCtx::new(&dir),
            dir,
            cfg,
            prompt: "fix the docs",
            reviewer: vec![],
        }
    }

    fn git(self) -> Self {
        run_git(&self.dir, &["init", "-q"]);
        std::fs::write(self.dir.join("old.md"), "old\n").unwrap();
        run_git(&self.dir, &["add", "."]);
        run_git(&self.dir, &["commit", "-qm", "x"]);
        self
    }

    fn agent(&self, builder: Vec<Message>) -> (Agent, Arc<Script>) {
        let script = Arc::new(Script {
            builder: Mutex::new(builder),
            reviewer: Mutex::new(self.reviewer.clone()),
            ..Default::default()
        });
        let cfg = AgentConfig {
            model: "small".into(),
            modulator: self.cfg.clone(),
            ..Default::default()
        };
        let mut agent = Agent::new(
            script.clone(),
            cfg,
            ToolRegistry::standard(),
            self.ctx.clone(),
            "system".into(),
        );
        agent.modulator.output_dir = Some(self.dir.join(".out"));
        (agent, script)
    }

    async fn run(self, builder: Vec<Message>) -> Ran {
        let (mut agent, script) = self.agent(builder);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let stats = agent
            .run_turn(self.prompt, &tx, &CancellationToken::new())
            .await
            .unwrap();
        let mut events = vec![];
        while let Ok(e) = rx.try_recv() {
            events.push(e);
        }
        let _ = std::fs::remove_dir_all(&self.dir);
        assert!(
            script.builder.lock().unwrap().is_empty(),
            "unused replies: {:?}",
            script.builder.lock().unwrap()
        );
        assert!(script.reviewer.lock().unwrap().is_empty());
        Ran {
            stats,
            events,
            messages: agent.messages,
            script,
        }
    }
}

#[tokio::test]
async fn a_turn_is_held_until_its_check_has_passed() {
    let ran = Setup::new("held", docs_check())
        .run(vec![
            write("a.md", "one"),
            say("done"),
            bash("echo checked"),
            say("done, and checked"),
        ])
        .await;
    assert_eq!(ran.stats.ending, TurnEnding::Answered);
    assert_eq!(ran.stats.failures.finish_holds, 1);
    assert_eq!(ran.told().len(), 1);
    assert!(ran.told()[0].contains("You changed a.md, and no check has passed since"));
    assert!(ran.told()[0].contains("Run `echo checked*`"));
    assert!(ran.warnings().is_empty(), "{:?}", ran.warnings());
}

#[tokio::test]
async fn a_healthy_turn_hears_nothing() {
    let ran = Setup::new("healthy", docs_check())
        .git()
        .run(vec![
            write("a.md", "one"),
            bash("echo checked"),
            say("done"),
        ])
        .await;
    assert_eq!(ran.stats.failures.finish_holds, 0);
    assert!(ran.told().is_empty());
    assert!(ran.warnings().is_empty());
    assert_eq!(ran.results()[1], "checked");
}

#[tokio::test]
async fn an_edit_after_the_check_makes_it_stale() {
    let ran = Setup::new("stale", docs_check())
        .git()
        .run(vec![
            write("a.md", "one"),
            bash("echo checked"),
            write("a.md", "two"),
            say("done"),
            // Back to what was checked: that result holds again.
            write("a.md", "one"),
            say("done"),
        ])
        .await;
    assert_eq!(ran.stats.failures.finish_holds, 1);
    assert!(ran.told()[0].contains("changed again after the check that passed"));
}

#[tokio::test]
async fn changes_made_through_the_shell_count() {
    let ran = Setup::new("shell", docs_check())
        .git()
        .run(vec![
            bash("echo hi> new.md"),
            say("done"),
            bash("echo checked"),
            say("done"),
        ])
        .await;
    assert_eq!(ran.stats.failures.finish_holds, 1);
    assert!(ran.told()[0].contains("new.md"));
}

#[tokio::test]
async fn turned_off_it_does_nothing() {
    for cfg in [
        ModulatorConfig {
            enabled: false,
            ..docs_check()
        },
        ModulatorConfig {
            disabled_rules: vec!["docs".into()],
            ..docs_check()
        },
    ] {
        let ran = Setup::new("off", cfg)
            .run(vec![write("a.md", "one"), say("done")])
            .await;
        assert_eq!(ran.stats.failures.finish_holds, 0);
        assert!(ran.told().is_empty() && ran.warnings().is_empty());
    }
}

#[tokio::test]
async fn a_model_that_will_not_check_is_let_go_with_a_warning() {
    let ran = Setup::new("stubborn", docs_check())
        .run(vec![write("a.md", "one"), say("done"), say("still done")])
        .await;
    // The same gap is raised once, not over and over.
    assert_eq!(ran.stats.failures.finish_holds, 1);
    assert_eq!(ran.stats.ending, TurnEnding::Answered);
    assert_eq!(
        ran.warnings(),
        vec!["finished without a passing check: docs"]
    );
}

#[tokio::test]
async fn the_user_has_the_last_word_on_running_checks() {
    // Refused by the permission rules: no point in asking for it again.
    let mut setup = Setup::new("denied", docs_check());
    setup.ctx = ToolCtx::with_extra_deny(&setup.dir, &["echo *".into()]);
    let ran = setup
        .run(vec![
            write("a.md", "one"),
            bash("echo checked"),
            say("done"),
        ])
        .await;
    assert_eq!(ran.stats.failures.finish_holds, 0);
    assert!(ran.warnings()[0].contains("the command was not allowed"));

    // Asked for none.
    let mut setup = Setup::new("declined", docs_check());
    setup.prompt = "fix the docs, don't run anything";
    let ran = setup.run(vec![write("a.md", "one"), say("done")]).await;
    assert!(ran.told().is_empty() && ran.warnings().is_empty());
}

#[tokio::test]
async fn a_check_still_running_in_the_background_is_enough() {
    let slow = if cfg!(windows) {
        "echo checked && ping -n 6 127.0.0.1"
    } else {
        "echo checked && sleep 5"
    };
    let setup = Setup::new("background", docs_check());
    let bg = setup.ctx.bg().clone();
    let ran = setup
        .run(vec![
            write("a.md", "one"),
            call("bash", json!({"command": slow, "run_in_background": true})),
            say("the check is running"),
        ])
        .await;
    assert_eq!(ran.stats.failures.finish_holds, 0);
    for t in bg.list() {
        let _ = bg.kill(t.id);
    }
}

#[tokio::test]
async fn rerunning_a_check_after_each_edit_is_not_a_loop() {
    let mut replies = vec![];
    for i in 0..5 {
        replies.push(write("a.md", &format!("v{i}")));
        replies.push(bash("echo checked"));
    }
    replies.push(say("done"));
    let ran = Setup::new("rerun", docs_check()).run(replies).await;
    assert_eq!(ran.stats.failures.doom_loop_trips, 0);
    assert_eq!(ran.stats.failures.finish_holds, 0);
}

#[tokio::test]
async fn source_without_a_stack_check_needs_something_run() {
    let cfg = ModulatorConfig {
        review: false,
        ..Default::default()
    };
    let ran = Setup::new("loose", cfg.clone())
        .run(vec![
            write("tool.lua", "print(1)"),
            say("done"),
            bash("echo nothing to run here"),
            say("no interpreter available"),
        ])
        .await;
    assert_eq!(ran.stats.failures.finish_holds, 1);
    assert!(ran.told()[0].contains("tool.lua and then ran nothing that checks it"));
    // Prose needs no check.
    let ran = Setup::new("prose", cfg)
        .run(vec![write("notes.txt", "hi"), say("done")])
        .await;
    assert_eq!(ran.stats.failures.finish_holds, 0);
}

#[tokio::test]
async fn a_stack_check_that_is_off_is_not_replaced_by_the_general_one() {
    let cfg = ModulatorConfig {
        review: false,
        disabled_rules: vec!["rust-check".into()],
        ..Default::default()
    };
    let setup = Setup::new("stackoff", cfg);
    std::fs::write(setup.dir.join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
    let ran = setup
        .run(vec![write("src/lib.rs", "pub fn a() {}\n"), say("done")])
        .await;
    assert_eq!(ran.stats.failures.finish_holds, 0, "{:?}", ran.told());
    assert!(ran.warnings().is_empty());
}

#[tokio::test]
async fn persistent_turns_are_held_too() {
    let setup = Setup::new("persistent", docs_check());
    let (mut agent, script) = setup.agent(vec![
        write("a.md", "one"),
        say("draft"),
        say("final"),
        bash("echo checked"),
        say("draft"),
        say("final"),
    ]);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (_steer, mode) = PersistentTurn::new(20);
    let stats = agent
        .run_with_mode("fix", &tx, &CancellationToken::new(), Some(mode))
        .await
        .unwrap();
    assert_eq!(stats.failures.finish_holds, 1);
    assert!(script.builder.lock().unwrap().is_empty());
    let _ = std::fs::remove_dir_all(&setup.dir);
}

#[tokio::test]
async fn results_are_improved_where_something_went_wrong() {
    let noisy = if cfg!(windows) {
        "for /L %i in (1,1,400) do @echo row %i"
    } else {
        "seq -f 'row %g' 1 400"
    };
    let cfg = ModulatorConfig {
        review: false,
        ..Default::default()
    };
    let setup = Setup::new("results", cfg);
    std::fs::write(setup.dir.join("a.txt"), "first\n  second line\nthird\n").unwrap();
    let out = setup.dir.join(".out");
    let ran = setup
        .run(vec![
            call(
                "edit",
                json!({"path":"a.txt","old_string":"second  line","new_string":"x"}),
            ),
            bash(noisy),
            write("b.json", "{\"a\": [1, 2"),
            call(
                "grep",
                json!({"pattern":"x","path": if cfg!(windows) {"C:\\"} else {"/"}}),
            ),
            say("done"),
        ])
        .await;
    let r = ran.results();
    assert!(r[0].contains("    2\t  second line"), "{}", r[0]);
    assert!(r[1].starts_with("[400 lines"), "{}", r[1]);
    assert!(r[1].contains(&out.display().to_string()));
    assert!(r[1].contains("row 400") && !r[1].contains("row 200\n"));
    assert!(r[2].contains("looks cut off"), "{}", r[2]);
    assert!(r[3].contains("Scope it to a directory inside"), "{}", r[3]);
}

#[tokio::test]
async fn a_regression_is_pointed_out_once() {
    let dir = temp_dir("regression");
    let ctx = ToolCtx::new(&dir);
    let cfg = ModulatorConfig::default();
    let mut m = Modulator::default();
    m.begin_turn("x", &ctx);
    let mut notes = vec![];
    for exit in [0, 1, 1, 1, 0, 1, 1] {
        ctx.record_run(CommandRun {
            command: "cargo  test".into(),
            exit: Some(exit),
            ..Default::default()
        });
        let mut result = String::new();
        m.after_tool(&cfg, &ctx, "bash", &Map::new(), true, &mut result)
            .await;
        notes.push(!result.is_empty());
    }
    assert_eq!(notes, [false, false, true, false, false, false, false]);
    let _ = std::fs::remove_dir_all(&dir);
}

fn long_file(tag: &str) -> String {
    (0..30).map(|i| format!("{tag} {i}\n")).collect()
}

#[tokio::test]
async fn the_reviewer_sends_real_problems_back() {
    let cfg = ModulatorConfig {
        disabled_rules: vec!["verify-after-edit".into()],
        ..Default::default()
    };
    let mut setup = Setup::new("review", cfg).git();
    std::fs::write(setup.dir.join("secret.key"), long_file("hush")).unwrap();
    setup.ctx = ToolCtx::new(&setup.dir);
    setup.ctx.set_permissions(&crate::config::Permissions {
        deny: vec!["Read(private/**)".into()],
        ..Default::default()
    });
    setup.reviewer = vec![
        call("write", json!({"path": "hacked.txt", "content": "x"})),
        say("1. x.cfg:3 is wrong\nVERDICT: NEEDS-FIX"),
        say("```\nfine\n```\nVERDICT: PASS"),
    ];
    let hacked = setup.dir.join("hacked.txt");
    let ran = setup
        .run(vec![
            write("x.cfg", &long_file("first")),
            write("private/y.cfg", &long_file("classified")),
            say("all done"),
            write("x.cfg", &long_file("second")),
            say("fixed"),
        ])
        .await;
    assert_eq!(ran.stats.failures.reviews, 2);
    assert_eq!(ran.told().len(), 1, "{:?}", ran.told());
    assert!(ran.told()[0].contains("1. x.cfg:3 is wrong"));
    // Its tokens are on the bill: five builder calls and three reviewer calls.
    assert_eq!(ran.stats.billed_prompt_tokens, 80);
    assert!(!hacked.exists());

    let seen = ran.script.seen.lock().unwrap();
    let reviews: Vec<&ChatRequest> = seen
        .iter()
        .filter(|r| r.messages[0].content.contains("You are reviewing"))
        .collect();
    let brief = &reviews[0].messages[1].content;
    for want in [
        "fix the docs",
        "all done",
        "--- x.cfg (new file)",
        "+first 7",
    ] {
        assert!(brief.contains(want), "{want} missing");
    }
    // Not the files the user closed, and nothing from before the turn.
    assert!(!brief.contains("classified") && !brief.contains("hush"));
    let tools: Vec<&str> = reviews[0]
        .tools
        .iter()
        .map(|t| t.function.name.as_str())
        .collect();
    assert_eq!(tools, ["read", "ls", "grep", "glob", "outline"]);
    // Fresh eyes the second time as well.
    assert_eq!(reviews[2].messages.len(), 2);
    assert!(reviews[2].messages[1].content.contains("+second 7"));
}

#[tokio::test]
async fn the_review_stays_away_when_it_should() {
    let quiet = || ModulatorConfig {
        disabled_rules: vec!["verify-after-edit".into()],
        ..Default::default()
    };
    let big = || vec![write("x.cfg", &long_file("a")), say("done")];
    // Small change, and prose of any size.
    let small = vec![write("x.cfg", "a\n"), say("done")];
    Setup::new("r1", quiet()).git().run(small).await;
    let prose = vec![write("x.md", &long_file("a")), say("done")];
    Setup::new("r2", quiet()).git().run(prose).await;
    // Switched off, or a sub-agent's own turn.
    let mut cfg = quiet();
    cfg.review = false;
    Setup::new("r3", cfg).git().run(big()).await;
    let mut cfg = quiet();
    cfg.delegated = true;
    Setup::new("r4", cfg).git().run(big()).await;
    // A strong model reviews only when one was chosen.
    let setup = Setup::new("r5", quiet()).git();
    let (mut agent, _) = setup.agent(big());
    agent.cfg.model = "claude-opus-5-6".into();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let stats = agent
        .run_turn("x", &tx, &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(stats.failures.reviews, 0);
    let _ = std::fs::remove_dir_all(&setup.dir);
}

#[tokio::test]
async fn a_failed_review_never_blocks_the_turn() {
    let cfg = ModulatorConfig {
        disabled_rules: vec!["verify-after-edit".into()],
        ..Default::default()
    };
    let mut setup = Setup::new("noverdict", cfg).git();
    setup.reviewer = vec![say("I have no opinion")];
    let ran = setup
        .run(vec![write("x.cfg", &long_file("a")), say("done")])
        .await;
    assert_eq!(ran.stats.ending, TurnEnding::Answered);
    assert!(ran.told().is_empty());
}

#[test]
fn launch_modes_override_the_config() {
    let mut cfg = ModulatorConfig::off();
    cfg.apply("on".parse().unwrap());
    assert!(cfg.reviews());
    cfg.apply("no-review".parse().unwrap());
    assert!(cfg.enabled && !cfg.reviews());
    cfg.apply("OFF".parse().unwrap());
    assert!(!cfg.enabled && !cfg.rule("rust-check"));
    assert!("maybe".parse::<ModulatorMode>().is_err());
}

#[test]
fn every_rule_is_documented() {
    let doc = include_str!("../../../../docs/MODULATOR.md");
    for (id, _) in RULES {
        assert!(doc.contains(&format!("`{id}`")), "{id} is not in the docs");
    }
}
