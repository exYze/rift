//! State for a single extended turn. Dropping the turn disconnects its
//! steering channel, so late input can never reach a subsequent task.
use std::time::Duration;

use rift_provider::{Message, ToolDef};
use serde_json::json;
use tokio::sync::mpsc;
use tokio::time::Instant;

pub(crate) const DEADLINE: Duration = Duration::from_secs(24 * 60 * 60);
pub(crate) const SLEEP: &str = "clock_sleep";

pub struct PersistentTurn {
    pub(crate) limit: usize,
    pub(crate) deadline: Instant,
    input: mpsc::UnboundedReceiver<String>,
    pending: Option<String>,
}

impl PersistentTurn {
    pub fn new(max_iterations: usize) -> (mpsc::UnboundedSender<String>, Self) {
        let (tx, input) = mpsc::unbounded_channel();
        let turn = Self {
            limit: max_iterations,
            deadline: Instant::now() + DEADLINE,
            input,
            pending: None,
        };
        (tx, turn)
    }

    pub(crate) fn tool() -> ToolDef {
        ToolDef::function(
            SLEEP,
            "Wait without model calls before checking an external condition again. User feedback wakes you early.",
            json!({
                "type": "object",
                "properties": {"seconds": {"type": "integer", "minimum": 1, "maximum": 86400}},
                "required": ["seconds"]
            }),
        )
    }

    pub(crate) fn instructions(&self, system: &mut String) {
        let remaining = self
            .deadline
            .saturating_duration_since(Instant::now())
            .as_secs();
        system.push_str(&format!(
            "\n\nPersistent mode ({remaining}s remaining, a ceiling, not a target). Work through the \
             whole request in this turn. Check the result against every requirement, test assumptions, \
             and use evidence to try a different approach when needed. Incorporate mid-turn user \
             feedback and continue unfinished work unless redirected or stopped. Answer status questions \
             briefly alongside the next tool call, then keep working. Respect permissions \
             and scope. Stop for a genuine blocker or a required user decision. For monitoring or \
             external waits, use clock_sleep between checks, then recheck with tools. Honor the user's \
             stopping condition. Finish promptly when complete, reporting evidence and any gaps."
        ));
    }

    pub(crate) fn apply_input(&mut self, messages: &mut Vec<Message>) {
        while let Some(text) = self.pending.take().or_else(|| self.input.try_recv().ok()) {
            messages.push(Message::user(text));
        }
    }

    pub(crate) fn has_input(&self) -> bool {
        self.pending.is_some() || !self.input.is_empty()
    }

    // A closed sender is normal in headless mode. It must neither wake a
    // sleep nor cause a busy loop in select!.
    pub(crate) async fn receive(&mut self) {
        if let Some(text) = self.input.recv().await {
            self.pending = Some(text);
        } else {
            std::future::pending::<()>().await;
        }
    }

    pub(crate) async fn sleep(&mut self, seconds: Option<u64>) -> (bool, String) {
        let Some(seconds @ 1..=86400) = seconds else {
            return (
                false,
                "ERROR: seconds must be an integer from 1 to 86400".into(),
            );
        };
        let duration = Duration::from_secs(seconds);
        if Instant::now() + duration >= self.deadline {
            return (
                false,
                "ERROR: wait exceeds remaining time. Shorten it or report the current state."
                    .into(),
            );
        }
        tokio::select! {
            _ = self.receive() => (true, "Woken early by user feedback.".into()),
            _ = tokio::time::sleep(duration) => (true, format!("Waited {seconds}s. Recheck the condition.")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Agent, AgentConfig, AgentEvent, ToolCtx, ToolRegistry};
    use anyhow::Result;
    use rift_provider::{
        ChatOutcome, ChatRequest, ModelCapabilities, ModelEntry, Provider, Role, StreamDelta,
        ToolCall, ToolCallFunction,
    };
    use std::sync::Arc;
    use tokio_util::sync::CancellationToken;

    struct Monitor;

    #[async_trait::async_trait]
    impl Provider for Monitor {
        fn base_url(&self) -> &str {
            "stub"
        }
        async fn tags(&self) -> Result<Vec<ModelEntry>> {
            Ok(vec![])
        }
        async fn show(&self, _: &str) -> Result<ModelCapabilities> {
            Ok(Default::default())
        }

        async fn chat_stream(
            &self,
            req: &ChatRequest,
            emit: &mut (dyn FnMut(StreamDelta) + Send),
        ) -> Result<ChatOutcome> {
            let mut msg = Message::user("");
            msg.role = Role::Assistant;
            let last = req.messages.last().unwrap().content.as_str();
            let persistent = req.tools.iter().any(|t| t.function.name == SLEEP);
            if last == "ordinary" {
                assert!(!persistent);
                assert_eq!(req.effort.as_deref(), Some("high"));
                msg.content = "ordinary answer".into();
            } else {
                assert!(persistent && req.effort.is_none());
                assert!(req.messages[0].content.contains("Persistent mode"));
                if last == "slow" {
                    std::future::pending::<()>().await;
                } else if last == "monitor" {
                    msg.tool_calls = vec![ToolCall {
                        id: None,
                        function: ToolCallFunction {
                            index: None,
                            name: SLEEP.into(),
                            arguments: serde_json::from_value(json!({"seconds": 300})).unwrap(),
                        },
                    }];
                } else if last == "job finished"
                    || last == "inspect"
                    || req.messages.last().unwrap().role == Role::Tool
                {
                    msg.content = "private draft".into();
                } else {
                    assert!(last.contains("Review the draft"));
                    if req.messages.iter().any(|m| m.content == "inspect")
                        && !req.messages.iter().any(|m| m.role == Role::Tool)
                    {
                        msg.tool_calls.push(ToolCall {
                            id: None,
                            function: ToolCallFunction {
                                index: None,
                                name: "ls".into(),
                                arguments: serde_json::from_value(json!({"path":"."})).unwrap(),
                            },
                        });
                    } else {
                        msg.content = "verified".into();
                    }
                }
            }
            emit(StreamDelta::Content(msg.content.clone()));
            Ok(ChatOutcome {
                message: msg,
                done_reason: None,
                stats: Default::default(),
                truncation_suspected: false,
            })
        }
    }

    fn agent() -> Agent {
        Agent::new(
            Arc::new(Monitor),
            AgentConfig {
                effort: Some("high".into()),
                ..Default::default()
            },
            ToolRegistry::standard(),
            ToolCtx::new(std::env::temp_dir()),
            "system".into(),
        )
    }

    #[tokio::test]
    async fn review_can_resume_work_and_verify_again() {
        let mut agent = agent();
        let (tx, _events) = mpsc::unbounded_channel();
        let (_, mode) = PersistentTurn::new(10);
        let stats = agent
            .run_with_mode("inspect", &tx, &CancellationToken::new(), Some(mode))
            .await
            .unwrap();
        assert_eq!(stats.iterations, 4);
        assert_eq!(agent.messages[3].role, Role::Tool);
        assert_eq!(agent.messages.last().unwrap().content, "verified");
        assert_eq!(agent.rewindable_turns(), 1);
    }

    #[tokio::test]
    async fn deadline_interrupts_inference_without_cancelling_the_session() {
        let mut agent = agent();
        let (tx, mut events) = mpsc::unbounded_channel();
        let (_, mut mode) = PersistentTurn::new(10);
        mode.deadline = Instant::now() + Duration::from_millis(20);
        let cancel = CancellationToken::new();
        let run = agent.run_with_mode("slow", &tx, &cancel, Some(mode));
        let stats = tokio::time::timeout(Duration::from_secs(3), run)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stats.iterations, 1);
        assert!(!cancel.is_cancelled());
        assert!(std::iter::from_fn(|| events.try_recv().ok())
            .any(|ev| matches!(ev, AgentEvent::Warning(w) if w.contains("24-hour"))));
    }

    #[tokio::test]
    async fn steering_wakes_sleep_and_verifies_in_one_turn() {
        let mut agent = agent();
        let (tx, mut events) = mpsc::unbounded_channel();
        let (steer, mode) = PersistentTurn::new(10);
        let cancel = CancellationToken::new();
        let drive = async {
            while let Some(event) = events.recv().await {
                if matches!(event, AgentEvent::ToolStart { ref name, .. } if name == SLEEP) {
                    steer.send("job finished".into()).unwrap();
                    return;
                }
            }
        };
        let run = agent.run_with_mode("monitor", &tx, &cancel, Some(mode));
        let (result, ()) =
            tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(run, drive) })
                .await
                .unwrap();
        assert_eq!(result.unwrap().iterations, 3);
        assert_eq!(agent.rewindable_turns(), 1);
        assert_eq!(
            agent.messages[2].tool_calls[0].id,
            agent.messages[3].tool_call_id
        );
        assert_eq!(agent.messages.last().unwrap().content, "verified");
        assert!(!agent.messages.iter().any(|m| m.content.contains("draft")));
        assert!(steer.send("late".into()).is_err());
        let mut reply = String::new();
        let mut done = 0;
        while let Ok(event) = events.try_recv() {
            match event {
                AgentEvent::Done(_) => done += 1,
                AgentEvent::Content(text) => reply.push_str(&text),
                _ => {}
            }
        }
        assert_eq!((done, reply.as_str()), (1, "verified"));
        assert_eq!(
            agent
                .run_turn("ordinary", &tx, &cancel)
                .await
                .unwrap()
                .iterations,
            1
        );
    }

    #[tokio::test]
    async fn cancelling_sleep_pairs_the_tool_call_and_stops_immediately() {
        let mut agent = agent();
        let (tx, mut events) = mpsc::unbounded_channel();
        let (_, mode) = PersistentTurn::new(10);
        let cancel = CancellationToken::new();
        let stop = async {
            while let Some(event) = events.recv().await {
                if matches!(event, AgentEvent::ToolStart { .. }) {
                    cancel.cancel();
                    return;
                }
            }
        };
        let run = agent.run_with_mode("monitor", &tx, &cancel, Some(mode));
        let (result, ()) =
            tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(run, stop) })
                .await
                .unwrap();
        assert_eq!(result.unwrap().iterations, 1);
        assert_eq!(
            agent.messages[2].tool_calls[0].id,
            agent.messages[3].tool_call_id
        );
        assert!(agent.messages[3].content.contains("cancelled"));
    }

    #[tokio::test]
    async fn waits_are_bounded_even_without_a_steering_sender() {
        let (_, mut mode) = PersistentTurn::new(5);
        for seconds in [None, Some(0), Some(86400), Some(u64::MAX)] {
            assert!(!mode.sleep(seconds).await.0);
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(20), mode.sleep(Some(5)))
                .await
                .is_err()
        );
    }
}
