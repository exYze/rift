//! ACP conformance tests: a scripted client drives [`serve`] in-process over
//! in-memory pipes, against a scripted model, and pins the wire shapes.
//!
//! With `ACP_SCHEMA` set to a copy of the official protocol schema
//! (`schema/v1/schema.json` from the agentclientprotocol repo) every message
//! these tests exchange is also validated against it — including a check
//! for property names the schema does not know, which plain JSON Schema
//! validation would let through. Unset (CI), that check is skipped.

use super::*;
use rift_core::{AgentConfig, AskUserTool, ToolRegistry};
use rift_ollama::{
    ChatOutcome, ChatRequest, ChatStats, Message, ModelCapabilities, ModelEntry, Provider, Role,
    StreamDelta, ToolCall, ToolCallFunction,
};
use std::collections::VecDeque;
use tokio::io::{BufReader, DuplexStream};

// ------------------------------------------------------- scripted model

enum Step {
    /// Stream a thought (if any) and these content chunks, then finish.
    Say(&'static str, &'static [&'static str]),
    /// Call one tool.
    Call(&'static str, Value),
    /// Stream one chunk, then hang until the turn is cancelled.
    Stall(&'static str),
    Fail(&'static str),
    /// A bug somewhere under the agent.
    Panic,
}

/// A model that plays back a script, one step per call, and remembers the
/// user messages it was shown. An exhausted script answers "done".
#[derive(Default)]
struct Model {
    steps: Mutex<VecDeque<Step>>,
    seen: Mutex<Vec<Message>>,
}

impl Model {
    fn script(&self, steps: Vec<Step>) {
        self.steps.lock().unwrap().extend(steps);
    }
    fn last_prompt(&self) -> Message {
        self.seen.lock().unwrap().last().cloned().unwrap()
    }
}

#[async_trait::async_trait]
impl Provider for Model {
    fn base_url(&self) -> &str {
        "scripted"
    }
    async fn tags(&self) -> Result<Vec<ModelEntry>> {
        Ok(vec![])
    }
    async fn show(&self, _model: &str) -> Result<ModelCapabilities> {
        Ok(ModelCapabilities::default())
    }
    async fn chat_stream(
        &self,
        req: &ChatRequest,
        on_delta: &mut (dyn FnMut(StreamDelta) + Send),
    ) -> Result<ChatOutcome> {
        let prompt = req
            .messages
            .iter()
            .rev()
            .find(|m| m.role == Role::User && !m.content.starts_with("[system]"));
        if let Some(m) = prompt {
            self.seen.lock().unwrap().push(m.clone());
        }
        let step = self.steps.lock().unwrap().pop_front();
        let mut message = Message::user(String::new());
        message.role = Role::Assistant;
        match step.unwrap_or(Step::Say("", &["done"])) {
            Step::Say(thought, chunks) => {
                if !thought.is_empty() {
                    on_delta(StreamDelta::Thinking(thought.into()));
                    message.thinking = Some(thought.into());
                }
                for chunk in chunks {
                    on_delta(StreamDelta::Content((*chunk).into()));
                    message.content.push_str(chunk);
                }
            }
            Step::Call(tool, args) => {
                message.tool_calls = vec![ToolCall {
                    id: None,
                    function: ToolCallFunction {
                        index: None,
                        name: tool.into(),
                        arguments: args.as_object().cloned().unwrap(),
                    },
                }];
            }
            Step::Stall(chunk) => {
                on_delta(StreamDelta::Content(chunk.into()));
                std::future::pending::<()>().await;
            }
            Step::Fail(why) => anyhow::bail!(why),
            Step::Panic => panic!("scripted panic (expected by a test)"),
        }
        Ok(ChatOutcome {
            message,
            done_reason: None,
            stats: ChatStats::default(),
            truncation_suspected: false,
        })
    }
}

// ----------------------------------------------------------- test host

/// A scratch directory, removed when the test ends.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rift-acp-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(dir.join("sessions")).unwrap();
        std::fs::create_dir_all(dir.join("work")).unwrap();
        Scratch(dir)
    }
    /// The directory sessions work in.
    fn work(&self) -> PathBuf {
        self.0.join("work")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Sessions on a scripted model, with real tools in a scratch directory.
struct TestHost {
    sessions: PathBuf,
    model: Arc<Model>,
    approve: bool,
    skills: Vec<Skill>,
    opened: AtomicU64,
    /// What each open was asked for: (ask_user, MCP server names).
    specs: Mutex<Vec<(bool, Vec<String>)>>,
}

impl TestHost {
    fn new(scratch: &Scratch, approve: bool) -> Arc<Self> {
        Arc::new(Self {
            sessions: scratch.0.join("sessions"),
            model: Arc::default(),
            approve,
            skills: vec![],
            opened: AtomicU64::new(0),
            specs: Mutex::default(),
        })
    }
}

impl Host for TestHost {
    fn open(&self, spec: SessionSpec) -> OpenFuture {
        self.specs.lock().unwrap().push((
            spec.ask_user,
            spec.mcp.iter().map(|(name, _)| name.clone()).collect(),
        ));
        let (store, resumed) = match &spec.load {
            Some(id) => {
                let path = self.sessions.join(format!("{id}.json"));
                if !path.is_file() {
                    return Box::pin(async { Err(OpenError::NotFound) });
                }
                let (store, messages, _) = SessionStore::resume(path);
                (store, messages)
            }
            None => {
                let n = self.opened.fetch_add(1, Ordering::SeqCst) + 1;
                let path = self.sessions.join(format!("s{n}.json"));
                (SessionStore::at(path), vec![])
            }
        };
        let (ask_tx, ask_rx) = mpsc::unbounded_channel();
        let ctx = ToolCtx::new(&spec.cwd)
            .with_approval(self.approve)
            .with_interaction(ask_tx);
        let mut registry = ToolRegistry::standard();
        if spec.ask_user {
            registry.register(Box::new(AskUserTool));
        }
        let mut agent = Agent::new(
            self.model.clone(),
            AgentConfig::default(),
            registry,
            ctx,
            "system".into(),
        );
        if !resumed.is_empty() {
            agent.messages = resumed.clone();
        }
        let skills = self.skills.clone();
        Box::pin(async move {
            Ok(SessionParts {
                agent,
                store,
                ask_rx,
                skills,
                resumed,
            })
        })
    }

    fn list(&self) -> Vec<SessionEntry> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(&self.sessions).unwrap().flatten() {
            let Ok(saved) = SessionStore::load(&entry.path()) else {
                continue;
            };
            out.push(SessionEntry {
                id: session_id(&entry.path()),
                cwd: saved.cwd,
                title: Some("a title".into()),
                updated_at: 951_782_400,
            });
        }
        out
    }
}

// -------------------------------------------------------- test client

/// The editor's side of the connection.
struct Client {
    to_server: Option<DuplexStream>,
    from_server: BufReader<DuplexStream>,
    next_id: u64,
    /// Method of each request sent, so its response can be schema-checked.
    sent: HashMap<u64, String>,
    server: tokio::task::JoinHandle<Result<()>>,
}

impl Client {
    fn connect(host: Arc<TestHost>) -> Self {
        let (to_server, server_in) = tokio::io::duplex(1 << 20);
        let (server_out, from_server) = tokio::io::duplex(1 << 20);
        let server = tokio::spawn(serve(BufReader::new(server_in), server_out, host));
        Client {
            to_server: Some(to_server),
            from_server: BufReader::new(from_server),
            next_id: 1,
            sent: HashMap::new(),
            server,
        }
    }

    async fn raw(&mut self, line: &str) {
        let pipe = self.to_server.as_mut().unwrap();
        pipe.write_all(line.as_bytes()).await.unwrap();
        pipe.write_all(b"\n").await.unwrap();
    }

    async fn send(&mut self, msg: Value) {
        self.raw(&msg.to_string()).await;
    }

    /// Send a request without checking it against the schema (the tests
    /// for malformed requests use this directly).
    async fn request_unchecked(&mut self, method: &str, params: Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.sent.insert(id, method.to_string());
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        id
    }

    async fn request(&mut self, method: &str, params: Value) -> u64 {
        let def = match method {
            "initialize" => "InitializeRequest",
            "authenticate" => "AuthenticateRequest",
            "session/new" => "NewSessionRequest",
            "session/load" => "LoadSessionRequest",
            "session/resume" => "ResumeSessionRequest",
            "session/list" => "ListSessionsRequest",
            "session/prompt" => "PromptRequest",
            "session/set_mode" => "SetSessionModeRequest",
            "session/set_config_option" => "SetSessionConfigOptionRequest",
            "session/close" => "CloseSessionRequest",
            other => panic!("no request schema known for {other}"),
        };
        schema_check(def, &params);
        self.request_unchecked(method, params).await
    }

    async fn notify(&mut self, method: &str, params: Value) {
        self.send(json!({"jsonrpc": "2.0", "method": method, "params": params}))
            .await;
    }

    /// The next message from the server (schema-checked).
    async fn recv(&mut self) -> Value {
        let mut line = String::new();
        let read = self.from_server.read_line(&mut line);
        let n = tokio::time::timeout(Duration::from_secs(20), read)
            .await
            .expect("timed out waiting for the server")
            .unwrap();
        assert!(n > 0, "the server closed the connection");
        assert!(line.ends_with('\n'), "one message per line");
        let msg: Value = serde_json::from_str(&line).expect("the server wrote a non-JSON line");
        assert_eq!(msg["jsonrpc"], "2.0", "{msg}");
        if let Some(method) = msg["method"].as_str() {
            let def = match method {
                "session/update" => "SessionNotification",
                "session/request_permission" => "RequestPermissionRequest",
                "elicitation/create" => "CreateElicitationRequest",
                other => panic!("the server sent an unexpected method {other}"),
            };
            schema_check(def, &msg["params"]);
        } else if msg.get("error").is_some() {
            schema_check("Error", &msg["error"]);
        } else {
            let method = msg["id"].as_u64().and_then(|id| self.sent.get(&id));
            let def = match method.map(String::as_str) {
                Some("initialize") => "InitializeResponse",
                Some("authenticate") => "AuthenticateResponse",
                Some("session/new") => "NewSessionResponse",
                Some("session/load") => "LoadSessionResponse",
                Some("session/resume") => "ResumeSessionResponse",
                Some("session/list") => "ListSessionsResponse",
                Some("session/prompt") => "PromptResponse",
                Some("session/set_mode") => "SetSessionModeResponse",
                Some("session/set_config_option") => "SetSessionConfigOptionResponse",
                Some("session/close") => "CloseSessionResponse",
                other => panic!("a response to {other:?}: {msg}"),
            };
            schema_check(def, &msg["result"]);
        }
        msg
    }

    /// Read up to the response to request `id`: (what came first, it).
    async fn response(&mut self, id: u64) -> (Vec<Value>, Value) {
        let mut before = Vec::new();
        loop {
            let msg = self.recv().await;
            if msg.get("method").is_none() && msg["id"] == id {
                return (before, msg);
            }
            before.push(msg);
        }
    }

    /// A request that must succeed; returns its result.
    async fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.request(method, params).await;
        let (_, response) = self.response(id).await;
        assert!(response.get("error").is_none(), "{method}: {response}");
        response["result"].clone()
    }

    /// A request that must fail; returns its error object.
    async fn call_err(&mut self, method: &str, params: Value) -> Value {
        let id = self.request_unchecked(method, params).await;
        let (_, response) = self.response(id).await;
        assert!(response.get("result").is_none(), "{method}: {response}");
        response["error"].clone()
    }

    async fn initialize(&mut self, capabilities: Value) -> Value {
        self.call(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": capabilities,
                "clientInfo": {"name": "test-client", "version": "0.0.0"},
            }),
        )
        .await
    }

    /// The next message, which must be a session/update: its `update`.
    async fn update(&mut self) -> Value {
        let msg = self.recv().await;
        assert_eq!(msg["method"], "session/update", "expected an update: {msg}");
        msg["params"]["update"].clone()
    }

    /// session/new in `cwd`; returns the session id.
    async fn new_session(&mut self, cwd: &Path) -> String {
        let result = self
            .call("session/new", json!({"cwd": cwd, "mcpServers": []}))
            .await;
        let usage = self.update().await;
        assert_eq!(usage["sessionUpdate"], "usage_update");
        result["sessionId"].as_str().unwrap().to_string()
    }

    /// Initialize with no capabilities and open one session.
    async fn start(&mut self, cwd: &Path) -> String {
        self.initialize(json!({})).await;
        self.new_session(cwd).await
    }

    async fn prompt(&mut self, session: &str, text: &str) -> u64 {
        self.request(
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type": "text", "text": text}]}),
        )
        .await
    }

    /// Read to the end of the turn started by request `id`: the updates it
    /// streamed and its response. Also consumes the context gauge that
    /// follows every turn, so the next read starts clean.
    async fn turn_end(&mut self, id: u64) -> (Vec<Value>, Value) {
        let (before, response) = self.response(id).await;
        let usage = self.update().await;
        assert_eq!(usage["sessionUpdate"], "usage_update");
        let updates = before
            .into_iter()
            .map(|m| {
                assert_eq!(m["method"], "session/update", "{m}");
                m["params"]["update"].clone()
            })
            .collect();
        (updates, response)
    }

    /// The next message, which must be a request from the agent.
    async fn agent_request(&mut self, method: &str) -> Value {
        let msg = self.recv().await;
        assert_eq!(msg["method"], method, "{msg}");
        assert!(msg["id"].is_number(), "{msg}");
        msg
    }

    async fn answer(&mut self, request: &Value, result: Value) {
        self.send(json!({"jsonrpc": "2.0", "id": request["id"], "result": result}))
            .await;
    }

    async fn select(&mut self, request: &Value, option_id: &str) {
        let result = json!({"outcome": {"outcome": "selected", "optionId": option_id}});
        schema_check("RequestPermissionResponse", &result);
        self.answer(request, result).await;
    }

    /// Disconnect and wait for the server loop to end cleanly.
    async fn finish(mut self) {
        self.to_server.take();
        tokio::time::timeout(Duration::from_secs(20), self.server)
            .await
            .expect("the server did not stop after the client disconnected")
            .unwrap()
            .unwrap();
    }
}

fn chunk(kind: &str, text: &str, message_id: &str) -> Value {
    json!({
        "sessionUpdate": kind,
        "content": {"type": "text", "text": text},
        "messageId": message_id,
    })
}

fn kinds(updates: &[Value]) -> Vec<&str> {
    updates
        .iter()
        .map(|u| u["sessionUpdate"].as_str().unwrap())
        .collect()
}

// -------------------------------------------------- schema validation

/// The official schema's `$defs`, when `ACP_SCHEMA` points at a copy.
fn schema_defs() -> Option<&'static Value> {
    static DEFS: std::sync::OnceLock<Option<Value>> = std::sync::OnceLock::new();
    DEFS.get_or_init(|| {
        let path = std::env::var_os("ACP_SCHEMA")?;
        let text = std::fs::read_to_string(&path).expect("ACP_SCHEMA is not readable");
        let schema: Value = serde_json::from_str(&text).expect("ACP_SCHEMA is not JSON");
        Some(schema["$defs"].clone())
    })
    .as_ref()
}

fn schema_check(def: &str, value: &Value) {
    let Some(defs) = schema_defs() else { return };
    assert!(defs.get(def).is_some(), "the schema has no {def}");
    if let Err(e) = check(&defs[def], defs, value, def) {
        panic!("not a valid {def}: {e}\n{value:#}");
    }
}

fn type_is(name: &str, v: &Value) -> bool {
    match name {
        "object" => v.is_object(),
        "array" => v.is_array(),
        "string" => v.is_string(),
        "boolean" => v.is_boolean(),
        "null" => v.is_null(),
        "integer" => v.is_i64() || v.is_u64(),
        "number" => v.is_number(),
        _ => true,
    }
}

fn deref<'a>(schema: &'a Value, defs: &'a Value) -> Option<&'a Value> {
    let name = schema.get("$ref")?.as_str()?.rsplit('/').next()?;
    Some(&defs[name])
}

/// `validate`, plus: an object may only use property names its schema
/// declares (JSON Schema itself lets a misspelled optional field through).
fn check(schema: &Value, defs: &Value, v: &Value, at: &str) -> std::result::Result<(), String> {
    validate(schema, defs, v, at)?;
    if let Some(obj) = v.as_object() {
        let mut known = HashSet::new();
        if declared(schema, defs, v, &mut known) {
            for key in obj.keys() {
                if !known.contains(key) {
                    return Err(format!("{at}.{key}: not a property the schema declares"));
                }
            }
        }
    }
    Ok(())
}

/// Collect the property names `schema` declares for `v` (through `$ref`,
/// `allOf`, and the `anyOf`/`oneOf` variants `v` matches). False = the
/// schema is free-form here and declares none.
fn declared(schema: &Value, defs: &Value, v: &Value, known: &mut HashSet<String>) -> bool {
    if schema.get("additionalProperties").is_some() {
        return false;
    }
    let mut any = false;
    if let Some(props) = schema.get("properties").and_then(Value::as_object) {
        known.extend(props.keys().cloned());
        any = true;
    }
    if let Some(target) = deref(schema, defs) {
        any |= declared(target, defs, v, known);
    }
    for part in schema["allOf"].as_array().into_iter().flatten() {
        any |= declared(part, defs, v, known);
    }
    for key in ["anyOf", "oneOf"] {
        for variant in schema[key].as_array().into_iter().flatten() {
            if validate(variant, defs, v, "").is_ok() {
                any |= declared(variant, defs, v, known);
            }
        }
    }
    any
}

/// A small JSON Schema validator: exactly the keywords the ACP schema uses.
fn validate(schema: &Value, defs: &Value, v: &Value, at: &str) -> std::result::Result<(), String> {
    if let Some(target) = deref(schema, defs) {
        validate(target, defs, v, at)?;
    }
    let type_ok = match schema.get("type") {
        Some(Value::String(t)) => type_is(t, v),
        Some(Value::Array(ts)) => ts.iter().any(|t| type_is(t.as_str().unwrap(), v)),
        _ => true,
    };
    if !type_ok {
        return Err(format!("{at}: expected type {}, got {v}", schema["type"]));
    }
    if let Some(c) = schema.get("const") {
        if c != v {
            return Err(format!("{at}: expected {c}, got {v}"));
        }
    }
    if let Some(options) = schema.get("enum").and_then(Value::as_array) {
        if !options.contains(v) {
            return Err(format!("{at}: {v} is not one of {options:?}"));
        }
    }
    for part in schema["allOf"].as_array().into_iter().flatten() {
        validate(part, defs, v, at)?;
    }
    for key in ["anyOf", "oneOf"] {
        let Some(variants) = schema.get(key).and_then(Value::as_array) else {
            continue;
        };
        let results: Vec<_> = variants.iter().map(|s| validate(s, defs, v, at)).collect();
        let matched = results.iter().filter(|r| r.is_ok()).count();
        if matched == 0 {
            // The most specific complaint is the one that got furthest in.
            let deepest = results
                .into_iter()
                .filter_map(std::result::Result::err)
                .max_by_key(|e| e.split(':').next().map_or(0, str::len));
            return Err(format!(
                "{at}: matches no {key} variant ({})",
                deepest.unwrap_or_default()
            ));
        }
        if key == "oneOf" && matched > 1 {
            return Err(format!("{at}: matches {matched} oneOf variants"));
        }
    }
    if let Some(not) = schema.get("not") {
        if validate(not, defs, v, at).is_ok() {
            return Err(format!("{at}: matches a schema it must not"));
        }
    }
    if let Some(obj) = v.as_object() {
        for key in schema["required"].as_array().into_iter().flatten() {
            if !obj.contains_key(key.as_str().unwrap()) {
                return Err(format!("{at}: missing required {key}"));
            }
        }
        let props = schema.get("properties").and_then(Value::as_object);
        for (key, child) in obj {
            let here = format!("{at}.{key}");
            match props.and_then(|p| p.get(key)) {
                Some(sub) => check(sub, defs, child, &here)?,
                None => match schema.get("additionalProperties") {
                    Some(Value::Bool(false)) => return Err(format!("{here}: not allowed")),
                    Some(sub @ Value::Object(_)) => check(sub, defs, child, &here)?,
                    _ => {}
                },
            }
        }
    }
    if let (Some(items), Some(list)) = (schema.get("items"), v.as_array()) {
        for (i, item) in list.iter().enumerate() {
            check(items, defs, item, &format!("{at}[{i}]"))?;
        }
    }
    if let Some(n) = v.as_f64() {
        if schema["minimum"].as_f64().is_some_and(|min| n < min) {
            return Err(format!("{at}: {v} is below the minimum"));
        }
        if schema["maximum"].as_f64().is_some_and(|max| n > max) {
            return Err(format!("{at}: {v} is above the maximum"));
        }
    }
    if let (Some(min), Some(s)) = (schema["minLength"].as_u64(), v.as_str()) {
        if (s.chars().count() as u64) < min {
            return Err(format!("{at}: shorter than {min}"));
        }
    }
    Ok(())
}

/// The validator itself must reject what it claims to: a wrong type, a
/// missing field, an unknown variant and a misspelled optional field.
#[test]
fn schema_validator_rejects_bad_shapes() {
    let defs = json!({
        "Update": {"oneOf": [
            {"type": "object", "properties": {"kind": {"const": "a"}}, "required": ["kind"],
             "allOf": [{"$ref": "#/$defs/A"}]},
            {"type": "object", "properties": {"kind": {"const": "b"}}, "required": ["kind"]},
        ]},
        "A": {"type": "object", "required": ["id"], "properties": {
            "id": {"type": "string"},
            "note": {"type": ["string", "null"]},
            "raw": {},
        }},
    });
    let ok = |v: Value| check(&defs["Update"], &defs, &v, "u");
    assert!(ok(json!({"kind": "a", "id": "x", "note": null, "raw": {"any": 1}})).is_ok());
    assert!(ok(json!({"kind": "b"})).is_ok());
    assert!(ok(json!({"kind": "a"})).is_err(), "missing required id");
    assert!(ok(json!({"kind": "a", "id": 7})).is_err(), "wrong type");
    assert!(ok(json!({"kind": "c"})).is_err(), "unknown variant");
    assert!(
        ok(json!({"kind": "a", "id": "x", "nota": "typo"})).is_err(),
        "a misspelled optional field"
    );
}

// ---------------------------------------------------------- handshake

#[tokio::test]
async fn initialize_negotiates_version_and_advertises_only_what_exists() {
    let scratch = Scratch::new();
    let mut c = Client::connect(TestHost::new(&scratch, true));
    let result = c.initialize(json!({})).await;
    assert_eq!(
        result,
        json!({
            "protocolVersion": 1,
            "agentCapabilities": {
                "loadSession": true,
                "promptCapabilities": {"image": true, "audio": false, "embeddedContext": true},
                "mcpCapabilities": {"http": true, "sse": false},
                "sessionCapabilities": {"list": {}, "resume": {}, "close": {}},
            },
            "agentInfo": {"name": "rift", "title": "Rift", "version": env!("CARGO_PKG_VERSION")},
            "authMethods": [],
        })
    );
    // A client asking for a newer protocol is answered with the latest
    // version this agent speaks.
    let id = c
        .request(
            "initialize",
            json!({"protocolVersion": 7, "clientCapabilities": {}}),
        )
        .await;
    let (_, response) = c.response(id).await;
    assert_eq!(response["result"]["protocolVersion"], 1);
    // No auth methods are advertised; the method itself is a no-op.
    assert_eq!(
        c.call("authenticate", json!({"methodId": "none"})).await,
        json!({})
    );
    c.finish().await;
}

#[tokio::test]
async fn new_session_returns_an_id_and_the_approval_modes() {
    let scratch = Scratch::new();
    let host = TestHost::new(&scratch, true);
    let mut c = Client::connect(host.clone());
    c.initialize(json!({})).await;
    let result = c
        .call(
            "session/new",
            json!({
                "cwd": scratch.work(),
                "mcpServers": [
                    {"name": "files", "command": "/bin/mcp-files", "args": ["--stdio"],
                     "env": [{"name": "TOKEN", "value": "t"}]},
                    {"type": "http", "name": "docs", "url": "https://mcp.example/", "headers": []},
                ],
            }),
        )
        .await;
    let modes = json!([
        {"id": "approve", "name": "Ask first",
         "description": "Ask before every write, edit and shell command"},
        {"id": "yolo", "name": "YOLO",
         "description": "Write, edit and run commands without asking; deny rules still refuse"},
    ]);
    assert_eq!(
        result,
        json!({
            "sessionId": "s1",
            "modes": {"currentModeId": "approve", "availableModes": modes},
            // The same switch as a config option, the protocol's newer form.
            "configOptions": [{
                "id": "mode",
                "name": "Approval",
                "description": "Whether rift asks before it writes, edits or runs commands",
                "category": "mode",
                "type": "select",
                "currentValue": "approve",
                "options": [
                    {"value": "approve", "name": "Ask first",
                     "description": "Ask before every write, edit and shell command"},
                    {"value": "yolo", "name": "YOLO",
                     "description": "Write, edit and run commands without asking; deny rules still refuse"},
                ],
            }],
        })
    );
    // The context gauge follows, as a usage update.
    let usage = c.update().await;
    assert_eq!(usage["sessionUpdate"], "usage_update");
    assert!(usage["used"].is_u64() && usage["size"].is_u64(), "{usage}");
    // The editor's MCP servers reached the session build; a client without
    // form elicitation gets no ask_user tool.
    assert_eq!(
        *host.specs.lock().unwrap(),
        vec![(false, vec!["files".to_string(), "docs".to_string()])]
    );
    c.finish().await;
}

#[tokio::test]
async fn new_session_refuses_a_cwd_that_is_not_an_absolute_existing_directory() {
    let scratch = Scratch::new();
    let host = TestHost::new(&scratch, true);
    let mut c = Client::connect(host.clone());
    c.initialize(json!({})).await;
    let missing = scratch.0.join("no-such-dir");
    let file = scratch.0.join("a-file");
    std::fs::write(&file, "x").unwrap();
    for cwd in [
        json!("relative/dir"),
        json!(missing),
        json!(file),
        json!(null),
    ] {
        let err = c
            .call_err("session/new", json!({"cwd": cwd, "mcpServers": []}))
            .await;
        assert_eq!(err["code"], -32602, "{cwd}: {err}");
    }
    // An SSE server was never advertised as supported.
    let err = c
        .call_err(
            "session/new",
            json!({"cwd": scratch.work(), "mcpServers": [
                {"type": "sse", "name": "old", "url": "https://x/", "headers": []}
            ]}),
        )
        .await;
    assert_eq!(err["code"], -32602, "{err}");
    assert!(host.specs.lock().unwrap().is_empty(), "nothing was built");
    c.finish().await;
}

// ------------------------------------------------------------- turns

#[tokio::test]
async fn prompt_streams_thought_and_message_chunks_then_ends_the_turn() {
    let scratch = Scratch::new();
    let host = TestHost::new(&scratch, true);
    host.model
        .script(vec![Step::Say("let me think", &["Hel", "lo."])]);
    let mut c = Client::connect(host.clone());
    let sid = c.start(&scratch.work()).await;

    let id = c.prompt(&sid, "hello there").await;
    assert_eq!(
        c.recv().await,
        json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": sid,
                "update": {
                    "sessionUpdate": "agent_thought_chunk",
                    "content": {"type": "text", "text": "let me think"},
                    "messageId": "msg_1",
                },
            },
        })
    );
    assert_eq!(
        c.update().await,
        chunk("agent_message_chunk", "Hel", "msg_2")
    );
    assert_eq!(
        c.update().await,
        chunk("agent_message_chunk", "lo.", "msg_2")
    );
    assert_eq!(
        c.recv().await,
        json!({"jsonrpc": "2.0", "id": id, "result": {"stopReason": "end_turn"}})
    );
    let usage = c.update().await;
    assert_eq!(usage["sessionUpdate"], "usage_update");
    assert_eq!(host.model.last_prompt().content, "hello there");
    c.finish().await;
}

#[tokio::test]
async fn bash_waits_for_permission_and_runs_once_allowed() {
    let scratch = Scratch::new();
    let host = TestHost::new(&scratch, true);
    host.model.script(vec![
        Step::Call("bash", json!({"command": "echo acp-ok"})),
        Step::Say("", &["ran it"]),
    ]);
    let mut c = Client::connect(host.clone());
    let sid = c.start(&scratch.work()).await;

    let id = c.prompt(&sid, "hello").await;
    assert_eq!(
        c.update().await,
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call_1",
            "title": "echo acp-ok",
            "kind": "execute",
            "status": "pending",
            "rawInput": {"command": "echo acp-ok"},
        })
    );
    let ask = c.agent_request("session/request_permission").await;
    assert_eq!(
        ask["params"],
        json!({
            "sessionId": sid,
            "toolCall": {"toolCallId": "call_1", "status": "pending"},
            "options": [
                {"optionId": "opt_0", "name": "Allow once", "kind": "allow_once"},
                {"optionId": "opt_1", "name": "Always allow 'echo acp-ok *'", "kind": "allow_always"},
                {"optionId": "opt_2", "name": "Allow all bash this session", "kind": "allow_always"},
                {"optionId": "opt_3", "name": "Deny", "kind": "reject_once"},
            ],
        })
    );
    c.select(&ask, "opt_0").await;
    assert_eq!(
        c.update().await,
        json!({"sessionUpdate": "tool_call_update", "toolCallId": "call_1", "status": "in_progress"})
    );
    let done = c.update().await;
    assert_eq!(done["sessionUpdate"], "tool_call_update");
    assert_eq!(done["toolCallId"], "call_1");
    assert_eq!(done["status"], "completed");
    assert_eq!(done["content"][0]["type"], "content");
    let output = done["content"][0]["content"]["text"].as_str().unwrap();
    assert!(output.contains("acp-ok"), "{done}");
    let (updates, response) = c.turn_end(id).await;
    assert_eq!(
        updates,
        vec![chunk("agent_message_chunk", "ran it", "msg_1")]
    );
    assert_eq!(response["result"], json!({"stopReason": "end_turn"}));
    c.finish().await;
}

/// The title is one line; a command with more to it is shown whole in the
/// request, so nobody approves what they could not read.
#[tokio::test]
async fn a_long_command_is_shown_in_full_before_it_is_approved() {
    let scratch = Scratch::new();
    let host = TestHost::new(&scratch, true);
    let command = "echo first\necho second> marker.txt";
    host.model
        .script(vec![Step::Call("bash", json!({"command": command}))]);
    let mut c = Client::connect(host.clone());
    let sid = c.start(&scratch.work()).await;
    let id = c.prompt(&sid, "hello").await;
    assert_eq!(c.update().await["title"], "echo first…");
    let ask = c.agent_request("session/request_permission").await;
    assert_eq!(
        ask["params"]["toolCall"],
        json!({
            "toolCallId": "call_1",
            "status": "pending",
            "content": [{"type": "content", "content": {
                "type": "text",
                "text": "```sh\necho first\necho second> marker.txt\n```",
            }}],
        })
    );
    c.select(&ask, "opt_3").await;
    c.turn_end(id).await;
    assert!(!scratch.work().join("marker.txt").exists());
    c.finish().await;
}

/// Every answer that is not an explicit allow must leave the command unrun:
/// a rejection, a cancelled outcome, an option that was never offered, a
/// client that cannot answer the method at all, and a malformed result.
#[tokio::test]
async fn bash_is_denied_by_anything_but_an_explicit_allow() {
    let answers = [
        json!({"result": {"outcome": {"outcome": "selected", "optionId": "opt_3"}}}),
        json!({"result": {"outcome": {"outcome": "cancelled"}}}),
        json!({"result": {"outcome": {"outcome": "selected", "optionId": "opt_99"}}}),
        json!({"result": {"outcome": {"outcome": "selected", "optionId": "allow"}}}),
        json!({"error": {"code": -32601, "message": "Method not found"}}),
        json!({"result": {}}),
        json!({"result": "yes"}),
    ];
    for answer in answers {
        let scratch = Scratch::new();
        let host = TestHost::new(&scratch, true);
        host.model.script(vec![
            Step::Call("bash", json!({"command": "echo denied> marker.txt"})),
            Step::Say("", &["understood"]),
        ]);
        let mut c = Client::connect(host.clone());
        let sid = c.start(&scratch.work()).await;
        let id = c.prompt(&sid, "hello").await;
        assert_eq!(c.update().await["sessionUpdate"], "tool_call");
        let ask = c.agent_request("session/request_permission").await;
        let mut reply = json!({"jsonrpc": "2.0", "id": ask["id"]});
        for (k, v) in answer.as_object().unwrap() {
            reply[k] = v.clone();
        }
        c.send(reply).await;
        let (updates, response) = c.turn_end(id).await;
        assert_eq!(response["result"]["stopReason"], "end_turn", "{answer}");
        assert_eq!(updates[0]["sessionUpdate"], "tool_call_update", "{answer}");
        assert_eq!(updates[0]["status"], "failed", "{answer}: {updates:?}");
        let why = updates[0]["content"][0]["content"]["text"]
            .as_str()
            .unwrap();
        assert!(why.contains("DENIED"), "{answer}: {why}");
        assert!(
            !scratch.work().join("marker.txt").exists(),
            "{answer}: the command ran"
        );
        c.finish().await;
    }
}

#[tokio::test]
async fn write_is_reviewed_as_a_diff_before_it_touches_disk() {
    let scratch = Scratch::new();
    let host = TestHost::new(&scratch, true);
    host.model.script(vec![
        Step::Call(
            "write",
            json!({"path": "notes.txt", "content": "one\ntwo\n"}),
        ),
        Step::Say("", &["written"]),
    ]);
    let mut c = Client::connect(host.clone());
    let sid = c.start(&scratch.work()).await;
    let file = scratch.work().join("notes.txt");
    let path = file.display().to_string();

    let id = c.prompt(&sid, "hello").await;
    assert_eq!(
        c.update().await,
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call_1",
            "title": "write notes.txt",
            "kind": "edit",
            "status": "pending",
            "rawInput": {"path": "notes.txt", "content": "one\ntwo\n"},
            "locations": [{"path": path}],
        })
    );
    let ask = c.agent_request("session/request_permission").await;
    assert_eq!(
        ask["params"],
        json!({
            "sessionId": sid,
            "toolCall": {
                "toolCallId": "call_1",
                "status": "pending",
                // A new file: no oldText.
                "content": [{"type": "diff", "path": path, "newText": "one\ntwo\n"}],
            },
            "options": [
                {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
                {"optionId": "allow_session", "name": "Always allow write this session", "kind": "allow_always"},
                {"optionId": "reject", "name": "Reject", "kind": "reject_once"},
            ],
        })
    );
    assert!(!file.exists(), "nothing is written before the answer");
    c.select(&ask, "allow").await;
    assert_eq!(
        c.update().await,
        json!({"sessionUpdate": "tool_call_update", "toolCallId": "call_1", "status": "in_progress"})
    );
    let done = c.update().await;
    assert_eq!(done["status"], "completed", "{done}");
    let result_line = done["content"][0].clone();
    assert_eq!(result_line["type"], "content");
    // The applied change, as a diff the client renders itself.
    assert_eq!(
        c.update().await,
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call_1",
            "content": [{"type": "diff", "path": path, "newText": "one\ntwo\n"}, result_line],
        })
    );
    let (_, response) = c.turn_end(id).await;
    assert_eq!(response["result"]["stopReason"], "end_turn");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "one\ntwo\n");
    c.finish().await;
}

#[tokio::test]
async fn a_rejected_write_never_reaches_disk() {
    let scratch = Scratch::new();
    let host = TestHost::new(&scratch, true);
    host.model.script(vec![
        Step::Call("write", json!({"path": "notes.txt", "content": "nope\n"})),
        Step::Say("", &["ok"]),
    ]);
    let mut c = Client::connect(host.clone());
    let sid = c.start(&scratch.work()).await;
    let id = c.prompt(&sid, "hello").await;
    assert_eq!(c.update().await["sessionUpdate"], "tool_call");
    let ask = c.agent_request("session/request_permission").await;
    c.select(&ask, "reject").await;
    let (updates, response) = c.turn_end(id).await;
    assert_eq!(updates[0]["status"], "failed", "{updates:?}");
    assert_eq!(response["result"]["stopReason"], "end_turn");
    assert!(!scratch.work().join("notes.txt").exists());
    c.finish().await;
}

/// The session modes are rift's approval switch: in YOLO nothing asks, and
/// an edit's applied change still arrives as a diff with both sides.
#[tokio::test]
async fn yolo_mode_applies_edits_without_asking_and_reports_the_diff() {
    let scratch = Scratch::new();
    let host = TestHost::new(&scratch, true);
    let file = scratch.work().join("notes.txt");
    std::fs::write(&file, "one\ntwo\n").unwrap();
    let path = file.display().to_string();
    host.model.script(vec![
        Step::Call(
            "edit",
            json!({"path": "notes.txt", "old_string": "two", "new_string": "2"}),
        ),
        Step::Say("", &["edited"]),
    ]);
    let mut c = Client::connect(host.clone());
    let sid = c.start(&scratch.work()).await;

    let err = c
        .call_err(
            "session/set_mode",
            json!({"sessionId": sid, "modeId": "plan"}),
        )
        .await;
    assert_eq!(err["code"], -32602, "{err}");
    let set = c
        .call(
            "session/set_mode",
            json!({"sessionId": sid, "modeId": "yolo"}),
        )
        .await;
    assert_eq!(set, json!({}));

    let id = c.prompt(&sid, "hello").await;
    let (updates, response) = c.turn_end(id).await;
    assert_eq!(response["result"]["stopReason"], "end_turn");
    assert_eq!(
        kinds(&updates),
        [
            "tool_call",
            "tool_call_update",
            "tool_call_update",
            "agent_message_chunk"
        ]
    );
    assert_eq!(updates[0]["status"], "in_progress", "nothing to wait for");
    assert_eq!(updates[1]["status"], "completed");
    assert_eq!(
        updates[2]["content"][0],
        json!({"type": "diff", "path": path, "oldText": "one\ntwo\n", "newText": "one\n2\n"})
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "one\n2\n");

    // Back to asking: the next write is reviewed again.
    c.call(
        "session/set_mode",
        json!({"sessionId": sid, "modeId": "approve"}),
    )
    .await;
    host.model.script(vec![Step::Call(
        "write",
        json!({"path": "notes.txt", "content": "three\n"}),
    )]);
    let id = c.prompt(&sid, "hello").await;
    assert_eq!(c.update().await["status"], "pending");
    let ask = c.agent_request("session/request_permission").await;
    // An existing file: the review carries its current text as oldText.
    assert_eq!(
        ask["params"]["toolCall"]["content"][0]["oldText"],
        "one\n2\n"
    );
    c.select(&ask, "reject").await;
    c.turn_end(id).await;
    c.finish().await;
}

/// The approval switch is also a session config option; whichever way the
/// client flips it, the other view is told, and the gate follows.
#[tokio::test]
async fn the_mode_is_also_a_config_option_and_both_views_stay_in_step() {
    let scratch = Scratch::new();
    let host = TestHost::new(&scratch, true);
    let mut c = Client::connect(host.clone());
    let sid = c.start(&scratch.work()).await;

    let id = c
        .request(
            "session/set_config_option",
            json!({"sessionId": sid, "configId": "mode", "value": "yolo"}),
        )
        .await;
    let (before, response) = c.response(id).await;
    // The answer is the complete option list, with the new value…
    let options = response["result"]["configOptions"].as_array().unwrap();
    assert_eq!(options.len(), 1, "{response}");
    assert_eq!(options[0]["id"], "mode");
    assert_eq!(options[0]["currentValue"], "yolo");
    // …and a client following `modes` hears about it too.
    assert_eq!(before.len(), 1, "{before:?}");
    assert_eq!(
        before[0]["params"]["update"],
        json!({"sessionUpdate": "current_mode_update", "currentModeId": "yolo"})
    );

    // It is the real switch: a write now applies without a request.
    host.model.script(vec![Step::Call(
        "write",
        json!({"path": "a.txt", "content": "a\n"}),
    )]);
    let id = c.prompt(&sid, "hello").await;
    let (updates, _) = c.turn_end(id).await;
    assert_eq!(updates[0]["status"], "in_progress", "{updates:?}");
    assert!(scratch.work().join("a.txt").exists());

    // Flipped back through session/set_mode, the option view follows.
    let id = c
        .request(
            "session/set_mode",
            json!({"sessionId": sid, "modeId": "approve"}),
        )
        .await;
    let (before, response) = c.response(id).await;
    assert_eq!(response["result"], json!({}));
    assert_eq!(before.len(), 1, "{before:?}");
    let update = &before[0]["params"]["update"];
    assert_eq!(update["sessionUpdate"], "config_option_update");
    assert_eq!(update["configOptions"][0]["currentValue"], "approve");

    // Anything that is not one of the two values is refused, switch untouched.
    for params in [
        json!({"sessionId": sid, "configId": "model", "value": "yolo"}),
        json!({"sessionId": sid, "configId": "mode", "value": "plan"}),
        json!({"sessionId": sid, "configId": "mode", "type": "boolean", "value": false}),
        json!({"sessionId": sid, "configId": "mode"}),
    ] {
        let err = c
            .call_err("session/set_config_option", params.clone())
            .await;
        assert_eq!(err["code"], -32602, "{params}: {err}");
    }
    host.model.script(vec![Step::Call(
        "write",
        json!({"path": "b.txt", "content": "b\n"}),
    )]);
    let id = c.prompt(&sid, "hello").await;
    assert_eq!(c.update().await["status"], "pending", "asking again");
    let ask = c.agent_request("session/request_permission").await;
    c.select(&ask, "reject").await;
    c.turn_end(id).await;
    assert!(!scratch.work().join("b.txt").exists());
    c.finish().await;
}

/// "Always allow … this session" from a review is remembered: the next
/// write applies with no second request.
#[tokio::test]
async fn allow_always_on_a_review_covers_the_rest_of_the_session() {
    let scratch = Scratch::new();
    let host = TestHost::new(&scratch, true);
    host.model.script(vec![
        Step::Call("write", json!({"path": "a.txt", "content": "a\n"})),
        Step::Call("write", json!({"path": "b.txt", "content": "b\n"})),
        Step::Say("", &["both written"]),
    ]);
    let mut c = Client::connect(host.clone());
    let sid = c.start(&scratch.work()).await;
    let id = c.prompt(&sid, "hello").await;
    assert_eq!(c.update().await["sessionUpdate"], "tool_call");
    let ask = c.agent_request("session/request_permission").await;
    c.select(&ask, "allow_session").await;
    // No further request from the agent: turn_end would fail on one.
    let (updates, response) = c.turn_end(id).await;
    assert_eq!(response["result"]["stopReason"], "end_turn");
    let second = updates
        .iter()
        .find(|u| u["toolCallId"] == "call_2" && u["status"] == "completed");
    assert!(second.is_some(), "{updates:?}");
    assert_eq!(
        std::fs::read_to_string(scratch.work().join("b.txt")).unwrap(),
        "b\n"
    );
    c.finish().await;
}

#[tokio::test]
async fn plan_tool_becomes_plan_updates() {
    let scratch = Scratch::new();
    let host = TestHost::new(&scratch, true);
    host.model.script(vec![
        Step::Call("plan", json!({"set": ["read the code", "fix the bug"]})),
        Step::Call("plan", json!({"done": 1})),
        Step::Say("", &["planned"]),
    ]);
    let mut c = Client::connect(host.clone());
    let sid = c.start(&scratch.work()).await;
    let id = c.prompt(&sid, "hello").await;
    let (updates, _) = c.turn_end(id).await;
    let plans: Vec<&Value> = updates
        .iter()
        .filter(|u| u["sessionUpdate"] == "plan")
        .collect();
    assert_eq!(
        plans,
        [
            &json!({"sessionUpdate": "plan", "entries": [
                {"content": "read the code", "priority": "medium", "status": "pending"},
                {"content": "fix the bug", "priority": "medium", "status": "pending"},
            ]}),
            &json!({"sessionUpdate": "plan", "entries": [
                {"content": "read the code", "priority": "medium", "status": "completed"},
                {"content": "fix the bug", "priority": "medium", "status": "pending"},
            ]}),
        ]
    );
    // The plan tool itself is an ordinary (ungated) tool call.
    assert_eq!(updates[0]["kind"], "think");
    assert_eq!(updates[0]["status"], "in_progress");
    c.finish().await;
}

// ------------------------------------------------------ cancellation

#[tokio::test]
async fn cancel_mid_turn_ends_the_prompt_with_the_cancelled_stop_reason() {
    let scratch = Scratch::new();
    let host = TestHost::new(&scratch, true);
    host.model.script(vec![Step::Stall("working on it")]);
    let mut c = Client::connect(host.clone());
    let sid = c.start(&scratch.work()).await;
    let id = c.prompt(&sid, "hello").await;
    // The model is mid-stream…
    assert_eq!(
        c.update().await,
        chunk("agent_message_chunk", "working on it", "msg_1")
    );
    c.notify("session/cancel", json!({"sessionId": sid})).await;
    let (updates, response) = c.turn_end(id).await;
    assert_eq!(
        response,
        json!({"jsonrpc": "2.0", "id": id, "result": {"stopReason": "cancelled"}})
    );
    assert!(updates.is_empty(), "no cancellation chatter: {updates:?}");

    // The session is usable again.
    let id = c.prompt(&sid, "hello again").await;
    let (_, response) = c.turn_end(id).await;
    assert_eq!(response["result"]["stopReason"], "end_turn");
    c.finish().await;
}

#[tokio::test]
async fn cancel_while_asking_permission_denies_and_reports_cancelled() {
    let scratch = Scratch::new();
    let host = TestHost::new(&scratch, true);
    host.model.script(vec![Step::Call(
        "bash",
        json!({"command": "echo cancelled> marker.txt"}),
    )]);
    let mut c = Client::connect(host.clone());
    let sid = c.start(&scratch.work()).await;
    let id = c.prompt(&sid, "hello").await;
    assert_eq!(c.update().await["sessionUpdate"], "tool_call");
    let ask = c.agent_request("session/request_permission").await;
    c.notify("session/cancel", json!({"sessionId": sid})).await;
    // What the protocol has the client do with its pending requests.
    c.answer(&ask, json!({"outcome": {"outcome": "cancelled"}}))
        .await;
    let (_, response) = c.turn_end(id).await;
    assert_eq!(response["result"], json!({"stopReason": "cancelled"}));
    assert!(!scratch.work().join("marker.txt").exists());
    c.finish().await;
}

// ------------------------------------------------------------ errors

#[tokio::test]
async fn malformed_and_out_of_order_messages_get_json_rpc_errors() {
    let scratch = Scratch::new();
    let mut c = Client::connect(TestHost::new(&scratch, true));

    // Not JSON at all: a parse error, with a null id.
    c.raw("{not json").await;
    let msg = c.recv().await;
    assert_eq!(msg["id"], Value::Null);
    assert_eq!(msg["error"]["code"], -32700, "{msg}");
    // Invalid UTF-8 is a parse error too, and the stream survives it.
    c.to_server
        .as_mut()
        .unwrap()
        .write_all(b"\xff\xfe\n")
        .await
        .unwrap();
    assert_eq!(c.recv().await["error"]["code"], -32700);
    // JSON, but not a message.
    for line in [
        "[]",
        "42",
        r#"{"jsonrpc":"2.0"}"#,
        r#"{"id":{},"method":"x"}"#,
    ] {
        c.raw(line).await;
        assert_eq!(c.recv().await["error"]["code"], -32600, "{line}");
    }
    // Blank lines are skipped.
    c.raw("").await;
    c.raw("   ").await;

    // Anything but initialize, before initialize.
    let err = c
        .call_err(
            "session/new",
            json!({"cwd": scratch.work(), "mcpServers": []}),
        )
        .await;
    assert_eq!(err["code"], -32600, "{err}");
    let err = c.call_err("no/such_method", json!({})).await;
    assert_eq!(err["code"], -32600, "{err}");
    let err = c
        .call_err("initialize", json!({"protocolVersion": "one"}))
        .await;
    assert_eq!(err["code"], -32602, "{err}");

    c.initialize(json!({})).await;
    // Unknown methods: an error for a request, silence for a notification.
    let err = c.call_err("no/such_method", json!({})).await;
    assert_eq!(err["code"], -32601, "{err}");
    assert_eq!(err["message"], "Method not found: no/such_method");
    c.notify("no/such_notification", json!({})).await;
    c.notify("$/cancel_request", json!({"requestId": 1})).await;
    // A response nobody is waiting for is ignored.
    c.send(json!({"jsonrpc": "2.0", "id": 9999, "result": {}}))
        .await;
    // Client-side methods rift does not implement stay unimplemented.
    let err = c.call_err("fs/read_text_file", json!({})).await;
    assert_eq!(err["code"], -32601, "{err}");

    // Unknown sessions: resource not found, naming the session.
    for (method, params) in [
        ("session/prompt", json!({"sessionId": "nope", "prompt": []})),
        (
            "session/set_mode",
            json!({"sessionId": "nope", "modeId": "yolo"}),
        ),
        (
            "session/set_config_option",
            json!({"sessionId": "nope", "configId": "mode", "value": "yolo"}),
        ),
        (
            "session/load",
            json!({"sessionId": "nope", "cwd": scratch.work(), "mcpServers": []}),
        ),
        (
            "session/resume",
            json!({"sessionId": "nope", "cwd": scratch.work()}),
        ),
    ] {
        let err = c.call_err(method, params).await;
        assert_eq!(err["code"], -32002, "{method}: {err}");
        assert_eq!(err["data"], json!({"sessionId": "nope"}), "{method}");
    }
    // Cancelling or closing a session that does not exist is harmless.
    c.notify("session/cancel", json!({"sessionId": "nope"}))
        .await;
    assert_eq!(
        c.call("session/close", json!({"sessionId": "nope"})).await,
        json!({})
    );

    // The connection survived all of it.
    let sid = c.new_session(&scratch.work()).await;
    let id = c.prompt(&sid, "hello").await;
    let (_, response) = c.turn_end(id).await;
    assert_eq!(response["result"]["stopReason"], "end_turn");
    c.finish().await;
}

#[tokio::test]
async fn bad_prompts_are_invalid_params() {
    let scratch = Scratch::new();
    let mut c = Client::connect(TestHost::new(&scratch, true));
    let sid = c.start(&scratch.work()).await;
    let prompts = [
        json!("just text"),
        json!([]),
        json!([{"type": "text", "text": "   "}]),
        json!([{"type": "text"}]),
        json!([{"type": "audio", "data": "AAAA", "mimeType": "audio/wav"}]),
        json!([{"type": "hologram"}]),
        json!([{"type": "image", "data": "AAAA", "mimeType": "text/plain"}]),
        json!([{"type": "text", "text": "/skill:no-such-skill go"}]),
    ];
    for prompt in prompts {
        let err = c
            .call_err(
                "session/prompt",
                json!({"sessionId": sid, "prompt": prompt}),
            )
            .await;
        assert_eq!(err["code"], -32602, "{prompt}: {err}");
    }
    // None of them left the session busy.
    let id = c.prompt(&sid, "hello").await;
    let (_, response) = c.turn_end(id).await;
    assert_eq!(response["result"]["stopReason"], "end_turn");
    c.finish().await;
}

#[tokio::test]
async fn a_second_prompt_while_one_is_running_is_refused() {
    let scratch = Scratch::new();
    let host = TestHost::new(&scratch, true);
    host.model.script(vec![Step::Stall("busy")]);
    let mut c = Client::connect(host.clone());
    let sid = c.start(&scratch.work()).await;
    let first = c.prompt(&sid, "hello").await;
    assert_eq!(c.update().await["sessionUpdate"], "agent_message_chunk");
    let second = c.prompt(&sid, "me too").await;
    let (_, refused) = c.response(second).await;
    assert_eq!(refused["error"]["code"], -32600, "{refused}");
    // The running turn is untouched and still answers.
    c.notify("session/cancel", json!({"sessionId": sid})).await;
    let (_, response) = c.turn_end(first).await;
    assert_eq!(response["result"]["stopReason"], "cancelled");
    c.finish().await;
}

#[tokio::test]
async fn a_failing_model_fails_the_prompt_not_the_connection() {
    let scratch = Scratch::new();
    let host = TestHost::new(&scratch, true);
    host.model.script(vec![Step::Fail("connection refused")]);
    let mut c = Client::connect(host.clone());
    let sid = c.start(&scratch.work()).await;
    let id = c.prompt(&sid, "hello").await;
    let (_, response) = c.turn_end(id).await;
    assert_eq!(response["error"]["code"], -32603, "{response}");
    let message = response["error"]["message"].as_str().unwrap();
    assert!(message.contains("connection refused"), "{message}");
    // The next prompt works.
    let id = c.prompt(&sid, "hello").await;
    let (_, response) = c.turn_end(id).await;
    assert_eq!(response["result"]["stopReason"], "end_turn");
    c.finish().await;
}

/// A panic under the agent takes its session down, not the connection —
/// and the prompt that was running is answered, never left hanging.
#[tokio::test]
async fn a_session_that_dies_mid_turn_still_answers_its_prompt() {
    let scratch = Scratch::new();
    let host = TestHost::new(&scratch, true);
    host.model.script(vec![Step::Panic]);
    let mut c = Client::connect(host.clone());
    let sid = c.start(&scratch.work()).await;
    let id = c.prompt(&sid, "hello").await;
    let (_, response) = c.response(id).await;
    assert_eq!(response["error"]["code"], -32603, "{response}");
    // The dead session refuses further prompts instead of swallowing them.
    let err = c
        .call_err(
            "session/prompt",
            json!({"sessionId": sid, "prompt": [{"type": "text", "text": "hello"}]}),
        )
        .await;
    assert_eq!(err["code"], -32603, "{err}");
    // Everything else carries on.
    let other = c.new_session(&scratch.work()).await;
    let id = c.prompt(&other, "hello").await;
    let (_, response) = c.turn_end(id).await;
    assert_eq!(response["result"]["stopReason"], "end_turn");
    c.finish().await;
}

/// The editor quits mid-turn: the turn is cancelled, the pending approval
/// is denied (never auto-approved), the session is saved, and the server
/// loop ends on its own.
#[tokio::test]
async fn disconnect_mid_turn_denies_what_was_pending_and_saves() {
    let scratch = Scratch::new();
    let host = TestHost::new(&scratch, true);
    host.model.script(vec![Step::Call(
        "bash",
        json!({"command": "echo gone> marker.txt"}),
    )]);
    let mut c = Client::connect(host.clone());
    let sid = c.start(&scratch.work()).await;
    c.prompt(&sid, "remember this line").await;
    assert_eq!(c.update().await["sessionUpdate"], "tool_call");
    c.agent_request("session/request_permission").await;
    c.finish().await; // drops the pipe; waits for the server to stop

    assert!(
        !scratch.work().join("marker.txt").exists(),
        "the command ran"
    );
    let saved = SessionStore::load(&host.sessions.join("s1.json")).unwrap();
    assert!(
        saved
            .messages
            .iter()
            .any(|m| m.content == "remember this line"),
        "the interrupted turn was saved"
    );
}

// ------------------------------------------------- sessions over time

#[tokio::test]
async fn sessions_list_load_resume_and_close() {
    let scratch = Scratch::new();
    let host = TestHost::new(&scratch, true);
    host.model.script(vec![Step::Say("", &["the answer"])]);
    let mut c = Client::connect(host.clone());
    let sid = c.start(&scratch.work()).await;
    let id = c.prompt(&sid, "the question").await;
    c.turn_end(id).await;

    // Listed, with an ISO 8601 timestamp; the cwd filter applies.
    let cwd = scratch.work().display().to_string();
    let listed = c.call("session/list", json!({"cwd": cwd})).await;
    assert_eq!(
        listed,
        json!({"sessions": [{
            "sessionId": "s1",
            "cwd": cwd,
            "title": "a title",
            "updatedAt": "2000-02-29T00:00:00Z",
        }]})
    );
    let elsewhere = c.call("session/list", json!({"cwd": scratch.0})).await;
    assert_eq!(elsewhere, json!({"sessions": []}));
    let err = c
        .call_err("session/list", json!({"cursor": "page-2"}))
        .await;
    assert_eq!(err["code"], -32602, "{err}");

    // An open session cannot be opened a second time.
    let again = json!({"sessionId": "s1", "cwd": cwd, "mcpServers": []});
    let err = c.call_err("session/load", again.clone()).await;
    assert_eq!(err["code"], -32602, "{err}");

    // Closed, it loads: the conversation replays before the response.
    assert_eq!(
        c.call("session/close", json!({"sessionId": "s1"})).await,
        json!({})
    );
    assert_eq!(
        c.call("session/close", json!({"sessionId": "s1"})).await,
        json!({})
    );
    let id = c.request("session/load", again).await;
    let (before, response) = c.response(id).await;
    let replayed: Vec<Value> = before
        .iter()
        .map(|m| m["params"]["update"].clone())
        .collect();
    assert_eq!(
        replayed,
        [
            chunk("user_message_chunk", "the question", "msg_1"),
            chunk("agent_message_chunk", "the answer", "msg_2"),
        ]
    );
    assert_eq!(response["result"]["modes"]["currentModeId"], "approve");
    assert!(response["result"].get("sessionId").is_none());
    assert_eq!(c.update().await["sessionUpdate"], "usage_update");

    // The loaded session carries on from its history.
    let id = c.prompt(&sid, "and then?").await;
    let (_, response) = c.turn_end(id).await;
    assert_eq!(response["result"]["stopReason"], "end_turn");
    let saved = SessionStore::load(&host.sessions.join("s1.json")).unwrap();
    let said: Vec<&str> = saved.messages.iter().map(|m| m.content.as_str()).collect();
    assert_eq!(
        said[1..],
        ["the question", "the answer", "and then?", "done"]
    );

    // session/resume reopens without replaying anything.
    c.call("session/close", json!({"sessionId": "s1"})).await;
    let id = c
        .request("session/resume", json!({"sessionId": "s1", "cwd": cwd}))
        .await;
    let (before, response) = c.response(id).await;
    assert!(before.is_empty(), "{before:?}");
    assert_eq!(response["result"]["modes"]["currentModeId"], "approve");
    c.finish().await;
}

// ------------------------------------------- client-dependent behaviour

/// A client with form elicitation gets the ask_user tool, and the model's
/// question arrives as an elicitation tied to the tool call.
#[tokio::test]
async fn ask_user_becomes_a_form_elicitation() {
    let scratch = Scratch::new();
    let host = TestHost::new(&scratch, true);
    host.model.script(vec![
        Step::Call(
            "ask_user",
            json!({"question": "Tabs or spaces?", "choices": ["tabs", "spaces"]}),
        ),
        Step::Say("", &["noted"]),
        Step::Call("ask_user", json!({"question": "Anything else?"})),
        Step::Say("", &["fine"]),
    ]);
    let mut c = Client::connect(host.clone());
    c.initialize(json!({"elicitation": {"form": {}}})).await;
    let sid = c.new_session(&scratch.work()).await;
    assert!(host.specs.lock().unwrap()[0].0, "ask_user is offered");

    let id = c.prompt(&sid, "hello").await;
    let call = c.update().await;
    assert_eq!(call["title"], "Tabs or spaces?");
    assert_eq!(call["status"], "in_progress");
    let ask = c.agent_request("elicitation/create").await;
    assert_eq!(
        ask["params"],
        json!({
            "sessionId": sid,
            "toolCallId": "call_1",
            "mode": "form",
            "message": "Tabs or spaces?",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "answer": {"type": "string", "title": "Answer", "enum": ["tabs", "spaces"]},
                },
                "required": ["answer"],
            },
        })
    );
    let accept = json!({"action": "accept", "content": {"answer": "spaces"}});
    schema_check("CreateElicitationResponse", &accept);
    c.answer(&ask, accept).await;
    let (updates, _) = c.turn_end(id).await;
    assert_eq!(updates[0]["status"], "completed");
    let told = updates[0]["content"][0]["content"]["text"]
        .as_str()
        .unwrap();
    assert!(told.contains("User answered: spaces"), "{told}");

    // A declined question is a dismissed one, not an error.
    let id = c.prompt(&sid, "hello").await;
    assert_eq!(c.update().await["sessionUpdate"], "tool_call");
    let ask = c.agent_request("elicitation/create").await;
    assert!(ask["params"]["requestedSchema"]["properties"]["answer"]
        .get("enum")
        .is_none());
    c.answer(&ask, json!({"action": "decline"})).await;
    let (updates, response) = c.turn_end(id).await;
    assert_eq!(updates[0]["status"], "completed");
    let told = updates[0]["content"][0]["content"]["text"]
        .as_str()
        .unwrap();
    assert!(told.contains("dismissed"), "{told}");
    assert_eq!(response["result"]["stopReason"], "end_turn");
    c.finish().await;
}

/// rift's warnings: a notice for a client that shows notices, otherwise a
/// short agent message of their own.
#[tokio::test]
async fn warnings_are_notices_only_for_clients_that_show_them() {
    // The model leaks a template token; rift strips it and says so.
    let leaky: &[&str] = &["hi <|eot_id|>"];
    let scratch = Scratch::new();
    let host = TestHost::new(&scratch, true);
    host.model.script(vec![Step::Say("", leaky)]);
    let mut c = Client::connect(host.clone());
    c.initialize(json!({"session": {"notices": {}}})).await;
    let sid = c.new_session(&scratch.work()).await;
    let id = c.prompt(&sid, "hello").await;
    let (updates, _) = c.turn_end(id).await;
    assert_eq!(
        updates[1],
        json!({
            "sessionUpdate": "notice",
            "severity": "warning",
            "title": "stripped leaked template tokens from output",
        })
    );
    c.finish().await;

    let scratch = Scratch::new();
    let host = TestHost::new(&scratch, true);
    host.model.script(vec![Step::Say("", leaky)]);
    let mut c = Client::connect(host.clone());
    let sid = c.start(&scratch.work()).await;
    let id = c.prompt(&sid, "hello").await;
    let (updates, _) = c.turn_end(id).await;
    assert_eq!(
        kinds(&updates),
        ["agent_message_chunk", "agent_message_chunk"]
    );
    assert_eq!(
        updates[1],
        chunk(
            "agent_message_chunk",
            "\n\n> **rift:** stripped leaked template tokens from output\n\n",
            "msg_2"
        )
    );
    c.finish().await;
}

/// What the editor attaches to a prompt reaches the model the way the TUI's
/// own @-mentions and --attach do.
#[tokio::test]
async fn prompt_content_blocks_become_mentions_and_attachments() {
    let scratch = Scratch::new();
    let host = TestHost::new(&scratch, true);
    let work = scratch.work();
    std::fs::create_dir_all(work.join("my src")).unwrap();
    std::fs::write(
        work.join("my src").join("lib.rs"),
        "pub fn hello() -> u32 {\n    7\n}\n",
    )
    .unwrap();
    let uri = format!(
        "file://{}{}/my%20src/lib.rs",
        if cfg!(windows) { "/" } else { "" },
        work.display().to_string().replace('\\', "/")
    );
    let mut c = Client::connect(host.clone());
    let sid = c.start(&work).await;
    let id = c
        .request(
            "session/prompt",
            json!({"sessionId": sid, "prompt": [
                {"type": "text", "text": "look at "},
                {"type": "resource_link", "uri": uri, "name": "lib.rs"},
                {"type": "text", "text": " and "},
                {"type": "resource", "resource": {"uri": "untitled:scratch", "text": "let x = 1;"}},
                {"type": "text", "text": " with "},
                {"type": "resource_link", "uri": "https://example.com/spec", "name": "spec"},
                {"type": "image", "data": "aGk=", "mimeType": "image/png"},
            ]}),
        )
        .await;
    let (_, response) = c.turn_end(id).await;
    assert_eq!(response["result"]["stopReason"], "end_turn");
    let prompt = host.model.last_prompt();
    // Named the way the URI spelled it, relative to the session's cwd.
    let rel = "my src/lib.rs";
    assert!(
        prompt.content.starts_with(&format!(
            "look at @{rel} and @untitled:scratch with https://example.com/spec"
        )),
        "{}",
        prompt.content
    );
    assert!(
        prompt
            .content
            .contains(&format!("of {rel} — mentioned as @{rel}]")),
        "the referenced file is attached like an @-mention: {}",
        prompt.content
    );
    assert!(
        prompt.content.contains("pub fn hello() -> u32"),
        "{}",
        prompt.content
    );
    assert!(
        prompt
            .content
            .contains("[attached file untitled:scratch]\nlet x = 1;"),
        "{}",
        prompt.content
    );
    assert_eq!(prompt.images, ["data:image/png;base64,aGk="]);
    c.finish().await;
}

#[tokio::test]
async fn skills_are_advertised_as_commands_and_expand_like_the_tui() {
    let scratch = Scratch::new();
    let mut host = TestHost::new(&scratch, true);
    Arc::get_mut(&mut host).unwrap().skills = vec![Skill {
        name: "release".into(),
        description: "Cut a release".into(),
        body: "Bump, tag, publish.".into(),
        source: PathBuf::from("release/SKILL.md"),
    }];
    let mut c = Client::connect(host.clone());
    c.initialize(json!({})).await;
    c.call(
        "session/new",
        json!({"cwd": scratch.work(), "mcpServers": []}),
    )
    .await;
    assert_eq!(
        c.update().await,
        json!({
            "sessionUpdate": "available_commands_update",
            "availableCommands": [{
                "name": "skill:release",
                "description": "Cut a release",
                "input": {"hint": "task (optional)"},
            }],
        })
    );
    assert_eq!(c.update().await["sessionUpdate"], "usage_update");
    let id = c.prompt("s1", "/skill:release the patch").await;
    c.turn_end(id).await;
    assert_eq!(
        host.model.last_prompt().content,
        "Follow this skill's instructions.\n\n--- SKILL: release ---\nBump, tag, publish.\n--- END SKILL ---\n\nTask: the patch"
    );
    c.finish().await;
}

/// Two sessions on one connection are independent: a turn in one neither
/// blocks nor leaks into the other.
#[tokio::test]
async fn sessions_on_one_connection_are_independent() {
    let scratch = Scratch::new();
    let host = TestHost::new(&scratch, true);
    host.model.script(vec![Step::Stall("first is busy")]);
    let mut c = Client::connect(host.clone());
    let one = c.start(&scratch.work()).await;
    let two = c.new_session(&scratch.work()).await;
    assert_ne!(one, two);

    let stalled = c.prompt(&one, "hello").await;
    let msg = c.recv().await;
    assert_eq!(msg["params"]["sessionId"], one);
    // The second session answers while the first is still mid-turn.
    let id = c.prompt(&two, "hello").await;
    let (before, response) = c.response(id).await;
    assert_eq!(response["result"]["stopReason"], "end_turn");
    assert!(
        before.iter().all(|m| m["params"]["sessionId"] == two),
        "{before:?}"
    );
    assert_eq!(c.update().await["sessionUpdate"], "usage_update");

    c.notify("session/cancel", json!({"sessionId": one})).await;
    let (_, response) = c.turn_end(stalled).await;
    assert_eq!(response["result"]["stopReason"], "cancelled");
    c.finish().await;
}

// -------------------------------------------------------------- units

#[test]
fn permission_options_never_guess_at_unknown_choices() {
    let choices: Vec<String> = [
        "allow",
        "always allow edit this session",
        "always allow 'Edit(src/**)'",
        "sure, whatever",
        "deny",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let options = permission_options(&choices);
    let seen: Vec<(&str, &str, bool)> = options
        .iter()
        .map(|o| (o.id.as_str(), o.kind, o.allows))
        .collect();
    // The unrecognized choice is not offered at all; ids keep their slots.
    assert_eq!(
        seen,
        [
            ("opt_0", "allow_once", true),
            ("opt_1", "allow_always", true),
            ("opt_2", "allow_always", true),
            ("opt_4", "reject_once", false),
        ]
    );
    // The answer handed back is rift's own choice text, verbatim.
    assert_eq!(options[2].choice, "always allow 'Edit(src/**)'");
    assert_eq!(options[2].name, "Always allow 'Edit(src/**)'");
}

#[test]
fn mcp_servers_map_onto_rift_config_entries() {
    let servers = parse_mcp_servers(&json!([
        {"name": "files", "command": "/bin/files", "args": ["--root", "."],
         "env": [{"name": "A", "value": "1"}]},
        {"type": "http", "name": "docs", "url": "https://mcp.example/x",
         "headers": [{"name": "Authorization", "value": "Bearer t"}]},
    ]))
    .unwrap();
    assert_eq!(servers[0].0, "files");
    assert_eq!(servers[0].1.command, "/bin/files");
    assert_eq!(servers[0].1.args, ["--root", "."]);
    assert_eq!(servers[0].1.env["A"], "1");
    assert_eq!(servers[0].1.url, None);
    assert_eq!(servers[1].1.url.as_deref(), Some("https://mcp.example/x"));
    assert_eq!(servers[1].1.headers["Authorization"], "Bearer t");
    assert!(parse_mcp_servers(&Value::Null).unwrap().is_empty());
    for bad in [
        json!({}),
        json!([{"command": "x"}]),
        json!([{"name": "x"}]),
        json!([{"type": "http", "name": "x"}]),
        json!([{"type": "sse", "name": "x", "url": "https://x/"}]),
        json!([{"name": "x", "command": "y", "env": [{"name": "A"}]}]),
    ] {
        assert!(parse_mcp_servers(&bad).is_err(), "{bad}");
    }
}

#[test]
fn file_uris_resolve_to_local_paths_only() {
    if cfg!(windows) {
        assert_eq!(
            file_uri_path("file:///C:/Users/me/my%20file.rs"),
            Some(PathBuf::from("C:/Users/me/my file.rs"))
        );
        assert_eq!(
            file_uri_path(r"C:\x\y.rs"),
            Some(PathBuf::from(r"C:\x\y.rs"))
        );
    } else {
        assert_eq!(
            file_uri_path("file:///home/me/my%20file.rs"),
            Some(PathBuf::from("/home/me/my file.rs"))
        );
        assert_eq!(
            file_uri_path("file://localhost/etc/hosts"),
            Some(PathBuf::from("/etc/hosts"))
        );
        assert_eq!(
            file_uri_path("/abs/path.rs"),
            Some(PathBuf::from("/abs/path.rs"))
        );
    }
    for not_local in [
        "https://example.com/a",
        "file://server/share/a",
        "untitled:1",
        "a/b.rs",
        "",
    ] {
        assert_eq!(file_uri_path(not_local), None, "{not_local}");
    }
    assert_eq!(percent_decode("a%2Fb%zz%"), "a/b%zz%");
}

#[test]
fn timestamps_are_iso_8601_utc() {
    assert_eq!(iso8601(0), "1970-01-01T00:00:00Z");
    assert_eq!(iso8601(951_782_400), "2000-02-29T00:00:00Z");
    assert_eq!(
        iso8601(1_766_534_400 + 9 * 3_600 + 30 * 60 + 5),
        "2025-12-24T09:30:05Z"
    );
    assert_eq!(iso8601(4_102_444_799), "2099-12-31T23:59:59Z");
}

#[test]
fn tool_titles_and_kinds() {
    let args = |v: Value| v.as_object().cloned().unwrap();
    assert_eq!(
        tool_title("bash", &args(json!({"command": "cargo test\n--all"}))),
        "cargo test…"
    );
    assert_eq!(
        tool_title("read", &args(json!({"path": "src/a.rs", "limit": 5}))),
        "read src/a.rs"
    );
    assert_eq!(
        tool_title("grep", &args(json!({"pattern": "fn main"}))),
        "grep fn main"
    );
    assert_eq!(tool_title("repo_map", &args(json!({}))), "repo_map");
    assert_eq!(
        tool_title("bash", &args(json!({"command": "x".repeat(300)})))
            .chars()
            .count(),
        121
    );
    for (tool, kind) in [
        ("read", "read"),
        ("edit", "edit"),
        ("write", "edit"),
        ("bash", "execute"),
        ("grep", "search"),
        ("fetch", "fetch"),
        ("plan", "think"),
        ("mcp__files__stat", "other"),
    ] {
        assert_eq!(tool_kind(tool), kind);
    }
}

#[test]
fn code_fences_outgrow_the_backticks_inside() {
    assert_eq!(fenced("ls -la\n"), "```sh\nls -la\n```");
    assert_eq!(fenced("echo ```hi```"), "````sh\necho ```hi```\n````");
}

#[test]
fn oversized_diffs_fall_back_to_the_preview() {
    let big = "x".repeat(DIFF_TEXT_MAX);
    let preview = vec!["-a".to_string(), "+b".to_string()];
    let content = diff_content("/w/f.txt", Some("a"), &big, &preview);
    assert_eq!(content["type"], "content");
    assert_eq!(content["content"]["text"], "/w/f.txt\n-a\n+b");
    let small = diff_content("/w/f.txt", Some("a"), "b", &preview);
    assert_eq!(
        small,
        json!({"type": "diff", "path": "/w/f.txt", "oldText": "a", "newText": "b"})
    );
}
