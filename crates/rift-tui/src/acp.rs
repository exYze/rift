//! `rift acp`: an Agent Client Protocol (ACP) agent on stdio, so any ACP
//! client — Zed, the JetBrains IDEs, Neovim plugins — drives rift with no
//! rift-specific extension. JSON-RPC 2.0, one message per line: stdin
//! carries the client's messages, stdout carries ONLY protocol messages,
//! stderr stays human-readable diagnostics. The process exits when stdin
//! closes.
//!
//! **docs/ACP.md is the user-facing description** of what is implemented;
//! the tests in `acp/tests.rs` pin the wire shapes. Implemented against ACP
//! protocol version 1 (<https://agentclientprotocol.com>).
//!
//! Where `--serve` (docs/SERVE.md) is rift's own protocol for rift's own
//! extension, this is the standard one. Both sit on the same machinery: an
//! ACP session is an agent built exactly like any other rift launch in that
//! directory (same config, permission rules, approval mode and deny list —
//! `build_agent` in main.rs), and the post-turn bookkeeping, session
//! listing, history replay and `/skill:` expansion are the functions serve
//! uses (serve.rs), so the two cannot drift apart.
//!
//! Shape: one loop owns the connection ([`serve`]); each session is an actor
//! task that owns its agent ([`Session::run`]). A turn's events, approval
//! prompts and diff reviews are pumped by that actor in the order the agent
//! produced them, which is what lets a permission request name the tool call
//! announced just before it.
//!
//! Approval prompts become `session/request_permission` requests. Anything
//! but an explicit allow answer — a rejection, a cancellation, an error, an
//! option that was never offered, a client that went away — denies.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use rift_core::mcp::McpServerConfig;
use rift_core::{
    Agent, AgentEvent, AskRequest, EditReviewReply, EditReviewRequest, SessionStore, Skill, ToolCtx,
};
use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::serve::{autosave, expand_skill_prompt, idle_upkeep, transcript, Spoken};

/// The ACP protocol version this agent speaks (the current stable one).
pub(crate) const PROTOCOL_VERSION: u64 = 1;

/// Session modes: rift's approval switch (the TUI's /approve and /yolo).
const MODE_APPROVE: &str = "approve";
const MODE_YOLO: &str = "yolo";
/// (id, name, description) of each mode, in the order clients list them.
const MODES: [(&str, &str, &str); 2] = [
    (
        MODE_APPROVE,
        "Ask first",
        "Ask before every write, edit and shell command",
    ),
    (
        MODE_YOLO,
        "YOLO",
        "Write, edit and run commands without asking; deny rules still refuse",
    ),
];
/// The same switch as a session config option — the protocol's newer
/// surface for it (`modes` stays for the clients that predate it).
const CONFIG_MODE: &str = "mode";

/// A diff is sent to the client as full before/after text. Past this many
/// bytes (both sides together) the capped ± preview goes instead, so one
/// edit of a huge file can't put megabytes on the wire.
const DIFF_TEXT_MAX: usize = 1024 * 1024;

/// Embedded text resources are capped like `--attach` files.
const RESOURCE_TEXT_MAX: usize = 24_000;

/// Largest base64 image payload accepted (≈10 MB decoded, the TUI's cap).
const IMAGE_BASE64_MAX: usize = 14 * 1024 * 1024;

// ------------------------------------------------------------------ host

/// What a client asked a session to be opened with.
pub(crate) struct SessionSpec {
    /// The session's working directory — validated: absolute and existing.
    pub cwd: PathBuf,
    /// The client's own MCP servers for this session.
    pub mcp: Vec<(String, McpServerConfig)>,
    /// Some(id) = reopen that saved session; None = start a new one.
    pub load: Option<String>,
    /// The client can show a question (ACP form elicitation), so the model
    /// may be given the `ask_user` tool.
    pub ask_user: bool,
}

/// A ready session: the agent, where it autosaves, and its side channels.
pub(crate) struct SessionParts {
    pub agent: Agent,
    pub store: SessionStore,
    pub ask_rx: mpsc::UnboundedReceiver<AskRequest>,
    pub skills: Vec<Skill>,
    /// The saved history a reopened session resumed (empty for a new one).
    pub resumed: Vec<rift_ollama::Message>,
}

pub(crate) enum OpenError {
    /// No saved session has the requested id.
    NotFound,
    Failed(anyhow::Error),
}

impl From<anyhow::Error> for OpenError {
    fn from(e: anyhow::Error) -> Self {
        OpenError::Failed(e)
    }
}

pub(crate) type OpenFuture =
    Pin<Box<dyn Future<Output = std::result::Result<SessionParts, OpenError>> + Send>>;

/// One saved session, for `session/list`.
pub(crate) struct SessionEntry {
    pub id: String,
    pub cwd: String,
    pub title: Option<String>,
    /// Unix seconds of the last save.
    pub updated_at: u64,
}

/// Where sessions come from. The real one (main.rs) builds a full rift
/// agent per session; tests substitute a scripted model.
pub(crate) trait Host: Send + Sync + 'static {
    fn open(&self, spec: SessionSpec) -> OpenFuture;
    fn list(&self) -> Vec<SessionEntry>;
}

/// A session's ACP id: its autosave file's stem (the same stamp `--resume`
/// and the past-chats pickers show), so an id survives restarts.
pub(crate) fn session_id(path: &Path) -> String {
    path.file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// `rift acp`: serve the protocol on this process's stdin/stdout.
pub(crate) async fn run_stdio(host: Arc<dyn Host>) -> Result<()> {
    serve(
        tokio::io::BufReader::new(tokio::io::stdin()),
        tokio::io::stdout(),
        host,
    )
    .await
}

// ------------------------------------------------------------- json-rpc

struct RpcError {
    code: i64,
    message: String,
    data: Option<Value>,
}

impl RpcError {
    fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }
    fn parse_error(detail: impl std::fmt::Display) -> Self {
        Self::new(-32700, format!("Parse error: {detail}"))
    }
    fn invalid_request(detail: impl std::fmt::Display) -> Self {
        Self::new(-32600, format!("Invalid request: {detail}"))
    }
    fn method_not_found(method: &str) -> Self {
        Self::new(-32601, format!("Method not found: {method}"))
    }
    fn invalid_params(detail: impl std::fmt::Display) -> Self {
        Self::new(-32602, format!("Invalid params: {detail}"))
    }
    fn internal(detail: impl std::fmt::Display) -> Self {
        Self::new(-32603, format!("Internal error: {detail}"))
    }
    /// ACP's "resource not found", carrying the session id that missed.
    fn session_not_found(id: &str) -> Self {
        Self {
            code: -32002,
            message: format!("Session not found: {id}"),
            data: Some(json!({"sessionId": id})),
        }
    }
    fn json(&self) -> Value {
        let mut e = json!({"code": self.code, "message": self.message});
        if let Some(d) = &self.data {
            e["data"] = d.clone();
        }
        e
    }
}

/// The client's answer to one of our requests: its `result`, or its `error`.
type RpcReply = std::result::Result<Value, Value>;

/// The write side of the connection, shared by the loop and every session.
/// All output goes through one queue, so messages reach the client in the
/// order they were produced.
#[derive(Clone)]
struct Conn {
    out: mpsc::UnboundedSender<Value>,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<RpcReply>>>>,
    next_id: Arc<AtomicU64>,
}

impl Conn {
    fn send(&self, v: Value) {
        // A closed queue means the client is gone; nothing left to tell it.
        let _ = self.out.send(v);
    }
    fn respond(&self, id: &Value, result: Value) {
        self.send(json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }
    fn fail(&self, id: &Value, err: RpcError) {
        self.send(json!({"jsonrpc": "2.0", "id": id, "error": err.json()}));
    }
    fn update(&self, session: &str, update: Value) {
        self.send(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {"sessionId": session, "update": update},
        }));
    }
    /// Send a request to the client. The receiver yields its answer, or
    /// fails if the connection closes first.
    fn request(&self, method: &str, params: Value) -> oneshot::Receiver<RpcReply> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        if let Ok(mut pending) = self.pending.lock() {
            pending.insert(id, tx);
        }
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        rx
    }
    fn resolve(&self, id: u64, reply: RpcReply) {
        let waiter = self.pending.lock().ok().and_then(|mut p| p.remove(&id));
        if let Some(tx) = waiter {
            let _ = tx.send(reply);
        }
    }
    /// Abandon every request still waiting on the client: each waiter sees
    /// a failure, which every caller treats as "denied".
    fn abandon_requests(&self) {
        if let Ok(mut pending) = self.pending.lock() {
            pending.clear();
        }
    }
}

async fn write_loop<W: AsyncWrite + Unpin>(mut w: W, mut rx: mpsc::UnboundedReceiver<Value>) {
    while let Some(v) = rx.recv().await {
        // serde_json never emits a raw newline, so one value is one line.
        let mut line = v.to_string();
        line.push('\n');
        if w.write_all(line.as_bytes()).await.is_err() || w.flush().await.is_err() {
            break;
        }
    }
}

// ----------------------------------------------------------- connection

/// What the client said it can do, from `initialize`.
#[derive(Clone, Copy, Default)]
struct ClientCaps {
    /// `elicitation.form`: it can show a question with a form.
    elicitation: bool,
    /// `session.notices`: it can show `notice` updates.
    notices: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Open {
    New,
    /// Reopen and replay the conversation.
    Load,
    /// Reopen without replaying.
    Resume,
}

/// A finished `Host::open`, back on the connection loop.
struct Opened {
    id: Value,
    how: Open,
    cwd: PathBuf,
    /// The id a load/resume asked for.
    wanted: Option<String>,
    result: std::result::Result<SessionParts, OpenError>,
}

/// One prompt turn handed to a session.
struct Turn {
    id: Value,
    text: String,
    images: Vec<String>,
    cancel: CancellationToken,
}

/// The connection loop's side of a session.
struct SessionHandle {
    turns: mpsc::UnboundedSender<Turn>,
    /// Control handle for the switches flipped from the loop (approval
    /// mode). ToolCtx shares them behind Arcs, so the agent sees it at once.
    ctl: ToolCtx,
    cwd: PathBuf,
    skills: Vec<Skill>,
    /// A turn is running (or queued): prompts are refused until it answers.
    busy: Arc<AtomicBool>,
    /// The running turn's cancel switch.
    cancel: Option<CancellationToken>,
    /// Cancelled when the session is closed or the connection ends.
    closed: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

struct Server {
    conn: Conn,
    host: Arc<dyn Host>,
    opened_tx: mpsc::UnboundedSender<Opened>,
    initialized: bool,
    caps: ClientCaps,
    sessions: HashMap<String, SessionHandle>,
    /// Saved sessions being reopened right now (a second load of the same
    /// id must not build a second agent on the same file).
    opening: HashSet<String>,
    shutdown: CancellationToken,
}

/// Run the protocol over any line transport until the reader hits EOF.
pub(crate) async fn serve<R, W>(mut reader: R, writer: W, host: Arc<dyn Host>) -> Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (out_tx, out_rx) = mpsc::unbounded_channel::<Value>();
    let writer_task = tokio::spawn(write_loop(writer, out_rx));
    let (opened_tx, mut opened_rx) = mpsc::unbounded_channel::<Opened>();
    let mut server = Server {
        conn: Conn {
            out: out_tx,
            pending: Arc::default(),
            next_id: Arc::new(AtomicU64::new(1)),
        },
        host,
        opened_tx,
        initialized: false,
        caps: ClientCaps::default(),
        sessions: HashMap::new(),
        opening: HashSet::new(),
        shutdown: CancellationToken::new(),
    };

    // `buf` outlives the select: a read interrupted by the other branch
    // keeps its partial line and the next read continues it.
    let mut buf: Vec<u8> = Vec::new();
    loop {
        tokio::select! {
            read = reader.read_until(b'\n', &mut buf) => {
                match read {
                    Ok(0) => {
                        if !buf.is_empty() {
                            server.on_line(&std::mem::take(&mut buf));
                        }
                        break; // EOF: the client went away
                    }
                    Ok(_) => server.on_line(&std::mem::take(&mut buf)),
                    Err(e) => {
                        eprintln!("rift acp: reading from the client failed: {e}");
                        break;
                    }
                }
            }
            Some(opened) = opened_rx.recv() => server.on_opened(opened),
        }
    }

    server.close().await;
    drop(server);
    // Sessions have dropped their handles by now; let the writer flush what
    // is queued (bounded: a wedged pipe must not hold the process).
    let _ = tokio::time::timeout(Duration::from_secs(2), writer_task).await;
    Ok(())
}

impl Server {
    fn on_line(&mut self, raw: &[u8]) {
        if raw.iter().all(u8::is_ascii_whitespace) {
            return;
        }
        let msg: Value = match serde_json::from_slice(raw) {
            Ok(v) => v,
            Err(e) => {
                self.conn.fail(&Value::Null, RpcError::parse_error(e));
                return;
            }
        };
        let Some(obj) = msg.as_object() else {
            // Includes JSON-RPC batches (arrays), which ACP does not use.
            self.conn.fail(
                &Value::Null,
                RpcError::invalid_request("expected a JSON-RPC message object"),
            );
            return;
        };
        let id = obj.get("id").cloned();
        if let Some(id) = &id {
            if !(id.is_string() || id.is_number() || id.is_null()) {
                self.conn.fail(
                    &Value::Null,
                    RpcError::invalid_request("id must be a string or a number"),
                );
                return;
            }
        }
        match obj.get("method") {
            Some(Value::String(method)) => {
                let params = obj.get("params").cloned().unwrap_or(Value::Null);
                match id {
                    Some(id) => self.on_request(id, method, params),
                    // Notifications are never answered, known or not.
                    None => self.on_notification(method, &params),
                }
            }
            Some(_) => {
                self.conn.fail(
                    &id.unwrap_or(Value::Null),
                    RpcError::invalid_request("method must be a string"),
                );
            }
            // No method: the client's answer to one of our requests.
            None if obj.contains_key("result") || obj.contains_key("error") => {
                let Some(n) = id.as_ref().and_then(Value::as_u64) else {
                    eprintln!("rift acp: ignoring a response with an unknown id");
                    return;
                };
                let reply = match obj.get("error") {
                    Some(e) if !e.is_null() => Err(e.clone()),
                    _ => Ok(obj.get("result").cloned().unwrap_or(Value::Null)),
                };
                self.conn.resolve(n, reply);
            }
            None => {
                self.conn.fail(
                    &id.unwrap_or(Value::Null),
                    RpcError::invalid_request("neither a request nor a response"),
                );
            }
        }
    }

    fn on_request(&mut self, id: Value, method: &str, params: Value) {
        if method == "initialize" {
            return self.initialize(&id, &params);
        }
        if !self.initialized {
            self.conn.fail(
                &id,
                RpcError::invalid_request(format!("'{method}' before initialize")),
            );
            return;
        }
        match method {
            // rift has no login of its own (model credentials live in its
            // config/env); nothing is advertised, so this is a no-op.
            "authenticate" => self.conn.respond(&id, json!({})),
            "session/new" => self.open(id, &params, Open::New),
            "session/load" => self.open(id, &params, Open::Load),
            "session/resume" => self.open(id, &params, Open::Resume),
            "session/list" => self.list(&id, &params),
            "session/prompt" => self.prompt(id, &params),
            "session/set_mode" => self.set_mode(&id, &params),
            "session/set_config_option" => self.set_config_option(&id, &params),
            "session/close" => self.close_session(&id, &params),
            _ => self.conn.fail(&id, RpcError::method_not_found(method)),
        }
    }

    fn on_notification(&mut self, method: &str, params: &Value) {
        if method == "session/cancel" {
            let session = params["sessionId"].as_str().unwrap_or_default();
            if let Some(s) = self.sessions.get(session) {
                if let Some(cancel) = &s.cancel {
                    cancel.cancel();
                }
            }
        }
        // Anything else (`$/cancel_request`, extensions) is ignored: a
        // notification gets no response, so there is no way to refuse one.
    }

    fn initialize(&mut self, id: &Value, params: &Value) {
        let version = params["protocolVersion"].as_u64();
        if version.is_none_or(|v| v > u64::from(u16::MAX)) {
            self.conn.fail(
                id,
                RpcError::invalid_params("protocolVersion must be an integer"),
            );
            return;
        }
        let caps = &params["clientCapabilities"];
        self.caps = ClientCaps {
            elicitation: caps["elicitation"]["form"].is_object(),
            notices: caps["session"]["notices"].is_object(),
        };
        self.initialized = true;
        // Version negotiation: the requested version if we speak it,
        // otherwise our latest. We speak exactly one, so both are 1; a
        // client that cannot do 1 disconnects.
        self.conn.respond(
            id,
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "agentCapabilities": {
                    "loadSession": true,
                    "promptCapabilities": {
                        "image": true,
                        "audio": false,
                        "embeddedContext": true,
                    },
                    "mcpCapabilities": {"http": true, "sse": false},
                    "sessionCapabilities": {"list": {}, "resume": {}, "close": {}},
                },
                "agentInfo": {
                    "name": "rift",
                    "title": "Rift",
                    "version": env!("CARGO_PKG_VERSION"),
                },
                "authMethods": [],
            }),
        );
    }

    /// session/new, session/load and session/resume: validate, then build
    /// the agent off the loop (it probes the model server and starts MCP
    /// servers) so cancels and answers for other sessions keep flowing.
    fn open(&mut self, id: Value, params: &Value, how: Open) {
        let cwd = match session_cwd(params) {
            Ok(c) => c,
            Err(e) => return self.conn.fail(&id, e),
        };
        let mcp = match parse_mcp_servers(&params["mcpServers"]) {
            Ok(m) => m,
            Err(e) => return self.conn.fail(&id, RpcError::invalid_params(e)),
        };
        let wanted = if how == Open::New {
            None
        } else {
            let Some(sid) = params["sessionId"].as_str() else {
                return self
                    .conn
                    .fail(&id, RpcError::invalid_params("sessionId is required"));
            };
            if self.sessions.contains_key(sid) || self.opening.contains(sid) {
                return self.conn.fail(
                    &id,
                    RpcError::invalid_params(format!(
                        "session {sid} is already open on this connection"
                    )),
                );
            }
            self.opening.insert(sid.to_string());
            Some(sid.to_string())
        };
        let opening = self.host.open(SessionSpec {
            cwd: cwd.clone(),
            mcp,
            load: wanted.clone(),
            ask_user: self.caps.elicitation,
        });
        let done = self.opened_tx.clone();
        tokio::spawn(async move {
            let result = opening.await;
            let _ = done.send(Opened {
                id,
                how,
                cwd,
                wanted,
                result,
            });
        });
    }

    fn on_opened(&mut self, opened: Opened) {
        let Opened {
            id,
            how,
            cwd,
            wanted,
            result,
        } = opened;
        if let Some(sid) = &wanted {
            self.opening.remove(sid);
        }
        let parts = match result {
            Ok(p) => p,
            Err(OpenError::NotFound) => {
                let sid = wanted.unwrap_or_default();
                return self.conn.fail(&id, RpcError::session_not_found(&sid));
            }
            Err(OpenError::Failed(e)) => {
                return self.conn.fail(&id, RpcError::internal(format!("{e:#}")));
            }
        };
        let SessionParts {
            agent,
            store,
            ask_rx,
            skills,
            resumed,
        } = parts;
        let sid = session_id(store.path());
        if sid.is_empty() || self.sessions.contains_key(&sid) {
            return self.conn.fail(
                &id,
                RpcError::internal(format!("session id '{sid}' is not usable")),
            );
        }

        let ctl = agent.ctx().clone();
        let (ev_tx, ev_rx) = mpsc::unbounded_channel::<AgentEvent>();
        let (review_tx, review_rx) = mpsc::unbounded_channel::<EditReviewRequest>();
        // Every proposed write/edit comes here BEFORE it touches disk, with
        // the full before/after text: the diff the permission request shows.
        ctl.set_edit_review(Some(review_tx));
        // Background-task events surface through the same channel.
        ctl.bg().set_notify(ev_tx.clone());
        let (used, size) = agent.context_usage();
        let approve = ctl.approval_enabled();
        let (turns_tx, turns_rx) = mpsc::unbounded_channel::<Turn>();
        let busy = Arc::new(AtomicBool::new(false));
        let closed = self.shutdown.child_token();
        let mut session = Session {
            id: sid.clone(),
            cwd: cwd.clone(),
            conn: self.conn.clone(),
            ctl: ctl.clone(),
            caps: self.caps,
            busy: busy.clone(),
            closed: closed.clone(),
            calls: 0,
            messages: 0,
            message_id: None,
            thought_id: None,
            current: None,
            cancel: None,
        };

        // A loaded session replays its conversation before the response,
        // the way the client would have seen it live.
        if how == Open::Load {
            session.replay(&resumed);
        }
        let mut result = json!({
            "modes": modes_json(approve),
            "configOptions": config_options_json(approve),
        });
        if how == Open::New {
            result["sessionId"] = json!(sid);
        }
        self.conn.respond(&id, result);
        if !skills.is_empty() {
            // Skills and plugin commands, invoked as "/skill:<name> [task]"
            // exactly like the TUI and serve.
            let commands: Vec<Value> = skills
                .iter()
                .map(|s| {
                    json!({
                        "name": format!("skill:{}", s.name),
                        "description": s.description,
                        "input": {"hint": "task (optional)"},
                    })
                })
                .collect();
            self.conn.update(
                &sid,
                json!({"sessionUpdate": "available_commands_update", "availableCommands": commands}),
            );
        }
        self.conn.update(
            &sid,
            json!({"sessionUpdate": "usage_update", "used": used, "size": size}),
        );

        let task =
            tokio::spawn(session.run(agent, store, turns_rx, ask_rx, review_rx, ev_rx, ev_tx));
        self.sessions.insert(
            sid,
            SessionHandle {
                turns: turns_tx,
                ctl,
                cwd,
                skills,
                busy,
                cancel: None,
                closed,
                task,
            },
        );
    }

    fn list(&mut self, id: &Value, params: &Value) {
        // Everything fits in one page, so no cursor is ever handed out.
        if !params["cursor"].is_null() {
            return self
                .conn
                .fail(id, RpcError::invalid_params("unknown cursor"));
        }
        let only_cwd = params["cwd"].as_str().map(PathBuf::from);
        let sessions: Vec<Value> = self
            .host
            .list()
            .into_iter()
            // The protocol requires an absolute cwd on every entry.
            .filter(|s| Path::new(&s.cwd).is_absolute())
            .filter(|s| only_cwd.as_deref().is_none_or(|c| Path::new(&s.cwd) == c))
            .map(|s| {
                let mut entry = json!({
                    "sessionId": s.id,
                    "cwd": s.cwd,
                    "updatedAt": iso8601(s.updated_at),
                });
                if let Some(title) = s.title {
                    entry["title"] = json!(title);
                }
                entry
            })
            .collect();
        self.conn.respond(id, json!({"sessions": sessions}));
    }

    fn prompt(&mut self, id: Value, params: &Value) {
        let Some(sid) = params["sessionId"].as_str() else {
            return self
                .conn
                .fail(&id, RpcError::invalid_params("sessionId is required"));
        };
        let Some(session) = self.sessions.get_mut(sid) else {
            return self.conn.fail(&id, RpcError::session_not_found(sid));
        };
        let Some(blocks) = params["prompt"].as_array() else {
            return self.conn.fail(
                &id,
                RpcError::invalid_params("prompt must be an array of content blocks"),
            );
        };
        // One turn at a time per session (the TUI and serve have the same
        // rule): refused outright rather than queued behind the running one.
        if session.busy.load(Ordering::SeqCst) {
            return self.conn.fail(
                &id,
                RpcError::invalid_request(
                    "a prompt is already running in this session — cancel it or wait for its response",
                ),
            );
        }
        let (text, images) = match build_prompt(blocks, &session.cwd, &session.skills) {
            Ok(p) => p,
            Err(e) => return self.conn.fail(&id, RpcError::invalid_params(e)),
        };
        let cancel = CancellationToken::new();
        session.busy.store(true, Ordering::SeqCst);
        session.cancel = Some(cancel.clone());
        let turn = Turn {
            id,
            text,
            images,
            cancel,
        };
        if let Err(mpsc::error::SendError(turn)) = session.turns.send(turn) {
            // The session's task is gone (it can only have panicked).
            session.busy.store(false, Ordering::SeqCst);
            self.conn
                .fail(&turn.id, RpcError::internal("the session has stopped"));
        }
    }

    fn set_mode(&mut self, id: &Value, params: &Value) {
        let Some(sid) = params["sessionId"].as_str() else {
            return self
                .conn
                .fail(id, RpcError::invalid_params("sessionId is required"));
        };
        let Some(session) = self.sessions.get(sid) else {
            return self.conn.fail(id, RpcError::session_not_found(sid));
        };
        if let Err(e) = apply_mode(&session.ctl, &params["modeId"]) {
            return self.conn.fail(id, e);
        }
        // The config option is the same switch: keep that view current too.
        let options = config_options_json(session.ctl.approval_enabled());
        self.conn.update(
            sid,
            json!({"sessionUpdate": "config_option_update", "configOptions": options}),
        );
        self.conn.respond(id, json!({}));
    }

    fn set_config_option(&mut self, id: &Value, params: &Value) {
        let Some(sid) = params["sessionId"].as_str() else {
            return self
                .conn
                .fail(id, RpcError::invalid_params("sessionId is required"));
        };
        let Some(session) = self.sessions.get(sid) else {
            return self.conn.fail(id, RpcError::session_not_found(sid));
        };
        match params["configId"].as_str() {
            Some(CONFIG_MODE) => {}
            other => {
                return self.conn.fail(
                    id,
                    RpcError::invalid_params(format!(
                        "unknown config option {} (the only one is '{CONFIG_MODE}')",
                        other.map(|o| format!("'{o}'")).unwrap_or("(none)".into())
                    )),
                );
            }
        }
        if let Err(e) = apply_mode(&session.ctl, &params["value"]) {
            return self.conn.fail(id, e);
        }
        // The mode is the same switch: keep that view current too.
        let approve = session.ctl.approval_enabled();
        let mode = if approve { MODE_APPROVE } else { MODE_YOLO };
        self.conn.update(
            sid,
            json!({"sessionUpdate": "current_mode_update", "currentModeId": mode}),
        );
        // The answer is always the complete option list.
        self.conn
            .respond(id, json!({"configOptions": config_options_json(approve)}));
    }

    fn close_session(&mut self, id: &Value, params: &Value) {
        let Some(sid) = params["sessionId"].as_str() else {
            return self
                .conn
                .fail(id, RpcError::invalid_params("sessionId is required"));
        };
        // Closing cancels the session's work as session/cancel would, then
        // frees it: dropping the handle ends the task once its turn has
        // answered and saved. Already closed = the same empty result.
        if let Some(session) = self.sessions.remove(sid) {
            if let Some(cancel) = &session.cancel {
                cancel.cancel();
            }
            session.closed.cancel();
        }
        self.conn.respond(id, json!({}));
    }

    /// The client went away: cancel every turn, deny whatever was waiting
    /// on it, and give the sessions a moment to answer and autosave.
    async fn close(&mut self) {
        self.shutdown.cancel();
        self.conn.abandon_requests();
        let mut tasks = Vec::new();
        for (_, session) in self.sessions.drain() {
            if let Some(cancel) = &session.cancel {
                cancel.cancel();
            }
            tasks.push(session.task);
        }
        let all = async {
            for task in tasks {
                let _ = task.await;
            }
        };
        if tokio::time::timeout(Duration::from_secs(5), all)
            .await
            .is_err()
        {
            eprintln!("rift acp: a session did not stop in time; exiting anyway");
        }
    }
}

/// Flip a session's approval switch to the mode `wanted` names. It is one
/// atomic flag the agent shares, so it can flip mid-turn; like /yolo it
/// takes effect from the next gated action. Permission rules are untouched
/// — deny still refuses.
fn apply_mode(ctl: &ToolCtx, wanted: &Value) -> std::result::Result<(), RpcError> {
    match wanted.as_str() {
        Some(MODE_APPROVE) => ctl.set_approval(true),
        Some(MODE_YOLO) => ctl.set_approval(false),
        _ => {
            return Err(RpcError::invalid_params(format!(
                "unknown mode {wanted} (expected '{MODE_APPROVE}' or '{MODE_YOLO}')"
            )));
        }
    }
    Ok(())
}

fn modes_json(approve: bool) -> Value {
    let modes: Vec<Value> = MODES
        .iter()
        .map(|(id, name, description)| json!({"id": id, "name": name, "description": description}))
        .collect();
    json!({
        "currentModeId": if approve { MODE_APPROVE } else { MODE_YOLO },
        "availableModes": modes,
    })
}

/// The complete config option list: the approval mode, as a select.
fn config_options_json(approve: bool) -> Value {
    let values: Vec<Value> = MODES
        .iter()
        .map(|(id, name, description)| json!({"value": id, "name": name, "description": description}))
        .collect();
    json!([{
        "id": CONFIG_MODE,
        "name": "Approval",
        "description": "Whether rift asks before it writes, edits or runs commands",
        "category": "mode",
        "type": "select",
        "currentValue": if approve { MODE_APPROVE } else { MODE_YOLO },
        "options": values,
    }])
}

/// The session's working directory comes from the client: it must name a
/// real directory by absolute path before anything is built on it.
fn session_cwd(params: &Value) -> std::result::Result<PathBuf, RpcError> {
    let Some(cwd) = params["cwd"].as_str() else {
        return Err(RpcError::invalid_params("cwd is required"));
    };
    let path = PathBuf::from(cwd);
    if !path.is_absolute() {
        return Err(RpcError::invalid_params("cwd must be an absolute path"));
    }
    if !path.is_dir() {
        return Err(RpcError::invalid_params(format!(
            "cwd is not an existing directory: {cwd}"
        )));
    }
    Ok(path)
}

/// ACP `mcpServers` → rift's MCP config entries. stdio and streamable HTTP
/// map one to one; SSE is not advertised and is refused.
fn parse_mcp_servers(v: &Value) -> std::result::Result<Vec<(String, McpServerConfig)>, String> {
    let servers = match v {
        Value::Null => return Ok(vec![]),
        Value::Array(a) => a,
        _ => return Err("mcpServers must be an array".into()),
    };
    let pairs = |v: &Value, what: &str| -> std::result::Result<HashMap<String, String>, String> {
        let mut out = HashMap::new();
        for item in v.as_array().map(Vec::as_slice).unwrap_or_default() {
            match (item["name"].as_str(), item["value"].as_str()) {
                (Some(n), Some(val)) => {
                    out.insert(n.to_string(), val.to_string());
                }
                _ => {
                    return Err(format!(
                        "each MCP server {what} entry needs a name and a value"
                    ))
                }
            }
        }
        Ok(out)
    };
    let mut out = Vec::new();
    for s in servers {
        let Some(name) = s["name"].as_str().filter(|n| !n.trim().is_empty()) else {
            return Err("each MCP server needs a name".into());
        };
        let cfg = match s["type"].as_str() {
            Some("http") => {
                let Some(url) = s["url"].as_str() else {
                    return Err(format!("MCP server '{name}' needs a url"));
                };
                McpServerConfig {
                    command: String::new(),
                    args: vec![],
                    env: HashMap::new(),
                    url: Some(url.to_string()),
                    headers: pairs(&s["headers"], "header")?,
                }
            }
            None | Some("stdio") => {
                let Some(command) = s["command"].as_str().filter(|c| !c.trim().is_empty()) else {
                    return Err(format!("MCP server '{name}' needs a command"));
                };
                let args = s["args"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                McpServerConfig {
                    command: command.to_string(),
                    args,
                    env: pairs(&s["env"], "env")?,
                    url: None,
                    headers: HashMap::new(),
                }
            }
            Some(other) => {
                return Err(format!(
                    "MCP server '{name}': transport '{other}' is not supported (stdio and http are)"
                ));
            }
        };
        out.push((name.to_string(), cfg));
    }
    Ok(out)
}

// -------------------------------------------------------------- prompts

/// Turn a prompt's content blocks into the text (and images) of one rift
/// turn. Text is taken as typed; a file the client references gets the same
/// treatment as a typed `@path` (outline or head, images as attachments);
/// embedded text rides capped like `--attach`.
fn build_prompt(
    blocks: &[Value],
    cwd: &Path,
    skills: &[Skill],
) -> std::result::Result<(String, Vec<String>), String> {
    let mut text = String::new();
    let mut attached = String::new();
    let mut images: Vec<String> = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    for block in blocks {
        match block["type"].as_str() {
            Some("text") => {
                let Some(t) = block["text"].as_str() else {
                    return Err("a text block needs a text string".into());
                };
                text.push_str(t);
            }
            Some("resource_link") => {
                let Some(uri) = block["uri"].as_str() else {
                    return Err("a resource_link block needs a uri".into());
                };
                match file_uri_path(uri) {
                    Some(path) => {
                        let rel = mention_label(&path, cwd);
                        text.push_str(&format!("@{rel}"));
                        crate::app::attach_mention(
                            &rel,
                            &path,
                            &mut attached,
                            &mut notes,
                            &mut images,
                        );
                    }
                    // Not a local file (a web page, say): name it and let
                    // the model fetch it if it needs to.
                    None => text.push_str(uri),
                }
            }
            Some("resource") => {
                let resource = &block["resource"];
                let Some(uri) = resource["uri"].as_str() else {
                    return Err("a resource block needs resource.uri".into());
                };
                let label = match file_uri_path(uri) {
                    Some(path) => mention_label(&path, cwd),
                    None => uri.to_string(),
                };
                let mime = resource["mimeType"].as_str().unwrap_or_default();
                if let Some(body) = resource["text"].as_str() {
                    let capped: String = body.chars().take(RESOURCE_TEXT_MAX).collect();
                    let note = if capped.len() < body.len() {
                        " (truncated)"
                    } else {
                        ""
                    };
                    text.push_str(&format!("@{label}"));
                    attached.push_str(&format!("\n\n[attached file {label}{note}]\n{capped}"));
                } else if let Some(blob) = resource["blob"].as_str() {
                    if !mime.starts_with("image/") {
                        return Err(format!(
                            "binary resource {label} is not supported (only images are)"
                        ));
                    }
                    images.push(image_data_url(mime, blob)?);
                    text.push_str(&format!("@{label}"));
                    attached.push_str(&format!("\n\n[attached image {label}]"));
                } else {
                    return Err("a resource block needs resource.text or resource.blob".into());
                }
            }
            Some("image") => {
                let (Some(data), Some(mime)) = (block["data"].as_str(), block["mimeType"].as_str())
                else {
                    return Err("an image block needs data and mimeType".into());
                };
                if !mime.starts_with("image/") {
                    return Err(format!("'{mime}' is not an image type"));
                }
                images.push(image_data_url(mime, data)?);
                attached.push_str("\n\n[attached image]");
            }
            Some(other) => return Err(format!("'{other}' content is not supported")),
            None => return Err("every content block needs a type".into()),
        }
    }
    for note in &notes {
        eprintln!("rift acp: {note}");
    }
    // `/skill:<name> [task]` expands exactly like the TUI and serve.
    match expand_skill_prompt(&text, skills) {
        Ok(Some(expanded)) => text = expanded,
        Ok(None) => {}
        Err(name) => return Err(format!("unknown skill '{name}'")),
    }
    text.push_str(&attached);
    if text.trim().is_empty() && images.is_empty() {
        return Err("the prompt is empty".into());
    }
    Ok((text, images))
}

fn image_data_url(mime: &str, base64: &str) -> std::result::Result<String, String> {
    if base64.len() > IMAGE_BASE64_MAX {
        return Err("image is larger than 10 MB".into());
    }
    Ok(format!("data:{mime};base64,{base64}"))
}

/// How a referenced file is named to the model: relative to the session's
/// cwd when it lives there, its absolute path otherwise.
fn mention_label(path: &Path, cwd: &Path) -> String {
    path.strip_prefix(cwd).unwrap_or(path).display().to_string()
}

/// The local path a `file://` URI names (or a bare absolute path, which
/// some clients send); None for anything that is not a local file.
fn file_uri_path(uri: &str) -> Option<PathBuf> {
    let path = match uri.strip_prefix("file://") {
        Some(rest) => {
            let rest = rest.strip_prefix("localhost").unwrap_or(rest);
            if !rest.starts_with('/') {
                return None; // file://host/share — not a local path
            }
            let decoded = percent_decode(rest);
            // Windows drive form: file:///C:/dir → C:/dir
            let b = decoded.as_bytes();
            if b.len() >= 3 && b[1].is_ascii_alphabetic() && b[2] == b':' {
                PathBuf::from(&decoded[1..])
            } else {
                PathBuf::from(decoded)
            }
        }
        None => PathBuf::from(uri),
    };
    path.is_absolute().then_some(path)
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let hex = |c: u8| char::from(c).to_digit(16).map(|d| d as u8);
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(hi), Some(lo)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push(hi * 16 + lo);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Unix seconds → ISO 8601 UTC, e.g. `2026-12-24T09:30:00Z`.
fn iso8601(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Days-to-civil (Howard Hinnant's algorithm), valid for any date here.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3_600,
        rem % 3_600 / 60,
        rem % 60
    )
}

// ------------------------------------------------------------- sessions

/// A tool call as the client knows it.
struct ToolCall {
    id: String,
    name: String,
    title: String,
    /// A shell command the one-line title does not show in full.
    command: Option<String>,
    /// Between its ToolStart and its ToolResult.
    open: bool,
    /// The result line, kept so a diff that follows can sit beside it.
    preview: String,
}

/// A session's actor state: everything needed to turn the agent's events
/// into `session/update` notifications. Owned by the session's task.
struct Session {
    id: String,
    cwd: PathBuf,
    conn: Conn,
    ctl: ToolCtx,
    caps: ClientCaps,
    busy: Arc<AtomicBool>,
    closed: CancellationToken,
    /// Tool calls announced so far (ids are `call_<n>`).
    calls: u64,
    /// Messages started so far (ids are `msg_<n>`).
    messages: u64,
    /// The assistant message / thought being streamed by the current model
    /// call; a new call starts new ones.
    message_id: Option<String>,
    thought_id: Option<String>,
    /// The most recent tool call. The agent runs a turn's calls one after
    /// another, so events and prompts between a ToolStart and its
    /// ToolResult belong to this one.
    current: Option<ToolCall>,
    /// The running turn's cancel switch.
    cancel: Option<CancellationToken>,
}

/// A prompt whose turn has not answered yet. If the turn dies first (a
/// panic somewhere under the agent), dropping this answers for it: a client
/// must never be left waiting on a session that is gone.
struct Unanswered {
    conn: Conn,
    id: Option<Value>,
    busy: Arc<AtomicBool>,
}

impl Drop for Unanswered {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            self.busy.store(false, Ordering::SeqCst);
            self.conn
                .fail(&id, RpcError::internal("the session stopped unexpectedly"));
        }
    }
}

/// What to tell the client once a permission question is settled.
struct Verdict {
    allowed: Option<Value>,
    denied: Option<Value>,
}

impl Session {
    #[allow(clippy::too_many_arguments)] // the session's channels, each with one owner
    async fn run(
        mut self,
        mut agent: Agent,
        store: SessionStore,
        mut turns: mpsc::UnboundedReceiver<Turn>,
        mut asks: mpsc::UnboundedReceiver<AskRequest>,
        mut reviews: mpsc::UnboundedReceiver<EditReviewRequest>,
        mut events: mpsc::UnboundedReceiver<AgentEvent>,
        ev_tx: mpsc::UnboundedSender<AgentEvent>,
    ) {
        let closed = self.closed.clone();
        loop {
            // Events first, always: a ToolStart is queued before the tool
            // can ask anything, so draining events before prompts keeps
            // "announce the call, then ask about it" in order.
            tokio::select! {
                biased;
                Some(ev) = events.recv() => self.on_event(ev),
                Some(ask) = asks.recv() => self.on_ask(ask),
                Some(review) = reviews.recv() => self.on_review(review),
                turn = turns.recv() => {
                    let Some(turn) = turn else { break };
                    self.turn(
                        &mut agent, &store, turn, &mut asks, &mut reviews, &mut events, &ev_tx,
                    )
                    .await;
                }
                _ = closed.cancelled() => break,
            }
        }
        // The frontend channel outlives this task inside the registry
        // otherwise; background tasks then report to nobody.
        self.ctl.bg().clear_notify();
    }

    #[allow(clippy::too_many_arguments)] // see `run`
    async fn turn(
        &mut self,
        agent: &mut Agent,
        store: &SessionStore,
        turn: Turn,
        asks: &mut mpsc::UnboundedReceiver<AskRequest>,
        reviews: &mut mpsc::UnboundedReceiver<EditReviewRequest>,
        events: &mut mpsc::UnboundedReceiver<AgentEvent>,
        ev_tx: &mpsc::UnboundedSender<AgentEvent>,
    ) {
        self.cancel = Some(turn.cancel.clone());
        let mut unanswered = Unanswered {
            conn: self.conn.clone(),
            id: Some(turn.id.clone()),
            busy: self.busy.clone(),
        };
        if !turn.images.is_empty() {
            agent.attach_images(turn.images);
        }
        let result = {
            let run = agent.run_turn(&turn.text, ev_tx, &turn.cancel);
            tokio::pin!(run);
            loop {
                tokio::select! {
                    biased;
                    Some(ev) = events.recv() => self.on_event(ev),
                    Some(ask) = asks.recv() => self.on_ask(ask),
                    Some(review) = reviews.recv() => self.on_review(review),
                    r = &mut run => break r,
                }
            }
        };
        // Everything the turn produced goes out before its response.
        while let Ok(ev) = events.try_recv() {
            self.on_event(ev);
        }
        // Saved before answering: a response means the turn is on disk.
        autosave(agent, store, &self.cwd.display().to_string(), ev_tx);

        // A cancelled turn answers `cancelled` whatever else happened — the
        // client asked for it and must not see it as a failure.
        let outcome = if turn.cancel.is_cancelled() {
            Ok("cancelled")
        } else {
            match &result {
                Err(e) => Err(RpcError::internal(format!("{e:#}"))),
                // The loop ran out of rounds without a final answer (a turn
                // that wraps up on its last round did answer: end_turn).
                Ok(stats)
                    if stats.iterations >= agent.cfg.max_iterations
                        && !agent.messages.last().is_some_and(|m| {
                            m.role == rift_ollama::Role::Assistant && m.tool_calls.is_empty()
                        }) =>
                {
                    Ok("max_turn_requests")
                }
                Ok(_) => Ok("end_turn"),
            }
        };
        // Free the session before the response is on the wire: a client
        // may send its next prompt the moment it reads this one's answer.
        self.busy.store(false, Ordering::SeqCst);
        unanswered.id = None;
        match outcome {
            Ok(stop) => self.conn.respond(&turn.id, json!({"stopReason": stop})),
            Err(e) => self.conn.fail(&turn.id, e),
        }
        self.cancel = None;

        // Between-turn upkeep (compaction, context gauge) runs while the
        // client renders the reply — skipped when the session is closing.
        {
            let upkeep = idle_upkeep(agent, ev_tx);
            tokio::pin!(upkeep);
            loop {
                tokio::select! {
                    biased;
                    Some(ev) = events.recv() => self.on_event(ev),
                    _ = &mut upkeep => break,
                    _ = self.closed.cancelled() => break,
                }
            }
        }
        while let Ok(ev) = events.try_recv() {
            self.on_event(ev);
        }
    }

    fn update(&self, update: Value) {
        self.conn.update(&self.id, update);
    }

    fn next_message_id(&mut self) -> String {
        self.messages += 1;
        format!("msg_{}", self.messages)
    }

    fn chunk(&self, kind: &str, text: &str, message_id: &str) {
        self.update(json!({
            "sessionUpdate": kind,
            "content": {"type": "text", "text": text},
            "messageId": message_id,
        }));
    }

    /// session/load: the user/assistant exchanges of the saved history, as
    /// the chunks a live session would have streamed (the same selection
    /// serve replays — tool and system traffic stays out).
    fn replay(&mut self, history: &[rift_ollama::Message]) {
        for spoken in transcript(history) {
            let id = self.next_message_id();
            match spoken {
                Spoken::User(text) => {
                    self.chunk("user_message_chunk", rift_core::user_sent_text(text), &id)
                }
                Spoken::Assistant(text) => self.chunk("agent_message_chunk", text, &id),
            }
        }
    }

    fn on_event(&mut self, ev: AgentEvent) {
        match ev {
            // A new model call: whatever it says is a new message.
            AgentEvent::Iteration(_) => {
                self.message_id = None;
                self.thought_id = None;
            }
            AgentEvent::Thinking(text) => {
                let id = match self.thought_id.clone() {
                    Some(id) => id,
                    None => {
                        let id = self.next_message_id();
                        self.thought_id = Some(id.clone());
                        id
                    }
                };
                self.chunk("agent_thought_chunk", &text, &id);
            }
            AgentEvent::Content(text) => {
                let id = match self.message_id.clone() {
                    Some(id) => id,
                    None => {
                        let id = self.next_message_id();
                        self.message_id = Some(id.clone());
                        id
                    }
                };
                self.chunk("agent_message_chunk", &text, &id);
            }
            AgentEvent::ToolStart { name, args } => self.tool_start(name, &args),
            AgentEvent::ToolResult { ok, preview, .. } => self.tool_result(ok, preview),
            AgentEvent::EditDiff {
                path,
                diff,
                old,
                new,
            } => self.edit_diff(&path, &diff, old.as_deref(), &new),
            AgentEvent::Plan(items) => {
                // rift's checklist has no priorities and only done/not done.
                let entries: Vec<Value> = items
                    .iter()
                    .map(|p| {
                        json!({
                            "content": p.text,
                            "priority": "medium",
                            "status": if p.done { "completed" } else { "pending" },
                        })
                    })
                    .collect();
                self.update(json!({"sessionUpdate": "plan", "entries": entries}));
            }
            AgentEvent::Context { used, limit } => {
                self.update(json!({"sessionUpdate": "usage_update", "used": used, "size": limit}));
            }
            AgentEvent::Info(text) => self.note("info", &text),
            AgentEvent::Warning(text) => self.note("warning", &text),
            AgentEvent::TaskStarted { id, label } => {
                self.note("info", &format!("background task #{id} started: {label}"));
            }
            AgentEvent::TaskFinished {
                id,
                label,
                ok,
                preview,
            } => {
                let how = if ok { "finished" } else { "failed" };
                self.note(
                    if ok { "info" } else { "warning" },
                    &format!("background task #{id} {how}: {label}\n{preview}"),
                );
            }
            // Sub-agent progress, queue deliveries and the turn's own Done
            // have no ACP v1 counterpart here: the turn's end is the
            // session/prompt response.
            _ => {}
        }
    }

    /// rift's activity-log lines. A client that shows notices gets them as
    /// notices; otherwise warnings ride as a short agent message (the
    /// fallback the protocol names) and info lines stay in the log.
    fn note(&mut self, severity: &str, text: &str) {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        eprintln!("rift acp [{}] {severity}: {text}", self.id);
        // The stop reason already says a cancelled turn was cancelled.
        if self.cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
            return;
        }
        if self.caps.notices {
            let (title, rest) = text.split_once('\n').unwrap_or((text, ""));
            let mut notice =
                json!({"sessionUpdate": "notice", "severity": severity, "title": title});
            if !rest.trim().is_empty() {
                notice["description"] = json!(rest.trim());
            }
            self.update(notice);
        } else if severity == "warning" {
            let id = self.next_message_id();
            self.chunk(
                "agent_message_chunk",
                &format!("\n\n> **rift:** {}\n\n", text.replace('\n', " ")),
                &id,
            );
            // Whatever the model says next is its own message again.
            self.message_id = None;
        }
    }

    fn tool_start(&mut self, name: String, args_json: &str) {
        self.calls += 1;
        let id = format!("call_{}", self.calls);
        let args = serde_json::from_str::<Map<String, Value>>(args_json).unwrap_or_default();
        let title = tool_title(&name, &args);
        // write/edit/bash wait for approval while approval mode is on (an
        // allow rule may still wave them through); everything else is
        // running the moment it is announced.
        let gated = matches!(name.as_str(), "write" | "edit" | "bash");
        let status = if gated && self.ctl.approval_enabled() {
            "pending"
        } else {
            "in_progress"
        };
        let mut call = json!({
            "sessionUpdate": "tool_call",
            "toolCallId": id,
            "title": title,
            "kind": tool_kind(&name),
            "status": status,
            "rawInput": args,
        });
        if let Some(path) = args.get("path").and_then(Value::as_str) {
            if matches!(name.as_str(), "read" | "write" | "edit" | "outline") {
                call["locations"] = json!([{"path": self.absolute(path)}]);
            }
        }
        self.update(call);
        let command = args
            .get("command")
            .and_then(Value::as_str)
            .filter(|c| name == "bash" && c.trim() != title)
            .map(str::to_string);
        self.current = Some(ToolCall {
            id,
            name,
            title,
            command,
            open: true,
            preview: String::new(),
        });
    }

    fn tool_result(&mut self, ok: bool, preview: String) {
        let Some(call) = self.current.as_mut().filter(|c| c.open) else {
            return; // a result with no announced call: nothing to update
        };
        call.open = false;
        call.preview = preview;
        let mut update = json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": call.id,
            "status": if ok { "completed" } else { "failed" },
        });
        if !call.preview.is_empty() {
            update["content"] = json!([text_content(&call.preview)]);
        }
        self.update(update);
    }

    /// The change a write/edit applied, attached to its (already completed)
    /// tool call as a diff the client renders itself.
    fn edit_diff(&mut self, path: &str, preview: &[String], old: Option<&str>, new: &str) {
        let Some(call) = self.current.as_ref().filter(|c| !c.open) else {
            return;
        };
        let mut content = vec![diff_content(&self.absolute(path), old, new, preview)];
        if !call.preview.is_empty() {
            content.push(text_content(&call.preview));
        }
        self.update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": call.id,
            "content": content,
        }));
    }

    fn absolute(&self, path: &str) -> String {
        let p = Path::new(path);
        if p.is_absolute() {
            path.to_string()
        } else {
            self.cwd.join(p).display().to_string()
        }
    }

    /// The tool call a permission question is about, and what to send once
    /// it is answered. The agent's own write/edit/bash call is the open one;
    /// a question from elsewhere (a sub-agent working under an `agent` call,
    /// a background task) borrows the open call's card for the question, or
    /// announces a call of its own when nothing is open.
    fn permission_target(&mut self, kind: &str, question: &str) -> (Value, Verdict) {
        let running = |id: &str| json!({"sessionUpdate": "tool_call_update", "toolCallId": id, "status": "in_progress"});
        match self.current.as_ref().filter(|c| c.open) {
            Some(call) if call.name == kind => {
                let mut target = json!({"toolCallId": call.id, "status": "pending"});
                // The title is one capped line: a longer command is shown
                // whole before anyone is asked to allow it.
                if let Some(command) = &call.command {
                    target["content"] = json!([text_content(&fenced(command))]);
                }
                (
                    target,
                    Verdict {
                        allowed: Some(running(&call.id)),
                        denied: None,
                    },
                )
            }
            Some(call) => {
                let restore = json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": call.id,
                    "title": call.title,
                    "status": "in_progress",
                });
                (
                    json!({"toolCallId": call.id, "title": question, "status": "pending"}),
                    Verdict {
                        allowed: Some(restore.clone()),
                        denied: Some(restore),
                    },
                )
            }
            None => {
                self.calls += 1;
                let id = format!("call_{}", self.calls);
                self.update(json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": id,
                    "title": question,
                    "kind": tool_kind(kind),
                    "status": "pending",
                }));
                let done = |status: &str| json!({"sessionUpdate": "tool_call_update", "toolCallId": id, "status": status});
                (
                    json!({"toolCallId": id, "status": "pending"}),
                    Verdict {
                        allowed: Some(done("completed")),
                        denied: Some(done("failed")),
                    },
                )
            }
        }
    }

    /// The token that ends a wait on the client: the running turn's cancel,
    /// or the session closing when no turn is running.
    fn wait_until(&self) -> CancellationToken {
        self.cancel.clone().unwrap_or_else(|| self.closed.clone())
    }

    fn on_ask(&mut self, ask: AskRequest) {
        // The only question that is not an approval prompt is the model's
        // own `ask_user` call — a tool only a client with form elicitation
        // is given.
        let asking = self
            .current
            .as_ref()
            .is_some_and(|c| c.open && c.name == "ask_user");
        if asking && self.caps.elicitation {
            self.elicit(ask);
        } else {
            self.request_permission(ask);
        }
    }

    /// An approval prompt (bash, or a write/edit with no diff to review) as
    /// a `session/request_permission` request. rift's choices become the
    /// options; the answer is handed back as the exact choice text, which
    /// is what the approval gate matches — so anything else denies.
    fn request_permission(&mut self, ask: AskRequest) {
        let options = permission_options(&ask.choices);
        let kind = ask
            .question
            .strip_prefix("Allow ")
            .and_then(|q| q.split([' ', ':']).next())
            .unwrap_or("other")
            .to_string();
        let (mut tool_call, verdict) = self.permission_target(&kind, &ask.question);
        if !ask.detail.is_empty() {
            tool_call["content"] = json!([text_content(&ask.detail.join("\n"))]);
        }
        let wire: Vec<Value> = options
            .iter()
            .map(|o| json!({"optionId": o.id, "name": o.name, "kind": o.kind}))
            .collect();
        let answer = self.conn.request(
            "session/request_permission",
            json!({"sessionId": self.id, "toolCall": tool_call, "options": wire}),
        );
        let (conn, session, stop) = (self.conn.clone(), self.id.clone(), self.wait_until());
        tokio::spawn(async move {
            let picked = selected_option(answer, &stop).await;
            let choice = options.into_iter().find(|o| Some(&o.id) == picked.as_ref());
            match choice {
                Some(o) if o.allows => {
                    // Status first: the tool only resumes once the reply
                    // lands, so its result cannot overtake this.
                    if let Some(update) = verdict.allowed {
                        conn.update(&session, update);
                    }
                    let _ = ask.reply.send(o.choice);
                }
                other => {
                    if let Some(update) = verdict.denied {
                        conn.update(&session, update);
                    }
                    // A reject option answers with its own text; no answer
                    // at all drops the reply. Either way the gate denies.
                    if let Some(o) = other {
                        let _ = ask.reply.send(o.choice);
                    }
                }
            }
        });
    }

    /// A proposed write/edit, raised BEFORE it touches disk: the permission
    /// request carries the real diff, and the answer applies or denies it.
    fn on_review(&mut self, review: EditReviewRequest) {
        let path = review.path.display().to_string();
        let question = format!("Allow {}: {path}", review.tool);
        let (mut tool_call, verdict) = self.permission_target(&review.tool, &question);
        // The tool is parked on this review, so the file on disk is still
        // the "before": a missing file is a creation.
        let old = review.path.exists().then_some(review.old.as_str());
        tool_call["content"] = json!([diff_content(&path, old, &review.new, &[])]);
        let always = format!("Always allow {} this session", review.tool);
        let answer = self.conn.request(
            "session/request_permission",
            json!({
                "sessionId": self.id,
                "toolCall": tool_call,
                "options": [
                    {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
                    {"optionId": "allow_session", "name": always, "kind": "allow_always"},
                    {"optionId": "reject", "name": "Reject", "kind": "reject_once"},
                ],
            }),
        );
        let (conn, session, stop) = (self.conn.clone(), self.id.clone(), self.wait_until());
        let ctl = self.ctl.clone();
        tokio::spawn(async move {
            let picked = selected_option(answer, &stop).await;
            let allowed = match picked.as_deref() {
                Some("allow") => true,
                Some("allow_session") => {
                    ctl.approve_kind_for_session(&review.tool);
                    true
                }
                _ => false,
            };
            if allowed {
                if let Some(update) = verdict.allowed {
                    conn.update(&session, update);
                }
                let _ = review.reply.send(EditReviewReply::Apply(review.new));
            } else {
                if let Some(update) = verdict.denied {
                    conn.update(&session, update);
                }
                let _ = review.reply.send(EditReviewReply::Deny);
            }
        });
    }

    /// The model's `ask_user` question as an ACP form elicitation: one
    /// string field, a single-select when the model offered choices.
    /// Declined, dismissed or failed = the question was dismissed.
    fn elicit(&mut self, ask: AskRequest) {
        let mut field = json!({"type": "string", "title": "Answer"});
        if !ask.choices.is_empty() {
            field["enum"] = json!(ask.choices);
        }
        let mut params = json!({
            "sessionId": self.id,
            "mode": "form",
            "message": ask.question,
            "requestedSchema": {
                "type": "object",
                "properties": {"answer": field},
                "required": ["answer"],
            },
        });
        if let Some(call) = self.current.as_ref().filter(|c| c.open) {
            params["toolCallId"] = json!(call.id);
        }
        let answer = self.conn.request("elicitation/create", params);
        let stop = self.wait_until();
        tokio::spawn(async move {
            let reply = tokio::select! {
                r = answer => r.ok().and_then(std::result::Result::ok),
                _ = stop.cancelled() => None,
            };
            let text = reply
                .filter(|r| r["action"] == "accept")
                .and_then(|r| r["content"]["answer"].as_str().map(str::to_string));
            // Dropping the reply is the tool's "dismissed" path.
            if let Some(text) = text {
                let _ = ask.reply.send(text);
            }
        });
    }
}

/// Wait for the client's answer to a permission request and return the
/// option id it selected. None for everything else: the turn was cancelled,
/// the client answered `cancelled` or with an error, the answer is
/// malformed, or the connection closed.
async fn selected_option(
    answer: oneshot::Receiver<RpcReply>,
    stop: &CancellationToken,
) -> Option<String> {
    let reply = tokio::select! {
        r = answer => r.ok().and_then(std::result::Result::ok),
        _ = stop.cancelled() => None,
    }?;
    let outcome = &reply["outcome"];
    if outcome["outcome"] != "selected" {
        return None;
    }
    outcome["optionId"].as_str().map(str::to_string)
}

/// One permission option: what the client shows, and the rift choice text
/// it stands for.
struct PermissionOption {
    id: String,
    name: String,
    kind: &'static str,
    choice: String,
    allows: bool,
}

/// rift's approval choices → ACP permission options. Only choices whose
/// meaning is known are offered: an unrecognized one is left out rather
/// than guessed at, so it can never be mistaken for an allow.
fn permission_options(choices: &[String]) -> Vec<PermissionOption> {
    choices
        .iter()
        .enumerate()
        .filter_map(|(i, choice)| {
            let (kind, allows) = match choice.as_str() {
                "allow" | "allow once" => ("allow_once", true),
                "deny" => ("reject_once", false),
                c if c.starts_with("always allow ") || c.starts_with("allow all ") => {
                    ("allow_always", true)
                }
                _ => return None,
            };
            let mut name = choice.clone();
            if let Some(first) = name.get(..1) {
                name.replace_range(..1, &first.to_uppercase());
            }
            Some(PermissionOption {
                id: format!("opt_{i}"),
                name,
                kind,
                choice: choice.clone(),
                allows,
            })
        })
        .collect()
}

fn text_content(text: &str) -> Value {
    json!({"type": "content", "content": {"type": "text", "text": text}})
}

/// `code` as a Markdown code block (clients render content text as
/// Markdown), fenced with more backticks than the code itself contains.
fn fenced(code: &str) -> String {
    let mut longest = 0;
    let mut run = 0;
    for c in code.chars() {
        run = if c == '`' { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    let fence = "`".repeat(longest.max(2) + 1);
    format!("{fence}sh\n{}\n{fence}", code.trim_end_matches('\n'))
}

/// A change as ACP `diff` content (full before/after text; `old` None = a
/// new file). Oversized texts fall back to the ± preview as plain text.
fn diff_content(path: &str, old: Option<&str>, new: &str, preview: &[String]) -> Value {
    if old.map_or(0, str::len) + new.len() > DIFF_TEXT_MAX {
        let body = if preview.is_empty() {
            format!("{path}: change too large to show ({} bytes)", new.len())
        } else {
            format!("{path}\n{}", preview.join("\n"))
        };
        return text_content(&body);
    }
    let mut diff = json!({"type": "diff", "path": path, "newText": new});
    if let Some(old) = old {
        diff["oldText"] = json!(old);
    }
    diff
}

/// ACP's tool kind for a rift tool (picks the client's icon and grouping).
fn tool_kind(name: &str) -> &'static str {
    match name {
        "read" | "outline" => "read",
        "write" | "edit" => "edit",
        "bash" => "execute",
        "ls" | "grep" | "glob" | "repo_map" => "search",
        "fetch" | "web_search" => "fetch",
        "plan" | "decide" | "remember" => "think",
        _ => "other",
    }
}

/// A one-line title for a tool call: the command itself for bash, the tool
/// and its most telling argument otherwise.
fn tool_title(name: &str, args: &Map<String, Value>) -> String {
    let arg = |key: &str| {
        args.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let title = match name {
        "bash" => arg("command").map(str::to_string),
        "ask_user" => arg("question").map(str::to_string),
        _ => [
            "path",
            "pattern",
            "url",
            "query",
            "command",
            "description",
            "name",
        ]
        .iter()
        .find_map(|k| arg(k))
        .map(|v| format!("{name} {v}")),
    }
    .unwrap_or_else(|| name.to_string());
    let line = title.lines().next().unwrap_or_default();
    let mut out: String = line.chars().take(120).collect();
    if out.len() < title.len() {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests;
