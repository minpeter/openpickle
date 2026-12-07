//! Generic ACP v1 (Agent Client Protocol) JSON-RPC 2.0 NDJSON stdio server.
//!
//! Aligned with T3 Code's `effect-acp` client (v1 negotiation), Zed, Codeg, and OpenCode.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Mutex, mpsc, oneshot, watch};

pub const ACP_PROTOCOL_VERSION: u32 = 1;

pub mod error_codes {
    pub const PARSE_ERROR: i32 = -32700;
    pub const INVALID_REQUEST: i32 = -32600;
    pub const METHOD_NOT_FOUND: i32 = -32601;
    pub const INVALID_PARAMS: i32 = -32602;
    pub const INTERNAL_ERROR: i32 = -32603;
    pub const AUTH_REQUIRED: i32 = -32000;
    pub const RESOURCE_NOT_FOUND: i32 = -32002;
}

#[derive(Clone, Debug)]
pub struct AcpError {
    pub code: i32,
    pub message: String,
    pub data: Option<Value>,
}

impl AcpError {
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn auth_required(message: impl Into<String>) -> Self {
        Self::new(error_codes::AUTH_REQUIRED, message)
    }

    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(error_codes::INVALID_PARAMS, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(error_codes::INTERNAL_ERROR, message)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImplementationInfo {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub version: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AvailableCommandInput {
    pub hint: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AvailableCommand {
    pub name: String,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<AvailableCommandInput>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionConfigSelectOption {
    pub value: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionConfigOption {
    pub id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(rename = "type")]
    pub option_type: String,
    pub current_value: String,
    pub options: Vec<SessionConfigSelectOption>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInfo {
    pub session_id: String,
    pub cwd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}

#[derive(Clone, Debug)]
pub struct SessionSetup {
    pub session_id: String,
    pub config_options: Vec<SessionConfigOption>,
    pub available_commands: Vec<AvailableCommand>,
}

#[derive(Clone, Debug)]
pub struct PromptImage {
    pub data: String,
    pub mime_type: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanEntry {
    pub content: String,
    pub priority: String,
    pub status: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionOption {
    pub option_id: String,
    pub name: String,
    pub kind: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PermissionOutcome {
    Selected { option_id: String },
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopReason {
    EndTurn,
    Cancelled,
}

impl StopReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::EndTurn => "end_turn",
            Self::Cancelled => "cancelled",
        }
    }
}

/// Extracted plain text and inline image blocks from ACP `prompt: ContentBlock[]`.
pub fn extract_prompt_blocks(blocks: &[Value]) -> (String, Vec<PromptImage>) {
    let mut parts = Vec::new();
    let mut images = Vec::new();
    for block in blocks {
        let Some(obj) = block.as_object() else {
            continue;
        };
        let kind = obj.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "text" => {
                if let Some(text) = obj.get("text").and_then(Value::as_str) {
                    parts.push(text.to_owned());
                }
            }
            "resource" => {
                if let Some(res) = obj.get("resource").and_then(Value::as_object)
                    && let Some(text) = res.get("text").and_then(Value::as_str)
                {
                    let uri = res.get("uri").and_then(Value::as_str).unwrap_or("resource");
                    parts.push(format!("[{uri}]\n{text}"));
                }
            }
            "resource_link" => {
                if let Some(uri) = obj.get("uri").and_then(Value::as_str) {
                    let label = obj
                        .get("title")
                        .and_then(Value::as_str)
                        .or_else(|| obj.get("name").and_then(Value::as_str))
                        .unwrap_or(uri);
                    parts.push(format!("[{label}]({uri})"));
                }
            }
            "image" => {
                if let (Some(data), Some(mime_type)) = (
                    obj.get("data").and_then(Value::as_str),
                    obj.get("mimeType").and_then(Value::as_str),
                ) {
                    images.push(PromptImage {
                        data: data.to_owned(),
                        mime_type: mime_type.to_owned(),
                    });
                }
            }
            _ => {}
        }
    }
    (parts.join("\n").trim().to_owned(), images)
}

type PendingClientCalls = Arc<Mutex<HashMap<String, oneshot::Sender<Result<Value, String>>>>>;

#[derive(Clone)]
pub struct SessionHandle {
    session_id: String,
    outbound: mpsc::UnboundedSender<Value>,
    pending_client_calls: PendingClientCalls,
    next_call_id: Arc<AtomicU64>,
}

impl SessionHandle {
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn emit_update(&self, update: Value) {
        let _ = self.outbound.send(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": self.session_id,
                "update": update,
            }
        }));
    }

    pub fn send_text(&self, text: &str, message_id: Option<&str>) {
        if text.is_empty() {
            return;
        }
        let mut update = json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": text },
        });
        if let Some(id) = message_id {
            update["messageId"] = json!(id);
        }
        self.emit_update(update);
    }

    pub fn send_image(&self, data_base64: &str, mime_type: &str, message_id: Option<&str>) {
        if data_base64.is_empty() || mime_type.is_empty() {
            return;
        }
        let mut update = json!({
            "sessionUpdate": "agent_message_chunk",
            "content": {
                "type": "image",
                "data": data_base64,
                "mimeType": mime_type,
            },
        });
        if let Some(id) = message_id {
            update["messageId"] = json!(id);
        }
        self.emit_update(update);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn send_resource_link(
        &self,
        uri: &str,
        name: &str,
        title: Option<&str>,
        description: Option<&str>,
        mime_type: Option<&str>,
        size: Option<i64>,
        message_id: Option<&str>,
    ) {
        if uri.is_empty() || name.is_empty() {
            return;
        }
        let mut content = json!({
            "type": "resource_link",
            "uri": uri,
            "name": name,
        });
        if let Some(t) = title.filter(|s| !s.is_empty()) {
            content["title"] = json!(t);
        }
        if let Some(d) = description.filter(|s| !s.is_empty()) {
            content["description"] = json!(d);
        }
        if let Some(m) = mime_type.filter(|s| !s.is_empty()) {
            content["mimeType"] = json!(m);
        }
        if let Some(sz) = size.filter(|&n| n >= 0) {
            content["size"] = json!(sz);
        }
        let mut update = json!({
            "sessionUpdate": "agent_message_chunk",
            "content": content,
        });
        if let Some(id) = message_id {
            update["messageId"] = json!(id);
        }
        self.emit_update(update);
    }

    pub fn send_plan(&self, entries: &[PlanEntry]) {
        if entries.is_empty() {
            return;
        }
        self.emit_update(json!({
            "sessionUpdate": "plan",
            "entries": entries,
        }));
    }

    pub fn send_session_info(&self, title: Option<&str>, updated_at: Option<&str>) {
        let mut update = json!({
            "sessionUpdate": "session_info_update",
        });
        if let Some(t) = title.filter(|s| !s.is_empty()) {
            update["title"] = json!(t);
        }
        if let Some(ts) = updated_at.filter(|s| !s.is_empty()) {
            update["updatedAt"] = json!(ts);
        }
        self.emit_update(update);
    }

    pub fn send_usage(&self, used: i64, size: i64) {
        if size <= 0 {
            return;
        }
        self.emit_update(json!({
            "sessionUpdate": "usage_update",
            "used": used.max(0),
            "size": size,
        }));
    }

    pub fn send_user_text(&self, text: &str, message_id: Option<&str>) {
        if text.is_empty() {
            return;
        }
        let mut update = json!({
            "sessionUpdate": "user_message_chunk",
            "content": { "type": "text", "text": text },
        });
        if let Some(id) = message_id {
            update["messageId"] = json!(id);
        }
        self.emit_update(update);
    }

    pub fn send_thought(&self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.emit_update(json!({
            "sessionUpdate": "agent_thought_chunk",
            "content": { "type": "text", "text": text },
        }));
    }

    pub fn send_tool_call(
        &self,
        tool_call_id: &str,
        title: &str,
        status: &str,
        raw_input: Option<Value>,
    ) {
        self.send_tool_call_with_kind(tool_call_id, title, "other", status, raw_input);
    }

    pub fn send_tool_call_with_kind(
        &self,
        tool_call_id: &str,
        title: &str,
        kind: &str,
        status: &str,
        raw_input: Option<Value>,
    ) {
        let mut update = json!({
            "sessionUpdate": "tool_call",
            "toolCallId": tool_call_id,
            "title": title,
            "kind": kind,
            "status": status,
        });
        if let Some(input) = raw_input {
            update["rawInput"] = input;
        }
        self.emit_update(update);
    }

    pub fn update_tool_call(&self, tool_call_id: &str, status: &str, text_output: Option<&str>) {
        self.update_tool_call_rich(tool_call_id, status, None, text_output, None);
    }

    pub fn update_tool_call_rich(
        &self,
        tool_call_id: &str,
        status: &str,
        title: Option<&str>,
        text_output: Option<&str>,
        raw_output: Option<Value>,
    ) {
        let mut update = json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": tool_call_id,
            "status": status,
        });
        if let Some(t) = title.filter(|s| !s.is_empty()) {
            update["title"] = json!(t);
        }
        if let Some(text) = text_output.filter(|s| !s.is_empty()) {
            update["content"] = json!([{
                "type": "content",
                "content": { "type": "text", "text": text },
            }]);
        }
        if let Some(out) = raw_output {
            update["rawOutput"] = out;
        }
        self.emit_update(update);
    }

    pub async fn request_permission(
        &self,
        tool_call_id: &str,
        title: &str,
        raw_input: Option<Value>,
        options: Vec<PermissionOption>,
    ) -> PermissionOutcome {
        let seq = self.next_call_id.fetch_add(1, Ordering::Relaxed);
        let id = format!("srv_{seq}_{}", &uuid::Uuid::new_v4().to_string()[..8]);
        let (tx, rx) = oneshot::channel();
        self.pending_client_calls
            .lock()
            .await
            .insert(id.clone(), tx);

        let mut tool_call = json!({
            "toolCallId": tool_call_id,
            "title": title,
            "kind": "other",
            "status": "pending",
        });
        if let Some(input) = raw_input {
            tool_call["rawInput"] = input;
        }

        let _ = self.outbound.send(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/request_permission",
            "params": {
                "sessionId": self.session_id,
                "toolCall": tool_call,
                "options": options,
            }
        }));

        match rx.await {
            Ok(Ok(val)) => {
                let outcome = val.get("outcome").and_then(Value::as_object);
                if let Some(obj) = outcome
                    && obj.get("outcome").and_then(Value::as_str) == Some("selected")
                    && let Some(option_id) = obj.get("optionId").and_then(Value::as_str)
                {
                    return PermissionOutcome::Selected {
                        option_id: option_id.to_owned(),
                    };
                }
                PermissionOutcome::Cancelled
            }
            _ => PermissionOutcome::Cancelled,
        }
    }
}

pub struct PromptContext {
    pub handle: SessionHandle,
    pub cwd: String,
    pub text: String,
    pub images: Vec<PromptImage>,
    pub cancel: watch::Receiver<bool>,
}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub trait AcpAgent: Send + Sync + 'static {
    fn info(&self) -> ImplementationInfo;
    fn capabilities(&self) -> Value;
    fn auth_methods(&self) -> Vec<Value>;

    fn is_authenticated(&self) -> BoxFuture<'_, bool>;
    fn logout(&self) -> BoxFuture<'_, Result<(), AcpError>>;
    fn create_session(&self, cwd: String) -> BoxFuture<'_, Result<SessionSetup, AcpError>>;
    fn list_sessions(&self, cwd: String) -> BoxFuture<'_, Result<Vec<SessionInfo>, AcpError>>;
    fn load_session(
        &self,
        session_id: String,
        cwd: String,
        handle: SessionHandle,
    ) -> BoxFuture<'_, Result<SessionSetup, AcpError>>;
    fn set_config_option(
        &self,
        session_id: String,
        config_id: String,
        value: String,
    ) -> BoxFuture<'_, Result<Vec<SessionConfigOption>, AcpError>>;
    fn prompt(&self, ctx: PromptContext) -> BoxFuture<'_, Result<StopReason, AcpError>>;
}

/// Runs the NDJSON JSON-RPC 2.0 ACP v1 server loop over `reader` and `writer`.
pub async fn serve_io<A, R, W>(agent: Arc<A>, reader: R, mut writer: W) -> std::io::Result<()>
where
    A: AcpAgent,
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Value>();
    let writer_task = tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            if let Ok(mut line) = serde_json::to_string(&msg) {
                line.push('\n');
                if writer.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
                let _ = writer.flush().await;
            }
        }
    });

    let pending_client_calls: PendingClientCalls = Arc::new(Mutex::new(HashMap::new()));
    let active_turns: Arc<Mutex<HashMap<String, watch::Sender<bool>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let session_cwds: Arc<Mutex<HashMap<String, String>>> = Arc::new(Mutex::new(HashMap::new()));
    let next_call_id = Arc::new(AtomicU64::new(1));
    let mut in_flight_tasks = Vec::new();

    let mut lines = reader.lines();
    while let Some(line) = lines.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parsed: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(_) => {
                send_error(
                    &out_tx,
                    Value::Null,
                    AcpError::new(error_codes::PARSE_ERROR, "Parse error"),
                );
                continue;
            }
        };
        let Some(obj) = parsed.as_object() else {
            send_error(
                &out_tx,
                Value::Null,
                AcpError::new(error_codes::INVALID_REQUEST, "Invalid Request"),
            );
            continue;
        };

        // Response from the client to one of our server->client requests (e.g. request_permission).
        if !obj.contains_key("method")
            && let Some(id_val) = obj.get("id")
        {
            let key = match id_val {
                Value::String(s) => Some(s.clone()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            };
            if let Some(key) = key
                && let Some(tx) = pending_client_calls.lock().await.remove(&key)
            {
                if let Some(err) = obj.get("error") {
                    let msg = err
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("Client request failed")
                        .to_owned();
                    let _ = tx.send(Err(msg));
                } else {
                    let _ = tx.send(Ok(obj.get("result").cloned().unwrap_or(Value::Null)));
                }
            }
            continue;
        }

        let id = obj.get("id").cloned();
        let Some(method) = obj.get("method").and_then(Value::as_str).map(str::to_owned) else {
            if let Some(id) = id {
                send_error(
                    &out_tx,
                    id,
                    AcpError::new(error_codes::INVALID_REQUEST, "Missing method"),
                );
            }
            continue;
        };
        let params = obj
            .get("params")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();

        // Handle cancellation immediately on the read loop without spawning.
        if method == "session/cancel" {
            if let Some(sid) = params.get("sessionId").and_then(Value::as_str)
                && let Some(cancel_tx) = active_turns.lock().await.get(sid)
            {
                let _ = cancel_tx.send(true);
            }
            if let Some(id) = id {
                send_result(&out_tx, id, json!({}));
            }
            continue;
        }

        let agent = agent.clone();
        let out_tx = out_tx.clone();
        let pending_client_calls = pending_client_calls.clone();
        let active_turns = active_turns.clone();
        let session_cwds = session_cwds.clone();
        let next_call_id = next_call_id.clone();

        let task = tokio::spawn(async move {
            let outcome = dispatch(
                agent,
                &method,
                &params,
                &out_tx,
                pending_client_calls,
                active_turns,
                session_cwds,
                next_call_id,
            )
            .await;
            if let Some(id) = id {
                match outcome {
                    Ok((result, post_updates)) => {
                        send_result(&out_tx, id, result);
                        for note in post_updates {
                            let _ = out_tx.send(note);
                        }
                    }
                    Err(err) => send_error(&out_tx, id, err),
                }
            }
        });
        in_flight_tasks.retain(|t: &tokio::task::JoinHandle<()>| !t.is_finished());
        in_flight_tasks.push(task);
    }

    // Cancel any still-running turns when stdin closes and wait for spawned tasks to finish.
    {
        let turns = active_turns.lock().await;
        for tx in turns.values() {
            let _ = tx.send(true);
        }
    }
    {
        let mut calls = pending_client_calls.lock().await;
        for (_, tx) in calls.drain() {
            let _ = tx.send(Err("ACP server closed".into()));
        }
    }
    for task in in_flight_tasks {
        let _ = task.await;
    }
    drop(out_tx);
    let _ = writer_task.await;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn dispatch<A: AcpAgent>(
    agent: Arc<A>,
    method: &str,
    params: &serde_json::Map<String, Value>,
    out_tx: &mpsc::UnboundedSender<Value>,
    pending_client_calls: PendingClientCalls,
    active_turns: Arc<Mutex<HashMap<String, watch::Sender<bool>>>>,
    session_cwds: Arc<Mutex<HashMap<String, String>>>,
    next_call_id: Arc<AtomicU64>,
) -> Result<(Value, Vec<Value>), AcpError> {
    match method {
        "initialize" => Ok((
            json!({
                "protocolVersion": ACP_PROTOCOL_VERSION,
                "agentCapabilities": agent.capabilities(),
                "authMethods": agent.auth_methods(),
                "agentInfo": agent.info(),
            }),
            Vec::new(),
        )),
        "authenticate" | "auth/login" => {
            if agent.is_authenticated().await {
                Ok((json!({}), Vec::new()))
            } else {
                Err(AcpError::auth_required(
                    "Use terminal sign-in (`openpickle-acp login`) or set PICKLE_SESSION_TOKEN.",
                ))
            }
        }
        "logout" | "auth/logout" => {
            agent.logout().await?;
            Ok((json!({}), Vec::new()))
        }
        "session/new" => {
            let cwd = extract_cwd(params);
            let setup = agent.create_session(cwd.clone()).await?;
            session_cwds
                .lock()
                .await
                .insert(setup.session_id.clone(), cwd);
            let mut post_updates = Vec::new();
            if !setup.available_commands.is_empty() {
                post_updates.push(json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": setup.session_id,
                        "update": {
                            "sessionUpdate": "available_commands_update",
                            "availableCommands": setup.available_commands,
                        }
                    }
                }));
            }
            Ok((
                json!({
                    "sessionId": setup.session_id,
                    "configOptions": setup.config_options,
                }),
                post_updates,
            ))
        }
        "session/list" => {
            let cwd = extract_cwd(params);
            let sessions = agent.list_sessions(cwd).await?;
            Ok((json!({ "sessions": sessions }), Vec::new()))
        }
        "session/load" | "session/resume" => {
            let session_id = required_str(params, "sessionId")?;
            let cwd = extract_cwd(params);
            let handle = SessionHandle {
                session_id: session_id.clone(),
                outbound: out_tx.clone(),
                pending_client_calls,
                next_call_id,
            };
            let setup = agent
                .load_session(session_id.clone(), cwd.clone(), handle)
                .await?;
            session_cwds.lock().await.insert(session_id.clone(), cwd);
            let mut post_updates = Vec::new();
            if !setup.available_commands.is_empty() {
                post_updates.push(json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": session_id,
                        "update": {
                            "sessionUpdate": "available_commands_update",
                            "availableCommands": setup.available_commands,
                        }
                    }
                }));
            }
            Ok((
                json!({ "configOptions": setup.config_options }),
                post_updates,
            ))
        }
        "session/close" | "session/delete" => {
            if let Some(sid) = params.get("sessionId").and_then(Value::as_str) {
                if let Some(tx) = active_turns.lock().await.remove(sid) {
                    let _ = tx.send(true);
                }
                session_cwds.lock().await.remove(sid);
            }
            Ok((json!({}), Vec::new()))
        }
        "session/set_config_option" => {
            let session_id = required_str(params, "sessionId")?;
            let config_id = required_str(params, "configId")?;
            let value = params
                .get("value")
                .and_then(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .or_else(|| Some(v.to_string()))
                })
                .unwrap_or_default();
            let updated = agent
                .set_config_option(session_id.clone(), config_id, value)
                .await?;
            let _ = out_tx.send(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": "config_option_update",
                        "configOptions": updated,
                    }
                }
            }));
            Ok((json!({ "configOptions": updated }), Vec::new()))
        }
        "session/set_model" => {
            let session_id = required_str(params, "sessionId")?;
            let model_id = required_str(params, "modelId")?;
            let updated = agent
                .set_config_option(session_id.clone(), "model".into(), model_id)
                .await?;
            let _ = out_tx.send(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": "config_option_update",
                        "configOptions": updated,
                    }
                }
            }));
            Ok((json!({}), Vec::new()))
        }
        "session/prompt" => {
            let session_id = required_str(params, "sessionId")?;
            let (cancel_tx, cancel_rx) = watch::channel(false);
            {
                let mut turns = active_turns.lock().await;
                if turns.contains_key(&session_id) {
                    return Err(AcpError::new(
                        error_codes::INVALID_REQUEST,
                        "Agent is already processing a prompt for this session",
                    ));
                }
                turns.insert(session_id.clone(), cancel_tx);
            }
            let prompt_blocks = params
                .get("prompt")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let (text, images) = extract_prompt_blocks(prompt_blocks);
            let cwd = session_cwds
                .lock()
                .await
                .get(&session_id)
                .cloned()
                .unwrap_or_else(current_dir_string);
            let handle = SessionHandle {
                session_id: session_id.clone(),
                outbound: out_tx.clone(),
                pending_client_calls,
                next_call_id,
            };
            let result = agent
                .prompt(PromptContext {
                    handle,
                    cwd,
                    text,
                    images,
                    cancel: cancel_rx,
                })
                .await;
            active_turns.lock().await.remove(&session_id);
            let stop_reason = result?;
            Ok((json!({ "stopReason": stop_reason.as_str() }), Vec::new()))
        }
        _ => Err(AcpError::new(
            error_codes::METHOD_NOT_FOUND,
            format!("Method not found: {method}"),
        )),
    }
}

fn required_str(params: &serde_json::Map<String, Value>, key: &str) -> Result<String, AcpError> {
    params
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| AcpError::invalid_params(format!("{key} is required")))
}

fn extract_cwd(params: &serde_json::Map<String, Value>) -> String {
    params
        .get("cwd")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(current_dir_string)
}

fn current_dir_string() -> String {
    std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| ".".into())
}

fn send_result(tx: &mpsc::UnboundedSender<Value>, id: Value, result: Value) {
    let _ = tx.send(json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    }));
}

fn send_error(tx: &mpsc::UnboundedSender<Value>, id: Value, err: AcpError) {
    let mut error = json!({
        "code": err.code,
        "message": err.message,
    });
    if let Some(data) = err.data {
        error["data"] = data;
    }
    let _ = tx.send(json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": error,
    }));
}
