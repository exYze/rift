//! Agent self-management tools: `decide` (TypeSafe judgments), `remember`
//! (project memory), `task` (background tasks), `plan` (checklist), and
//! `ask_user` (elicitation).

use serde_json::json;

use super::*;

// ----------------------------------------------------------------- decide

/// The model's access to a System One model (TypeSafe's Jev) for fast,
/// calibrated, *typed* judgements — the ones it would otherwise answer from
/// vibes mid-turn ("is this diff risky?", "which of these files is the
/// culprit?", "how severe is this?").
///
/// Jev generates no text: it returns a probability per option and a
/// calibrated confidence, in one round trip. That is the point — the answer
/// comes back as a value this code can branch on, not prose to re-parse.
pub(super) struct DecideTool;

/// Cap on the state we will ship. Input tokens are what TypeSafe bills, so a
/// runaway paste (a whole repo dumped into `state`) must not silently become
/// an expensive call.
const DECIDE_STATE_MAX_CHARS: usize = 100_000;

/// Turn one entry of the tool's `questions` array into a typed question.
fn decide_question(v: &Value) -> Result<(String, rift_typesafe::Question)> {
    use rift_typesafe::Question;
    let obj = v
        .as_object()
        .ok_or_else(|| anyhow!("each question must be an object"))?;
    let id = obj
        .get("id")
        .and_then(|x| x.as_str())
        .ok_or_else(|| anyhow!("each question needs a string \"id\""))?
        .to_string();
    let kind = obj
        .get("type")
        .and_then(|x| x.as_str())
        .ok_or_else(|| anyhow!("question {id:?} needs a \"type\" of noul, choice, or score"))?;
    // Instructions may be structured JSON, not just a string — the API
    // accepts either, and a nested object often expresses a rubric better,
    // so this is passed through as-is rather than coerced to a string.
    let instructions = obj
        .get("instructions")
        .cloned()
        .ok_or_else(|| anyhow!("question {id:?} needs \"instructions\""))?;
    let q = match kind {
        "noul" => {
            let yes = obj.get("yes").and_then(|x| x.as_str()).map(str::to_string);
            let no = obj.get("no").and_then(|x| x.as_str()).map(str::to_string);
            rift_typesafe::Question::Noul {
                instructions,
                yes,
                no,
            }
        }
        "choice" => {
            // Accept both an object map (option -> rubric) and a bare array
            // of option names; models reach for either.
            let raw = obj
                .get("options")
                .ok_or_else(|| anyhow!("choice question {id:?} needs \"options\""))?;
            let options: Vec<(String, Option<String>)> = match raw {
                Value::Object(m) => m
                    .iter()
                    .map(|(k, v)| (k.clone(), v.as_str().map(str::to_string)))
                    .collect(),
                Value::Array(a) => a
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| (s.to_string(), None)))
                    .collect(),
                _ => bail!("choice question {id:?}: \"options\" must be an object or array"),
            };
            Question::Choice {
                instructions,
                options,
            }
        }
        "score" => {
            let levels: Vec<String> = obj
                .get("levels")
                .and_then(|x| x.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .ok_or_else(|| {
                    anyhow!("score question {id:?} needs \"levels\" (ordered, low to high)")
                })?;
            Question::Score {
                instructions,
                levels,
            }
        }
        other => bail!("question {id:?}: unknown type {other:?} (use noul, choice, or score)"),
    };
    Ok((id, q))
}

/// Render one answer for the model, leading with the value it should branch
/// on and following with the distribution behind it.
fn render_answer(id: &str, a: &rift_typesafe::Answer) -> String {
    use rift_typesafe::Answer;
    let dist = |a: &Answer| {
        let r = a.ranked();
        if r.is_empty() {
            return String::new();
        }
        let parts: Vec<String> = r.iter().map(|(k, p)| format!("{k} {p:.2}")).collect();
        format!("\n    {}", parts.join(" · "))
    };
    match a {
        Answer::Noul { noul } => {
            // A noul has no confidence field: the probability IS the
            // uncertainty, and 0.5 means "genuinely unsure".
            let verdict = if *noul >= 0.5 { "yes" } else { "no" };
            format!("  {id}: {verdict} (p={noul:.2})")
        }
        Answer::Choice {
            choice, confidence, ..
        } => {
            format!("  {id}: {choice} (confidence {confidence:.2}){}", dist(a))
        }
        Answer::Score {
            score,
            legend,
            confidence,
            ..
        } => {
            let nearest = legend
                .get(&format!("{}", score.round() as i64))
                .map(|d| format!(" — nearest level: {d}"))
                .unwrap_or_default();
            let top = legend.len().saturating_sub(1);
            format!(
                "  {id}: {score:.2}/{top}{nearest} (confidence {confidence:.2}){}",
                dist(a)
            )
        }
    }
}

#[async_trait]
impl Tool for DecideTool {
    fn name(&self) -> &str {
        "decide"
    }
    fn description(&self) -> &str {
        "Ask a decision model (TypeSafe Jev) one or more typed questions about some state and get \
         back calibrated probabilities instead of prose. Types: noul (yes/no, returns the \
         probability of yes), choice (pick one of a set, returns a probability per option), score \
         (rate against ordered levels). Ask every question you need in ONE call — the state is \
         billed once per call, not once per question. Use it to commit to a judgement you would \
         otherwise guess at; it cannot write text, do arithmetic, or extract values."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "required": ["state", "questions"],
            "properties": {
                "state": {
                    "description": "The content to evaluate: a string, or a JSON object/array of structured state (files, a diff, a chat log, program state)."
                },
                "questions": {
                    "type": "array",
                    "description": "One or more typed questions. Answers come back under the same ids.",
                    "items": {
                        "type": "object",
                        "required": ["id", "type", "instructions"],
                        "properties": {
                            "id": {"type": "string", "description": "Your name for this question"},
                            "type": {"type": "string", "enum": ["noul", "choice", "score"]},
                            "instructions": {"type": "string", "description": "What to decide"},
                            "options": {"type": "object", "description": "choice only: option name -> description (or null)"},
                            "levels": {"type": "array", "items": {"type": "string"}, "description": "score only: ordered levels, low to high, at least two"},
                            "yes": {"type": "string", "description": "noul only: what a yes means"},
                            "no": {"type": "string", "description": "noul only: what a no means"}
                        }
                    }
                }
            }
        })
    }
    async fn execute(&self, args: &Map<String, Value>, ctx: &ToolCtx) -> Result<String> {
        let Some(client) = ctx.typesafe() else {
            bail!(
                "the decide tool is not configured — it needs a TypeSafe API key (TYPESAFE_API_KEY, \
                 or a \"typesafe\" entry in the rift config). Make the judgement yourself and say \
                 you did, or ask the user to configure it."
            );
        };
        let state = args
            .get("state")
            .cloned()
            .ok_or_else(|| anyhow!("decide needs \"state\" — the content to evaluate"))?;
        // Cap only string state; structured state is the shape the API
        // prefers and is rarely the runaway case.
        let state = match state {
            Value::String(s) if s.chars().count() > DECIDE_STATE_MAX_CHARS => {
                let head: String = s.chars().take(DECIDE_STATE_MAX_CHARS).collect();
                Value::String(format!("{head}\n[state truncated]"))
            }
            other => other,
        };
        let raw = args
            .get("questions")
            .and_then(|q| q.as_array())
            .ok_or_else(|| anyhow!("decide needs \"questions\" — an array of typed questions"))?;
        if raw.is_empty() {
            bail!("decide needs at least one question");
        }
        let mut questions = Vec::new();
        for v in raw {
            questions.push(decide_question(v)?);
        }
        let ev = client.evaluate(&state, &questions).await?;

        let mut out = format!(
            "decision ({}, {} input tokens)\n",
            ev.model, ev.usage.input_tokens
        );
        // Report in the order asked, not the map's order.
        for (id, _) in &questions {
            match ev.get(id) {
                Some(a) => out.push_str(&format!("{}\n", render_answer(id, a))),
                None => out.push_str(&format!("  {id}: (no answer returned)\n")),
            }
        }
        Ok(out)
    }
}

// ---------------------------------------------------------------- remember

/// The model's write access to project memory (.rift/memory.md): durable
/// facts loaded into the system prompt of every future session.
pub(super) struct RememberTool;

#[async_trait]
impl Tool for RememberTool {
    fn name(&self) -> &str {
        "remember"
    }
    fn description(&self) -> &str {
        "Save a short durable fact to project memory (.rift/memory.md), loaded in every future session. Use for non-obvious, lasting discoveries: build quirks, hidden conventions, decisions and their reasons. Not for session-scoped state or anything obvious from the code."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "required": ["fact"],
            "properties": {
                "fact": {"type": "string", "description": "The fact to save - one to a few lines, self-contained"}
            }
        })
    }
    async fn execute(&self, args: &Map<String, Value>, ctx: &ToolCtx) -> Result<String> {
        let fact = req_str(args, "fact")?;
        let path = crate::memory::append_memory(&ctx.cwd, fact)?;
        Ok(format!(
            "Remembered (saved to {}). It loads into the system prompt next session.",
            path.display()
        ))
    }
}

// ---------------------------------------------------------------- task

/// Model-facing view of the background task table: list, inspect, kill.
pub(super) struct TaskTool;

#[async_trait]
impl Tool for TaskTool {
    fn name(&self) -> &str {
        "task"
    }
    fn description(&self) -> &str {
        "Manage background tasks (bash run_in_background commands and background sub-agents). \
         No arguments: list all tasks with ids and statuses. With id: that task's status and \
         accumulated output. With id and input: send a line to the task's stdin (answer REPLs \
         and y/n prompts). With id and kill=true: terminate it."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "id": {"type": "integer", "description": "Task id (from the bash/agent tool result or the list)"},
                "input": {"type": "string", "description": "Line to write to the running task's stdin (newline appended)"},
                "close_stdin": {"type": "boolean", "description": "true = send EOF (programs that read stdin to the end finish only after this)"},
                "kill": {"type": "boolean", "description": "true = terminate the task instead of reading it"}
            }
        })
    }
    async fn execute(&self, args: &Map<String, Value>, ctx: &ToolCtx) -> Result<String> {
        let Some(id) = opt_u64(args, "id") else {
            let tasks = ctx.bg().list();
            if tasks.is_empty() {
                return Ok("(no background tasks this session — start one with bash \
                           run_in_background=true or agent background=true)"
                    .into());
            }
            let mut out = String::from("background tasks:\n");
            for t in tasks {
                out.push_str(&format!(
                    "#{} [{}] {} ({}, {}s, {} bytes of output)\n",
                    t.id,
                    t.status.describe(),
                    t.label,
                    t.kind.label(),
                    t.elapsed_secs,
                    t.output_bytes
                ));
            }
            return Ok(out.trim_end().to_string());
        };
        if args.get("kill").and_then(|v| v.as_bool()).unwrap_or(false) {
            let view = ctx.bg().kill(id)?;
            return Ok(format!(
                "killed task #{id} ({}) after {}s",
                view.label, view.elapsed_secs
            ));
        }
        if let Some(line) = args.get("input").and_then(|v| v.as_str()) {
            ctx.bg().send_input(id, line)?;
            return Ok(format!(
                "sent to task #{id}'s stdin: {line}\nCheck the task's output shortly to see how it reacted."
            ));
        }
        if args
            .get("close_stdin")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            ctx.bg().close_input(id)?;
            return Ok(format!(
                "closed task #{id}'s stdin (EOF) — programs reading to the end will now finish"
            ));
        }
        let (view, output) = ctx.bg().output_of(id).ok_or_else(|| {
            anyhow!("no background task #{id} — call task with no arguments to list them")
        })?;
        let body = strip_ansi(&output);
        let body = if body.trim().is_empty() {
            "(no output yet)".to_string()
        } else {
            truncate_middle(body.trim(), 20_000)
        };
        Ok(format!(
            "task #{id} [{}] {} ({}, {}s elapsed)\n--- output ---\n{}",
            view.status.describe(),
            view.label,
            view.kind.label(),
            view.elapsed_secs,
            body
        ))
    }
}

// ---------------------------------------------------------------- plan

/// The model's visible task checklist. Steps render pinned in the activity
/// pane, so the user always sees what the agent intends and where it is.
pub(super) struct PlanTool;

fn render_plan(items: &[PlanItem]) -> String {
    if items.is_empty() {
        return "(plan is empty)".into();
    }
    let mut out = String::from("Current plan:\n");
    for (i, item) in items.iter().enumerate() {
        out.push_str(&format!(
            "{} {}. {}\n",
            if item.done { "[x]" } else { "[ ]" },
            i + 1,
            item.text
        ));
    }
    out
}

#[async_trait]
impl Tool for PlanTool {
    fn name(&self) -> &str {
        "plan"
    }
    fn description(&self) -> &str {
        "Maintain your visible task checklist. Pass `set` (array of short step descriptions) to create or \
         replace the plan before starting multi-step work; pass `done` (1-based step number) to check a step \
         off as you complete it. Returns the current checklist."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "set": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Replace the plan with these steps"
                },
                "done": {"type": "integer", "description": "Mark this step (1-based) as completed"}
            }
        })
    }
    async fn execute(&self, args: &Map<String, Value>, ctx: &ToolCtx) -> Result<String> {
        let set = args.get("set").and_then(|v| v.as_array());
        let done = opt_u64(args, "done");
        if set.is_none() && done.is_none() {
            bail!("pass `set` (array of steps) and/or `done` (step number)");
        }
        let mut plan = ctx
            .plan
            .lock()
            .map_err(|_| anyhow!("plan state poisoned"))?;
        if let Some(steps) = set {
            *plan = steps
                .iter()
                .filter_map(|v| v.as_str())
                .map(|s| PlanItem {
                    text: s.to_string(),
                    done: false,
                })
                .collect();
        }
        if let Some(n) = done {
            let idx = (n as usize).saturating_sub(1);
            match plan.get_mut(idx) {
                Some(item) => item.done = true,
                None => bail!("step {n} does not exist; the plan has {} steps", plan.len()),
            }
        }
        Ok(render_plan(&plan))
    }
}

// ---------------------------------------------------------------- ask_user

/// Elicitation: lets the model pause and ask the user a clarifying question.
/// Registered only when an interactive frontend is attached.
pub struct AskUserTool;

#[async_trait]
impl Tool for AskUserTool {
    fn name(&self) -> &str {
        "ask_user"
    }
    fn description(&self) -> &str {
        "Ask the user a clarifying question when the task is ambiguous or a decision needs their input. \
         Provide 2-5 choices when the answer is a selection; omit choices for a free-text answer. \
         Blocks until the user responds. Use sparingly — only when guessing would risk doing the wrong work."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "required": ["question"],
            "properties": {
                "question": {"type": "string", "description": "The question to ask the user"},
                "choices": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Optional list of answers the user picks from"
                }
            }
        })
    }
    async fn execute(&self, args: &Map<String, Value>, ctx: &ToolCtx) -> Result<String> {
        let question = req_str(args, "question")?.to_string();
        let choices: Vec<String> = args
            .get("choices")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let Some(ask) = &ctx.ask else {
            bail!("ask_user is not available in this session (no interactive user); decide using your best judgment");
        };
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        ask.send(AskRequest {
            question,
            detail: vec![],
            choices,
            reply: reply_tx,
        })
        .map_err(|_| anyhow!("the interactive session is gone"))?;
        match reply_rx.await {
            Ok(answer) => Ok(format!("User answered: {answer}")),
            Err(_) => Ok("[the user dismissed the question without answering; proceed on your best judgment]".into()),
        }
    }
}
