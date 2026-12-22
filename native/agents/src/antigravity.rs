//! Antigravity, driven through Google's own ACP server (`agy acp`): JSON-RPC
//! 2.0, one object per line on stdio, Agent Client Protocol v1.
//!
//! Google's Antigravity terms (section 6, rewritten 2026-12-01) allow
//! "running the unmodified Antigravity harness through its supported
//! interfaces — such as wrapping it with a third-party user interface
//! (e.g., via agent client protocol)". They still forbid taking its
//! credentials (OAuth tokens) into other software, using it as a raw model
//! proxy, and sharing one person's entitlement across several people. So:
//!
//! - Only the person's own, unmodified `agy` runs, signed in as they left
//!   it. No credential file is read and no token or key is set here.
//! - Every turn is a full agent turn (`session/prompt`); nothing calls a
//!   model directly.
//! - Only the person's own chats use it: texting jobs, bots, teammates and
//!   orchestrator workers never pick it (engine.rs `text_job`,
//!   orchestrator.rs's agent list).
//!
//! One `agy acp` per chat, like Claude Code. A chat's ACP session is kept
//! (`session/load` after a restart). The chat's notes go ahead of its first
//! message, since ACP has no system prompt.

use std::{
    collections::HashMap,
    io::Write as _,
    path::Path,
    process::{Child, ChildStdin, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc, Condvar, Mutex,
    },
    time::Duration,
};

use base64::Engine as _;
use serde_json::{json, Value};

use crate::{
    driver::DriverEvent,
    process::{agent_command, kill, last_error_line, read_lines, run_with_timeout, tail_stderr},
    protocol::{Decision, Model, TurnStatus, Usage},
    tools::output_text,
};

pub const AGENT_ID: &str = "antigravity";
pub const AGENT_NAME: &str = "Antigravity";
/// Google's CLI.
pub const BINARY: &str = "agy";

const SETUP_TIMEOUT: Duration = Duration::from_secs(90);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// A turn can run a long time; it's stopped with `session/cancel`.
const TURN_TIMEOUT: Duration = Duration::from_secs(6 * 60 * 60);

pub const SIGNED_OUT: &str = "Antigravity is not logged in on this Mac. Open Terminal, run agy and sign in with Google, then send again.";

// ---------- Discovery ----------

/// `agy --version` → "1.4.2" (from "agy 1.4.2" or "Antigravity CLI v1.4.2").
pub fn parse_version(out: &str) -> Option<String> {
    out.split_whitespace()
        .map(|v| v.trim_start_matches('v'))
        .find(|v| v.chars().next().is_some_and(|c| c.is_ascii_digit()))
        .map(str::to_string)
}

pub fn version(bin: &Path) -> Option<String> {
    let out = run_with_timeout(
        agent_command(bin, &std::env::temp_dir()).arg("--version"),
        Duration::from_secs(10),
    )?;
    parse_version(&format!("{}\n{}", out.stdout, out.stderr))
}

/// Used until a chat the person started lists the models their plan has.
pub fn fallback_models() -> Vec<Model> {
    let efforts: Vec<String> = ["low", "medium", "high"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    [
        ("gemini-4-neon", "Gemini Neon"),
        ("gemini-helium", "Gemini Helium"),
        ("gemini-hydrogen", "Gemini Hydrogen"),
    ]
    .iter()
    .map(|(id, name)| Model {
        id: id.to_string(),
        name: name.to_string(),
        efforts: efforts.clone(),
        default_effort: Some("medium".into()),
    })
    .collect()
}

/// Choices of a `select` config option (flat, or in groups).
fn choices(option: &Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for o in option
        .get("options")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        match o.get("options").and_then(Value::as_array) {
            Some(group) => {
                for g in group {
                    if let Some(v) = g.get("value").and_then(Value::as_str) {
                        out.push((
                            v.to_string(),
                            g.get("name")
                                .and_then(Value::as_str)
                                .unwrap_or(v)
                                .to_string(),
                        ));
                    }
                }
            }
            None => {
                if let Some(v) = o.get("value").and_then(Value::as_str) {
                    out.push((
                        v.to_string(),
                        o.get("name")
                            .and_then(Value::as_str)
                            .unwrap_or(v)
                            .to_string(),
                    ));
                }
            }
        }
    }
    out
}

fn config_option<'a>(session: &'a Value, id: &str) -> Option<&'a Value> {
    session.get("configOptions")?.as_array()?.iter().find(|o| {
        o.get("id").and_then(Value::as_str) == Some(id)
            || o.get("category").and_then(Value::as_str) == Some(id)
    })
}

/// The models a new or loaded session offers (its `model` config option,
/// else ACP's `models`), with the thinking levels, and the current one.
pub fn models_of(session: &Value) -> Option<(Vec<Model>, String)> {
    let levels = config_option(session, "thought_level")
        .map(choices)
        .unwrap_or_default();
    let efforts: Vec<String> = levels.iter().map(|(v, _)| v.clone()).collect();
    let default_effort = config_option(session, "thought_level")
        .and_then(|o| o.get("currentValue"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| efforts.first().cloned());
    let (list, current): (Vec<(String, String)>, Option<String>) =
        match config_option(session, "model") {
            Some(o) => (
                choices(o),
                o.get("currentValue")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            ),
            None => {
                let m = session.get("models")?;
                let list = m
                    .get("availableModels")?
                    .as_array()?
                    .iter()
                    .filter_map(|x| {
                        let id = x.get("modelId").and_then(Value::as_str)?;
                        Some((
                            id.to_string(),
                            x.get("name")
                                .and_then(Value::as_str)
                                .unwrap_or(id)
                                .to_string(),
                        ))
                    })
                    .collect();
                (
                    list,
                    m.get("currentModelId")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                )
            }
        };
    if list.is_empty() {
        return None;
    }
    let models: Vec<Model> = list
        .into_iter()
        .map(|(id, name)| Model {
            id,
            name,
            efforts: efforts.clone(),
            default_effort: default_effort.clone(),
        })
        .collect();
    let default = current
        .filter(|c| models.iter().any(|m| &m.id == c))
        .unwrap_or_else(|| models[0].id.clone());
    Some((models, default))
}

/// What to send to pick `model` and `effort` in a session that offers
/// them: (method, params) pairs. A value the session doesn't offer is left
/// alone (the session keeps its own default).
pub fn picks(
    session_id: &str,
    session: &Value,
    model: &str,
    effort: Option<&str>,
) -> Vec<(&'static str, Value)> {
    let mut out = Vec::new();
    match config_option(session, "model") {
        Some(o) => {
            let id = o.get("id").and_then(Value::as_str).unwrap_or("model");
            let current = o.get("currentValue").and_then(Value::as_str);
            if current != Some(model) && choices(o).iter().any(|(v, _)| v == model) {
                out.push((
                    "session/set_config_option",
                    json!({"sessionId": session_id, "configId": id, "value": model}),
                ));
            }
        }
        None => {
            let offered = session
                .pointer("/models/availableModels")
                .and_then(Value::as_array)
                .is_some_and(|a| {
                    a.iter()
                        .any(|m| m.get("modelId").and_then(Value::as_str) == Some(model))
                });
            let current = session
                .pointer("/models/currentModelId")
                .and_then(Value::as_str);
            if offered && current != Some(model) {
                out.push((
                    "session/set_model",
                    json!({"sessionId": session_id, "modelId": model}),
                ));
            }
        }
    }
    if let (Some(e), Some(o)) = (effort, config_option(session, "thought_level")) {
        let id = o
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("thought_level");
        if o.get("currentValue").and_then(Value::as_str) != Some(e)
            && choices(o).iter().any(|(v, _)| v == e)
        {
            out.push((
                "session/set_config_option",
                json!({"sessionId": session_id, "configId": id, "value": e}),
            ));
        }
    }
    out
}

/// Plan mode for a read-only lookup, when the session has it.
pub fn read_only_mode(session_id: &str, session: &Value) -> Option<(&'static str, Value)> {
    let modes = session.pointer("/modes/availableModes")?.as_array()?;
    modes
        .iter()
        .any(|m| m.get("id").and_then(Value::as_str) == Some("plan"))
        .then(|| {
            (
                "session/set_mode",
                json!({"sessionId": session_id, "modeId": "plan"}),
            )
        })
}

// ---------- JSON-RPC 2.0 over stdio ----------

type Pending = Arc<Mutex<HashMap<String, mpsc::Sender<Result<Value, RpcError>>>>>;

#[derive(Clone, Debug, PartialEq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

impl RpcError {
    fn text(&self) -> String {
        if self.code == -32000 || looks_signed_out(&self.message) {
            SIGNED_OUT.to_string()
        } else {
            self.message.clone()
        }
    }
}

fn looks_signed_out(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    [
        "auth required",
        "authentication required",
        "not authenticated",
        "please sign in",
        "please log in",
        "login required",
    ]
    .iter()
    .any(|k| m.contains(k))
}

struct Peer {
    stdin: Mutex<ChildStdin>,
    pending: Pending,
    next: AtomicU64,
}

impl Peer {
    fn write(&self, msg: &Value) -> std::io::Result<()> {
        let mut s = self
            .stdin
            .lock()
            .map_err(|_| std::io::Error::other("stdin poisoned"))?;
        s.write_all(msg.to_string().as_bytes())?;
        s.write_all(b"\n")?;
        s.flush()
    }

    fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, RpcError> {
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = mpsc::channel();
        if let Ok(mut p) = self.pending.lock() {
            p.insert(json!(id).to_string(), tx);
        }
        if let Err(e) =
            self.write(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
        {
            return Err(RpcError {
                code: 0,
                message: e.to_string(),
            });
        }
        let answer = rx.recv_timeout(timeout);
        if let Ok(mut p) = self.pending.lock() {
            p.remove(&json!(id).to_string());
        }
        answer.unwrap_or_else(|_| {
            Err(RpcError {
                code: 0,
                message: format!("Antigravity didn't answer {method} in time."),
            })
        })
    }

    fn notify(&self, method: &str, params: Value) -> std::io::Result<()> {
        self.write(&json!({"jsonrpc": "2.0", "method": method, "params": params}))
    }

    fn respond(&self, id: &Value, result: Value) -> std::io::Result<()> {
        self.write(&json!({"jsonrpc": "2.0", "id": id, "result": result}))
    }

    fn respond_error(&self, id: &Value, message: &str) -> std::io::Result<()> {
        self.write(
            &json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": message}}),
        )
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Incoming {
    Notification {
        method: String,
        params: Value,
    },
    Request {
        id: Value,
        method: String,
        params: Value,
    },
}

/// One line from the agent: answers go to whoever asked, the rest to `on`.
fn route(line: &str, pending: &Pending, on: &mut dyn FnMut(Incoming)) {
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        return;
    };
    let method = v.get("method").and_then(Value::as_str).map(str::to_string);
    let params = v.get("params").cloned().unwrap_or(Value::Null);
    match (v.get("id").filter(|i| !i.is_null()), method) {
        (Some(id), Some(method)) => on(Incoming::Request {
            id: id.clone(),
            method,
            params,
        }),
        (None, Some(method)) => on(Incoming::Notification { method, params }),
        (Some(id), None) => {
            let waiter = pending
                .lock()
                .ok()
                .and_then(|mut p| p.remove(&id.to_string()));
            if let Some(w) = waiter {
                let result = match v.get("error") {
                    Some(e) => Err(RpcError {
                        code: e.get("code").and_then(Value::as_i64).unwrap_or(0),
                        message: e
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("Antigravity refused the request.")
                            .to_string(),
                    }),
                    None => Ok(v.get("result").cloned().unwrap_or(Value::Null)),
                };
                let _ = w.send(result);
            }
        }
        (None, None) => {}
    }
}

// ---------- Session updates → driver events ----------

fn s<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str).filter(|x| !x.is_empty())
}

fn first_path(tc: &Value) -> Option<String> {
    tc.get("locations")
        .and_then(Value::as_array)
        .and_then(|l| l.first())
        .and_then(|l| s(l, "path"))
        .map(str::to_string)
}

fn command_of(raw: &Value) -> Option<String> {
    match raw.get("command")? {
        Value::String(c) => Some(c.clone()),
        Value::Array(parts) => Some(
            parts
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" "),
        ),
        _ => None,
    }
}

/// An ACP tool call → the tool names and inputs Billable's cards know
/// (tools.rs). `None` for a "think" step.
pub fn tool_of(tc: &Value) -> Option<(String, Value)> {
    let raw = tc.get("rawInput").cloned().unwrap_or(json!({}));
    let title = s(tc, "title").unwrap_or("").to_string();
    let path = first_path(tc).or_else(|| {
        s(&raw, "path")
            .or_else(|| s(&raw, "file_path"))
            .map(str::to_string)
    });
    let diff = tc
        .get("content")
        .and_then(Value::as_array)
        .and_then(|c| c.iter().find(|b| s(b, "type") == Some("diff")));
    Some(match s(tc, "kind").unwrap_or("other") {
        "think" => return None,
        "execute" => (
            "shell".into(),
            json!({"command": command_of(&raw).unwrap_or(title)}),
        ),
        "edit" | "delete" | "move" => {
            let mut input = json!({"file_path": path.clone().or_else(|| diff.and_then(|d| s(d, "path")).map(str::to_string)).unwrap_or(title)});
            if let Some(d) = diff {
                input["old_string"] = d.get("oldText").cloned().unwrap_or(json!(""));
                input["new_string"] = d.get("newText").cloned().unwrap_or(json!(""));
            }
            ("Edit".into(), input)
        }
        "read" => ("Read".into(), json!({"file_path": path.unwrap_or(title)})),
        "search" => (
            "Grep".into(),
            json!({"pattern": s(&raw, "pattern").or_else(|| s(&raw, "query")).map(str::to_string).unwrap_or(title), "path": path}),
        ),
        "fetch" => match s(&raw, "url") {
            Some(url) => ("WebFetch".into(), json!({"url": url})),
            None => (
                "WebSearch".into(),
                json!({"query": s(&raw, "query").map(str::to_string).unwrap_or(title)}),
            ),
        },
        _ => {
            let name = if title.is_empty() {
                "a tool".to_string()
            } else {
                title
            };
            (name, if raw.is_object() { raw } else { json!({}) })
        }
    })
}

/// A tool call's output: its raw output, else its text content.
fn output_of(u: &Value) -> Option<String> {
    if let Some(o) = u.get("rawOutput").and_then(output_text) {
        return Some(o);
    }
    let texts: Vec<String> = u
        .get("content")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(|b| match s(b, "type") {
            Some("content") => b
                .pointer("/content/text")
                .and_then(Value::as_str)
                .map(str::to_string),
            Some("diff") => s(b, "path").map(str::to_string),
            _ => None,
        })
        .collect();
    (!texts.is_empty()).then(|| crate::util::cut(&texts.join("\n"), 4000))
}

/// Turns `session/update`s into driver events. ACP streams message and
/// thought chunks with no "done"; a block ends when a tool call or the
/// turn's end comes.
#[derive(Default)]
pub struct Mapper {
    n: u64,
    text: Option<(String, String)>,
    thought: Option<(String, String)>,
    tools: HashMap<String, Step>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Step {
    Running,
    Finished,
    /// A "think" step: not shown.
    Hidden,
}

impl Mapper {
    fn key(&mut self, kind: &str) -> String {
        self.n += 1;
        format!("{kind}-{}", self.n)
    }

    /// Finish the open text and thought blocks.
    pub fn flush(&mut self) -> Vec<DriverEvent> {
        let mut out = Vec::new();
        if let Some((key, text)) = self.thought.take() {
            out.push(DriverEvent::ReasoningDone { key, text });
        }
        if let Some((key, text)) = self.text.take() {
            out.push(DriverEvent::TextDone { key, text });
        }
        out
    }

    pub fn update(&mut self, update: &Value) -> Vec<DriverEvent> {
        let mut out = Vec::new();
        match s(update, "sessionUpdate").unwrap_or("") {
            "agent_message_chunk" => {
                let Some(text) = update.pointer("/content/text").and_then(Value::as_str) else {
                    return out;
                };
                if let Some((key, t)) = self.thought.take() {
                    out.push(DriverEvent::ReasoningDone { key, text: t });
                }
                if self.text.is_none() {
                    let key = self.key("text");
                    self.text = Some((key, String::new()));
                }
                if let Some((key, t)) = self.text.as_mut() {
                    t.push_str(text);
                    out.push(DriverEvent::TextDelta {
                        key: key.clone(),
                        text: text.to_string(),
                    });
                }
            }
            "agent_thought_chunk" => {
                let Some(text) = update.pointer("/content/text").and_then(Value::as_str) else {
                    return out;
                };
                if let Some((key, t)) = self.text.take() {
                    out.push(DriverEvent::TextDone { key, text: t });
                }
                if self.thought.is_none() {
                    let key = self.key("thought");
                    self.thought = Some((key, String::new()));
                }
                if let Some((key, t)) = self.thought.as_mut() {
                    t.push_str(text);
                    out.push(DriverEvent::ReasoningDelta {
                        key: key.clone(),
                        text: text.to_string(),
                    });
                }
            }
            "tool_call" | "tool_call_update" => {
                let Some(id) = s(update, "toolCallId").map(str::to_string) else {
                    return out;
                };
                if !self.tools.contains_key(&id) {
                    let fresh = s(update, "sessionUpdate") == Some("tool_call")
                        || update.get("kind").is_some()
                        || update.get("title").is_some();
                    if !fresh {
                        return out;
                    }
                    match tool_of(update) {
                        Some((name, input)) => {
                            out.extend(self.flush());
                            out.push(DriverEvent::ToolStarted {
                                key: id.clone(),
                                name,
                                input,
                            });
                            self.tools.insert(id.clone(), Step::Running);
                        }
                        None => {
                            self.tools.insert(id, Step::Hidden);
                            return out;
                        }
                    }
                }
                let status = s(update, "status");
                if self.tools.get(&id) == Some(&Step::Running)
                    && matches!(status, Some("completed" | "failed"))
                {
                    self.tools.insert(id.clone(), Step::Finished);
                    out.push(DriverEvent::ToolFinished {
                        key: id,
                        output: output_of(update),
                        failed: status == Some("failed"),
                        declined: false,
                    });
                }
            }
            _ => {}
        }
        out
    }
}

/// A turn's end from `session/prompt`'s answer.
pub fn turn_done(result: &Value) -> DriverEvent {
    let usage = result.get("usage").map(|u| {
        let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
        Usage {
            input_tokens: n("inputTokens"),
            output_tokens: n("outputTokens"),
            cost_usd: None,
        }
    });
    let (status, error) = match result.get("stopReason").and_then(Value::as_str) {
        Some("cancelled") => (TurnStatus::Stopped, None),
        Some("refusal") => (
            TurnStatus::Failed,
            Some("Antigravity declined to answer that.".to_string()),
        ),
        Some("max_tokens") => (
            TurnStatus::Done,
            Some("Antigravity hit its length limit for one reply.".to_string()),
        ),
        Some("max_turn_requests") => (
            TurnStatus::Done,
            Some("Antigravity stopped after its most steps in one turn.".to_string()),
        ),
        _ => (TurnStatus::Done, None),
    };
    DriverEvent::TurnDone {
        status,
        error,
        usage,
        more: false,
    }
}

// ---------- Permissions ----------

/// A `session/request_permission` → an approval, and the options to answer
/// it with later.
pub fn approval_of(native: &str, p: &Value) -> DriverEvent {
    let tc = p.get("toolCall").cloned().unwrap_or(json!({}));
    let (name, input) = tool_of(&tc).unwrap_or_else(|| ("a tool".into(), json!({})));
    let kinds: Vec<&str> = p
        .get("options")
        .and_then(Value::as_array)
        .map(|o| o.iter().filter_map(|x| s(x, "kind")).collect())
        .unwrap_or_default();
    let mut options = vec![Decision::Allow];
    if kinds.contains(&"allow_always") {
        options.push(Decision::AllowAlways);
    }
    options.push(Decision::Deny);
    DriverEvent::Approval {
        native: native.to_string(),
        tool_key: s(&tc, "toolCallId").map(str::to_string),
        name,
        input,
        options,
    }
}

/// The answer to a permission request with `options`.
pub fn permission_answer(options: &Value, decision: Decision) -> Value {
    let list = options.as_array().cloned().unwrap_or_default();
    let find = |kinds: &[&str]| {
        kinds.iter().find_map(|k| {
            list.iter()
                .find(|o| s(o, "kind") == Some(k))
                .and_then(|o| s(o, "optionId"))
                .map(str::to_string)
        })
    };
    let picked = match decision {
        Decision::Allow => find(&["allow_once", "allow_always"]),
        Decision::AllowAlways => find(&["allow_always", "allow_once"]),
        Decision::Deny => find(&["reject_once", "reject_always"]),
    };
    match picked {
        Some(id) => json!({"outcome": {"outcome": "selected", "optionId": id}}),
        None => json!({"outcome": {"outcome": "cancelled"}}),
    }
}

// ---------- The process ----------

pub type Sink = Arc<dyn Fn(DriverEvent) + Send + Sync>;

#[derive(Clone, Debug, PartialEq)]
pub struct Launch {
    pub model: String,
    pub effort: Option<String>,
    /// The chat's ACP session from before, to load.
    pub resume: Option<String>,
    /// FeedHQ's relay (an HTTP MCP server on this Mac).
    pub mcp_url: Option<String>,
    pub notes: String,
    pub read_only: bool,
}

/// The `mcpServers` for a session: FeedHQ's relay, when the agent takes
/// HTTP servers.
pub fn mcp_servers(l: &Launch, http: bool) -> Value {
    match (&l.mcp_url, http) {
        (Some(url), true) => json!([{"type": "http", "name": "feedhq", "url": url, "headers": []}]),
        _ => json!([]),
    }
}

/// The first message of a new session carries the chat's notes.
pub fn intro(notes: &str) -> String {
    let note = crate::claude::SYSTEM_NOTE;
    if notes.is_empty() {
        note.to_string()
    } else {
        format!("{note}\n\n{notes}")
    }
}

fn mime_of(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .as_deref()
    {
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        _ => "image/png",
    }
}

/// `session/prompt`'s content blocks.
pub fn prompt_blocks(
    text: &str,
    intro: Option<&str>,
    images: &[std::path::PathBuf],
    take_images: bool,
) -> Value {
    let text = match intro {
        Some(i) => format!("<context>\n{i}\n</context>\n\n{text}"),
        None => text.to_string(),
    };
    let mut blocks = vec![json!({"type": "text", "text": text})];
    if take_images {
        for p in images {
            if let Ok(bytes) = std::fs::read(p) {
                blocks.push(json!({"type": "image", "mimeType": mime_of(p), "data": base64::engine::general_purpose::STANDARD.encode(bytes)}));
            }
        }
    } else if !images.is_empty() {
        let paths: Vec<String> = images
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();
        blocks[0]["text"] = json!(format!(
            "{}\n\nAttached images (files on this Mac): {}",
            blocks[0]["text"].as_str().unwrap_or(""),
            paths.join(", ")
        ));
    }
    Value::Array(blocks)
}

#[derive(Default)]
struct Ready {
    done: bool,
    session: Option<String>,
    /// What session/new or session/load answered.
    info: Value,
    error: Option<String>,
    images: bool,
    /// Notes still to go ahead of the first message (a new session).
    intro: Option<String>,
}

struct Shared {
    ready: Mutex<Ready>,
    signal: Condvar,
    /// While a session loads, its history replays as updates: not shown.
    loading: AtomicBool,
    /// Open permission requests: native → (request id, options).
    asks: Mutex<HashMap<String, (Value, Value)>>,
    mapper: Mutex<Mapper>,
}

pub struct Session {
    child: Child,
    peer: Arc<Peer>,
    shared: Arc<Shared>,
    sink: Sink,
    pub launch: Launch,
}

fn agent_caps(init: &Value) -> (bool, bool, bool) {
    let caps = init.get("agentCapabilities").cloned().unwrap_or(json!({}));
    let b = |p: &str| caps.pointer(p).and_then(Value::as_bool).unwrap_or(false);
    (
        b("/loadSession"),
        b("/promptCapabilities/image"),
        b("/mcpCapabilities/http"),
    )
}

fn set_up(peer: &Peer, shared: &Shared, cwd: &Path, l: &Launch, sink: &Sink) -> Result<(), String> {
    let init = peer
        .request(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false},
                "clientInfo": {"name": "billable", "title": "Billable", "version": env!("CARGO_PKG_VERSION")},
            }),
            SETUP_TIMEOUT,
        )
        .map_err(|e| e.text())?;
    let (load, images, http) = agent_caps(&init);
    let servers = mcp_servers(l, http);
    let cwd = cwd.to_string_lossy().to_string();
    let mut loaded = None;
    if let (Some(id), true) = (&l.resume, load) {
        shared.loading.store(true, Ordering::SeqCst);
        let got = peer.request(
            "session/load",
            json!({"sessionId": id, "cwd": cwd, "mcpServers": servers}),
            SETUP_TIMEOUT,
        );
        shared.loading.store(false, Ordering::SeqCst);
        if let Ok(mut m) = shared.mapper.lock() {
            *m = Mapper::default();
        }
        match got {
            Ok(info) => loaded = Some((id.clone(), info)),
            Err(e) if e.code == -32000 => return Err(e.text()),
            // Gone or not loadable: a new session (the handoff isn't repeated).
            Err(_) => {}
        }
    }
    let fresh = loaded.is_none();
    let (id, info) = match loaded {
        Some(x) => x,
        None => {
            let info = peer
                .request(
                    "session/new",
                    json!({"cwd": cwd, "mcpServers": servers}),
                    SETUP_TIMEOUT,
                )
                .map_err(|e| e.text())?;
            let id = info
                .get("sessionId")
                .and_then(Value::as_str)
                .ok_or("Antigravity didn't start a session.")?
                .to_string();
            (id, info)
        }
    };
    sink(DriverEvent::Session(id.clone()));
    if let Some((models, default)) = models_of(&info) {
        sink(DriverEvent::Models(models, default));
    }
    for (method, params) in picks(&id, &info, &l.model, l.effort.as_deref()) {
        let _ = peer.request(method, params, REQUEST_TIMEOUT);
    }
    if l.read_only {
        if let Some((method, params)) = read_only_mode(&id, &info) {
            let _ = peer.request(method, params, REQUEST_TIMEOUT);
        }
    }
    let mut r = shared.ready.lock().map_err(|_| "poisoned")?;
    r.session = Some(id);
    r.info = info;
    r.images = images;
    r.intro = fresh.then(|| intro(&l.notes));
    Ok(())
}

impl Session {
    pub fn start(bin: &Path, cwd: &Path, launch: Launch, sink: Sink) -> anyhow::Result<Session> {
        let mut child = agent_command(bin, cwd)
            .arg("acp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow::anyhow!("no stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("no stdout"))?;
        let stderr = tail_stderr(
            child
                .stderr
                .take()
                .ok_or_else(|| anyhow::anyhow!("no stderr"))?,
        );
        let pending: Pending = Arc::default();
        let peer = Arc::new(Peer {
            stdin: Mutex::new(stdin),
            pending: pending.clone(),
            next: AtomicU64::new(1),
        });
        let shared = Arc::new(Shared {
            ready: Mutex::default(),
            signal: Condvar::new(),
            loading: AtomicBool::new(false),
            asks: Mutex::default(),
            mapper: Mutex::default(),
        });
        let (line_shared, line_peer, line_sink) = (shared.clone(), peer.clone(), sink.clone());
        let (end_pending, end_shared, end_sink) = (pending.clone(), shared.clone(), sink.clone());
        let asked = AtomicU64::new(0);
        read_lines(
            stdout,
            move |line| {
                route(&line, &pending, &mut |inc| match inc {
                    Incoming::Notification { method, params } if method == "session/update" => {
                        if line_shared.loading.load(Ordering::SeqCst) {
                            return;
                        }
                        let Some(update) = params.get("update") else {
                            return;
                        };
                        let events = line_shared
                            .mapper
                            .lock()
                            .map(|mut m| m.update(update))
                            .unwrap_or_default();
                        for e in events {
                            line_sink(e);
                        }
                    }
                    Incoming::Notification { .. } => {}
                    Incoming::Request { id, method, params }
                        if method == "session/request_permission" =>
                    {
                        let native = format!("p{}", asked.fetch_add(1, Ordering::SeqCst) + 1);
                        if let Ok(mut a) = line_shared.asks.lock() {
                            a.insert(
                                native.clone(),
                                (id, params.get("options").cloned().unwrap_or(json!([]))),
                            );
                        }
                        // The tool's card first, then the question on it.
                        let flushed = line_shared.mapper.lock().map(|mut m| {
                            let mut out = m.flush();
                            if let Some(tc) = params.get("toolCall") {
                                let mut tc = tc.clone();
                                tc["sessionUpdate"] = json!("tool_call");
                                out.extend(m.update(&tc));
                            }
                            out
                        });
                        for e in flushed.unwrap_or_default() {
                            line_sink(e);
                        }
                        line_sink(approval_of(&native, &params));
                    }
                    Incoming::Request { id, .. } => {
                        let _ =
                            line_peer.respond_error(&id, "Billable doesn't handle this request.");
                    }
                });
            },
            move || {
                if let Ok(mut p) = end_pending.lock() {
                    for (_, w) in p.drain() {
                        let _ = w.send(Err(RpcError {
                            code: 0,
                            message: "Antigravity stopped.".into(),
                        }));
                    }
                }
                if let Ok(mut r) = end_shared.ready.lock() {
                    r.done = true;
                    r.error.get_or_insert_with(|| "Antigravity stopped.".into());
                }
                end_shared.signal.notify_all();
                std::thread::sleep(Duration::from_millis(100));
                let tail = stderr.lock().map(|t| t.clone()).unwrap_or_default();
                end_sink(DriverEvent::Exited {
                    error: last_error_line(&tail),
                });
            },
        );
        let session = Session {
            child,
            peer: peer.clone(),
            shared: shared.clone(),
            sink: sink.clone(),
            launch: launch.clone(),
        };
        let cwd = cwd.to_path_buf();
        std::thread::spawn(move || {
            let result = set_up(&peer, &shared, &cwd, &launch, &sink);
            if let Ok(mut r) = shared.ready.lock() {
                r.done = true;
                if let Err(e) = result {
                    r.error = Some(e);
                }
            }
            shared.signal.notify_all();
        });
        Ok(session)
    }

    /// Start a turn. Its events, then its TurnDone, come through the sink.
    pub fn send(&mut self, text: &str, images: &[std::path::PathBuf]) -> anyhow::Result<()> {
        let (peer, shared, sink, text, images) = (
            self.peer.clone(),
            self.shared.clone(),
            self.sink.clone(),
            text.to_string(),
            images.to_vec(),
        );
        std::thread::spawn(move || {
            let ready = {
                let Ok(guard) = shared.ready.lock() else {
                    return;
                };
                let Ok((mut r, _)) =
                    shared
                        .signal
                        .wait_timeout_while(guard, SETUP_TIMEOUT * 2, |r| !r.done)
                else {
                    return;
                };
                match (&r.error, r.session.clone()) {
                    (None, Some(id)) => Ok((id, r.intro.take(), r.images)),
                    (e, _) => Err(e
                        .clone()
                        .unwrap_or_else(|| "Antigravity didn't start.".into())),
                }
            };
            let (id, intro, take_images) = match ready {
                Ok(x) => x,
                Err(e) => {
                    return sink(DriverEvent::TurnDone {
                        status: TurnStatus::Failed,
                        error: Some(e),
                        usage: None,
                        more: false,
                    })
                }
            };
            let got = peer.request("session/prompt", json!({"sessionId": id, "prompt": prompt_blocks(&text, intro.as_deref(), &images, take_images)}), TURN_TIMEOUT);
            for e in shared
                .mapper
                .lock()
                .map(|mut m| m.flush())
                .unwrap_or_default()
            {
                sink(e);
            }
            sink(match got {
                Ok(result) => turn_done(&result),
                Err(e) => DriverEvent::TurnDone {
                    status: TurnStatus::Failed,
                    error: Some(e.text()),
                    usage: None,
                    more: false,
                },
            });
        });
        Ok(())
    }

    pub fn interrupt(&mut self) -> anyhow::Result<()> {
        // Questions still open are answered "cancelled", as ACP asks.
        let open: Vec<(Value, Value)> = self
            .shared
            .asks
            .lock()
            .map(|mut a| a.drain().map(|(_, v)| v).collect())
            .unwrap_or_default();
        for (id, _) in open {
            let _ = self
                .peer
                .respond(&id, json!({"outcome": {"outcome": "cancelled"}}));
        }
        let session = self
            .shared
            .ready
            .lock()
            .ok()
            .and_then(|r| r.session.clone());
        if let Some(id) = session {
            self.peer
                .notify("session/cancel", json!({"sessionId": id}))?;
        }
        Ok(())
    }

    pub fn answer(&mut self, native: &str, decision: Decision) -> anyhow::Result<()> {
        let open = self
            .shared
            .asks
            .lock()
            .ok()
            .and_then(|mut a| a.remove(native));
        if let Some((id, options)) = open {
            self.peer
                .respond(&id, permission_answer(&options, decision))?;
        }
        Ok(())
    }

    pub fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    pub fn stop(&mut self) {
        kill(&mut self.child);
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new_session() -> Value {
        json!({
            "sessionId": "s1",
            "modes": {"currentModeId": "default", "availableModes": [{"id": "default", "name": "Default"}, {"id": "plan", "name": "Plan"}]},
            "configOptions": [
                {"id": "model", "name": "Model", "category": "model", "type": "select", "currentValue": "gemini-4-neon",
                 "options": [{"value": "gemini-4-neon", "name": "Gemini Neon"}, {"group": "anthropic", "name": "Anthropic", "options": [{"value": "claude-opus-5-5", "name": "Claude Opus 5.5 (Thinking)"}]}]},
                {"id": "thought_level", "name": "Thinking", "category": "thought_level", "type": "select", "currentValue": "medium",
                 "options": [{"value": "low", "name": "Low"}, {"value": "medium", "name": "Medium"}, {"value": "high", "name": "High"}]}
            ]
        })
    }

    #[test]
    fn models_and_picks() {
        let info = new_session();
        let (models, default) = models_of(&info).unwrap();
        assert_eq!(
            models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["gemini-4-neon", "claude-opus-5-5"]
        );
        assert_eq!(models[1].name, "Claude Opus 5.5 (Thinking)");
        assert_eq!(models[0].efforts, vec!["low", "medium", "high"]);
        assert_eq!(models[0].default_effort.as_deref(), Some("medium"));
        assert_eq!(default, "gemini-4-neon");
        assert_eq!(
            picks("s1", &info, "claude-opus-5-5", Some("high")),
            vec![
                (
                    "session/set_config_option",
                    json!({"sessionId": "s1", "configId": "model", "value": "claude-opus-5-5"})
                ),
                (
                    "session/set_config_option",
                    json!({"sessionId": "s1", "configId": "thought_level", "value": "high"})
                ),
            ]
        );
        // Already current, or not offered: left alone.
        assert!(picks("s1", &info, "gemini-4-neon", Some("medium")).is_empty());
        assert!(picks("s1", &info, "made-up", Some("xhigh")).is_empty());
        assert_eq!(
            read_only_mode("s1", &info),
            Some((
                "session/set_mode",
                json!({"sessionId": "s1", "modeId": "plan"})
            ))
        );
        let old = json!({"sessionId": "s1", "models": {"currentModelId": "a", "availableModels": [{"modelId": "a", "name": "A"}, {"modelId": "b", "name": "B"}]}});
        let (models, default) = models_of(&old).unwrap();
        assert_eq!((models.len(), default.as_str()), (2, "a"));
        assert_eq!(
            picks("s1", &old, "b", None),
            vec![(
                "session/set_model",
                json!({"sessionId": "s1", "modelId": "b"})
            )]
        );
        assert!(models_of(&json!({"sessionId": "s1"})).is_none());
    }

    #[test]
    fn maps_updates() {
        let mut m = Mapper::default();
        let ev = m.update(&json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "Plan"}}));
        assert_eq!(
            ev,
            vec![DriverEvent::ReasoningDelta {
                key: "thought-1".into(),
                text: "Plan".into()
            }]
        );
        let ev = m.update(&json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Hi"}}));
        assert_eq!(
            ev,
            vec![
                DriverEvent::ReasoningDone {
                    key: "thought-1".into(),
                    text: "Plan".into()
                },
                DriverEvent::TextDelta {
                    key: "text-2".into(),
                    text: "Hi".into()
                }
            ]
        );
        m.update(&json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": " there"}}));
        let ev = m.update(&json!({"sessionUpdate": "tool_call", "toolCallId": "t1", "title": "ls -la", "kind": "execute", "status": "pending", "rawInput": {"command": "ls -la"}}));
        assert_eq!(
            ev,
            vec![
                DriverEvent::TextDone {
                    key: "text-2".into(),
                    text: "Hi there".into()
                },
                DriverEvent::ToolStarted {
                    key: "t1".into(),
                    name: "shell".into(),
                    input: json!({"command": "ls -la"})
                },
            ]
        );
        let ev = m.update(&json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "completed", "content": [{"type": "content", "content": {"type": "text", "text": "a.txt"}}]}));
        assert_eq!(
            ev,
            vec![DriverEvent::ToolFinished {
                key: "t1".into(),
                output: Some("a.txt".into()),
                failed: false,
                declined: false
            }]
        );
        // Repeated updates don't finish it twice.
        assert!(m.update(&json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "completed"})).is_empty());
        let ev = m.update(&json!({"sessionUpdate": "tool_call", "toolCallId": "t2", "title": "Edit a.rs", "kind": "edit", "status": "in_progress", "locations": [{"path": "/w/a.rs"}],
            "content": [{"type": "diff", "path": "/w/a.rs", "oldText": "a", "newText": "b"}]}));
        assert_eq!(
            ev,
            vec![DriverEvent::ToolStarted {
                key: "t2".into(),
                name: "Edit".into(),
                input: json!({"file_path": "/w/a.rs", "old_string": "a", "new_string": "b"})
            }]
        );
        let ev = m.update(&json!({"sessionUpdate": "tool_call_update", "toolCallId": "t2", "status": "failed", "rawOutput": "denied"}));
        assert_eq!(
            ev,
            vec![DriverEvent::ToolFinished {
                key: "t2".into(),
                output: Some("denied".into()),
                failed: true,
                declined: false
            }]
        );
        assert!(m.update(&json!({"sessionUpdate": "tool_call", "toolCallId": "t3", "title": "Thinking", "kind": "think"})).is_empty());
        assert!(m.update(&json!({"sessionUpdate": "tool_call_update", "toolCallId": "t3", "status": "completed"})).is_empty());
        assert!(m
            .update(&json!({"sessionUpdate": "plan", "entries": []}))
            .is_empty());
        m.update(&json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Done."}}));
        assert_eq!(
            m.flush(),
            vec![DriverEvent::TextDone {
                key: "text-3".into(),
                text: "Done.".into()
            }]
        );
        assert!(m.flush().is_empty());
    }

    #[test]
    fn turn_ends_and_permissions() {
        assert_eq!(
            turn_done(&json!({"stopReason": "end_turn"})),
            DriverEvent::TurnDone {
                status: TurnStatus::Done,
                error: None,
                usage: None,
                more: false
            }
        );
        assert!(matches!(
            turn_done(&json!({"stopReason": "cancelled"})),
            DriverEvent::TurnDone {
                status: TurnStatus::Stopped,
                ..
            }
        ));
        assert!(matches!(
            turn_done(&json!({"stopReason": "refusal"})),
            DriverEvent::TurnDone {
                status: TurnStatus::Failed,
                error: Some(_),
                ..
            }
        ));
        assert!(matches!(
            turn_done(
                &json!({"stopReason": "end_turn", "usage": {"inputTokens": 10, "outputTokens": 4}})
            ),
            DriverEvent::TurnDone {
                usage: Some(Usage {
                    input_tokens: 10,
                    output_tokens: 4,
                    ..
                }),
                ..
            }
        ));
        let p = json!({"sessionId": "s1", "toolCall": {"toolCallId": "t1", "title": "rm x", "kind": "execute", "rawInput": {"command": ["rm", "x"]}},
            "options": [{"optionId": "a1", "name": "Allow", "kind": "allow_once"}, {"optionId": "a2", "name": "Always", "kind": "allow_always"}, {"optionId": "r1", "name": "Reject", "kind": "reject_once"}]});
        let DriverEvent::Approval {
            native,
            tool_key,
            name,
            input,
            options,
        } = approval_of("p1", &p)
        else {
            panic!()
        };
        assert_eq!(
            (native.as_str(), tool_key.as_deref(), name.as_str()),
            ("p1", Some("t1"), "shell")
        );
        assert_eq!(input, json!({"command": "rm x"}));
        assert_eq!(
            options,
            vec![Decision::Allow, Decision::AllowAlways, Decision::Deny]
        );
        let o = &p["options"];
        assert_eq!(
            permission_answer(o, Decision::Allow),
            json!({"outcome": {"outcome": "selected", "optionId": "a1"}})
        );
        assert_eq!(
            permission_answer(o, Decision::AllowAlways),
            json!({"outcome": {"outcome": "selected", "optionId": "a2"}})
        );
        assert_eq!(
            permission_answer(o, Decision::Deny),
            json!({"outcome": {"outcome": "selected", "optionId": "r1"}})
        );
        assert_eq!(
            permission_answer(
                &json!([{"optionId": "a1", "kind": "allow_once"}]),
                Decision::Deny
            ),
            json!({"outcome": {"outcome": "cancelled"}})
        );
        let short = json!({"toolCall": {"toolCallId": "t9"}, "options": [{"optionId": "a", "kind": "allow_once"}]});
        let DriverEvent::Approval { options, .. } = approval_of("p2", &short) else {
            panic!()
        };
        assert_eq!(options, vec![Decision::Allow, Decision::Deny]);
    }

    #[test]
    fn launch_parts() {
        let l = Launch {
            model: "m".into(),
            effort: None,
            resume: None,
            mcp_url: Some("http://127.0.0.1:5/mcp/s".into()),
            notes: String::new(),
            read_only: false,
        };
        assert_eq!(
            mcp_servers(&l, true),
            json!([{"type": "http", "name": "feedhq", "url": "http://127.0.0.1:5/mcp/s", "headers": []}])
        );
        assert_eq!(mcp_servers(&l, false), json!([]));
        assert!(intro("").starts_with("You are running inside FeedHQ"));
        assert!(intro("Project memory: blue").ends_with("Project memory: blue"));
        let b = prompt_blocks("hi", Some("note"), &[], true);
        assert_eq!(
            b,
            json!([{"type": "text", "text": "<context>\nnote\n</context>\n\nhi"}])
        );
        let b = prompt_blocks(
            "hi",
            None,
            &[std::path::PathBuf::from("/a/shot.png")],
            false,
        );
        assert!(b[0]["text"].as_str().unwrap().contains("/a/shot.png"));
        assert_eq!(parse_version("agy 1.4.2\n").as_deref(), Some("1.4.2"));
        assert_eq!(
            parse_version("Antigravity CLI v2.0.1").as_deref(),
            Some("2.0.1")
        );
        assert_eq!(
            RpcError {
                code: -32000,
                message: "Authentication required".into()
            }
            .text(),
            SIGNED_OUT
        );
        assert_eq!(
            RpcError {
                code: -32603,
                message: "boom".into()
            }
            .text(),
            "boom"
        );
    }

    #[test]
    fn routes_lines() {
        let pending: Pending = Arc::default();
        let (tx, rx) = mpsc::channel();
        pending.lock().unwrap().insert(json!(3).to_string(), tx);
        let mut got = Vec::new();
        route(
            r#"{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}"#,
            &pending,
            &mut |i| got.push(i),
        );
        assert_eq!(rx.recv().unwrap(), Ok(json!({"stopReason":"end_turn"})));
        route(
            r#"{"jsonrpc":"2.0","id":0,"method":"session/request_permission","params":{"sessionId":"s"}}"#,
            &pending,
            &mut |i| got.push(i),
        );
        route(
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s"}}"#,
            &pending,
            &mut |i| got.push(i),
        );
        assert!(
            matches!(&got[0], Incoming::Request { method, id, .. } if method == "session/request_permission" && *id == json!(0))
        );
        assert!(
            matches!(&got[1], Incoming::Notification { method, .. } if method == "session/update")
        );
        let (tx, rx) = mpsc::channel();
        pending.lock().unwrap().insert(json!(4).to_string(), tx);
        route(
            r#"{"jsonrpc":"2.0","id":4,"error":{"code":-32000,"message":"Authentication required"}}"#,
            &pending,
            &mut |i| got.push(i),
        );
        assert_eq!(
            rx.recv().unwrap(),
            Err(RpcError {
                code: -32000,
                message: "Authentication required".into()
            })
        );
    }
}
